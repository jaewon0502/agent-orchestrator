//! Coupling point 2 (PORTING.md S5b): the real TUI protocol driver
//! (`orch_tui::link::EngineLink<SocketClient>`) talks to the real Rust engine
//! (`HumanServer` + `EngineHandler` + `Board`) over a Unix domain socket for:
//! - `ux_query("diagnosis", {card_id})` on a held card surfaced via `TodoKind::Unhold`,
//! - `ux_query("proof", ...)` and redacted `ux_query("proof_text", {artifact_id})`,
//! - `ux_query("autocomplete", {prefix})`, whose sentences the input line reads as they are,
//! - `ActionParams::FeedbackSubmit` returning a `Receipt` and emitting live `Receipt` +
//!   `Banner` events over `ux_subscribe`, followed by live `applied` receipt updates.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use orch_client::intent::{Intent, read};
use orch_client::{SocketAccess, SocketClient};
use orch_contract::{
    ActionParams, ActionStatus, DisplayText, MessageKey, MessageRef, Milestone, PlaybookKind,
    ProofArtifact, ProofBundle, ProofKind, ProofPath, TextOrigin, TodoKind,
};
use orch_engine::feedback::{TransitionOutcome, apply_feedback};
use orch_engine::human::handler::{Board, Desk};
use orch_engine::human::server::{HumanServer, PeerContext, ServerOptions, Stopper};
use orch_engine::peercheck::{PeerLevel, PeerVerdict};
use orch_engine::phase0::proof::store_bundle;
use orch_engine::uxview::EngineFacts;
use orch_tui::link::{EngineLink, FeedbackState, LinkAccess, LinkError, ProofTarget, Sync};

const NOW: f64 = 1_765_400_000.0;

type Screen = EngineLink<SocketClient>;

fn private_dir(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn short_tmp(tag: &str) -> PathBuf {
    let n = RandomState::new().hash_one((std::process::id(), tag, Instant::now()));
    let dir = std::env::temp_dir().join(format!("orch-dpf-{tag}-{:08x}", n as u32));
    private_dir(&dir);
    dir
}

struct LiveEngine {
    root: PathBuf,
    socket: PathBuf,
    apply_fb_tx: mpsc::Sender<(String, Vec<String>, mpsc::SyncSender<()>)>,
    stop: Arc<AtomicBool>,
    stopper: Stopper,
    server: Option<thread::JoinHandle<std::io::Result<()>>>,
    manager: Option<thread::JoinHandle<()>>,
}

impl LiveEngine {
    fn start() -> Self {
        let root = short_tmp("live");
        let db_path = root.join("orch.db");
        let socket = root.join("engine.sock");
        let stop_file = root.join("stop-request");

        let mut conn = orch_store::open(&db_path).unwrap();
        orch_store::migrate(&mut conn).unwrap();

        // Write a real proof text file under `<state_root>/proofs/G1/cli.txt` containing a
        // secret that `proof_text` must redact before returning over the socket.
        let proof_dir = root.join("proofs").join("G1");
        fs::create_dir_all(&proof_dir).unwrap();
        fs::write(
            proof_dir.join("cli.txt"),
            "ok: cli started\nsecret=sk-ant-api03-AAAAAAAAAAAAAAAAAAAA\ndone\n",
        )
        .unwrap();
        fs::write(proof_dir.join("shot.png"), [0x89, b'P', b'N', b'G']).unwrap();

        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', '/tmp/src', '/tmp/can', 'main', ?1)",
                [NOW - 500.0],
            )?;
            orch_store::work::insert_goal(
                tx,
                &orch_store::work::NewGoal {
                    id: "G1",
                    repo_id: "R1",
                    prompt: "build cli demo",
                    state: "active",
                    milestone: Some("M1"),
                    allowed_effects: &[],
                    created_at: Some(NOW - 400.0),
                },
                NOW - 400.0,
            )?;
            orch_store::v4::set_goal_phase(tx, "G1", "running", NOW - 400.0)?;
            orch_store::work::insert_lineage(
                tx,
                "L1",
                "R1",
                &["src/api.rs".to_owned()],
                &[],
                NOW - 400.0,
            )?;
            orch_store::work::insert_lineage(
                tx,
                "L2",
                "R1",
                &["src/cli.rs".to_owned()],
                &[],
                NOW - 400.0,
            )?;
            tx.execute(
                "UPDATE lineages SET strikes = 3, held = 1, hold_reason = 'three strikes', \
                 updated_at = ?1 WHERE id = 'L1'",
                [NOW - 10.0],
            )?;

            let spec = serde_json::json!({"title": "API endpoint"});
            let spec2 = serde_json::json!({"title": "CLI command"});
            orch_store::work::insert_cards(
                tx,
                &[
                    orch_store::work::NewCard {
                        id: "C00001",
                        goal_id: "G1",
                        repo_id: "R1",
                        lineage_id: "L1",
                        slug: "api-endpoint",
                        kind: "build",
                        spec: &spec,
                        depends_on: &[],
                        state: "held",
                        acceptance_ref: None,
                        acceptance_hashes: &[],
                        hold_reason: Some("three strikes"),
                        hold_kind: Some("strikes"),
                        created_at: Some(NOW - 300.0),
                    },
                    orch_store::work::NewCard {
                        id: "C00002",
                        goal_id: "G1",
                        repo_id: "R1",
                        lineage_id: "L2",
                        slug: "cli-command",
                        kind: "build",
                        spec: &spec2,
                        depends_on: &["C00001".to_owned()],
                        state: "ready",
                        acceptance_ref: None,
                        acceptance_hashes: &[],
                        hold_reason: None,
                        hold_kind: None,
                        created_at: Some(NOW - 290.0),
                    },
                ],
                NOW - 300.0,
            )?;

            // Register a realistic dotted offering (`codex.local.default.high` requesting `model-a`)
            // and record attempts served by `model-b` so diagnosis exposes real model mismatch.
            tx.execute(
                "INSERT INTO offerings \
                 (id, harness, route, model_alias, model, effort, model_vendor, limit_owner, updated_at) \
                 VALUES ('codex.local.default.high', 'codex', 'local', 'default', 'model-a', \
                         'high', 'openai', 'openai-1', ?1)",
                [NOW - 200.0],
            )?;
            // Two consecutive lint failures -> triggers same_gate_notice + mismatch.
            for (aid, started, ended) in [
                ("A1", NOW - 120.0, NOW - 100.0),
                ("A2", NOW - 80.0, NOW - 60.0),
            ] {
                tx.execute(
                    "INSERT INTO attempts \
                     (id, card_id, lineage_id, role, offering_id, host_id, base_sha, start_tree, \
                      started_at, ended_at, outcome, reason, counts_as_failure, served_model) \
                     VALUES (?1, 'C00001', 'L1', 'build', 'codex.local.default.high', 'local', \
                             '1111111111111111111111111111111111111111', \
                             '2222222222222222222222222222222222222222', \
                             ?2, ?3, 'task_fail', 'lint: unused import', 1, 'model-b')",
                    (aid, started, ended),
                )?;
            }
            tx.execute(
                "INSERT INTO verdicts \
                 (id, card_id, attempt_id, head_sha, patch_id, diff_sha256, verifier_offering, \
                  served_model, diversity, rubric_version, verdict, findings, repro_tests, \
                  created_at) \
                 VALUES ('V1', 'C00001', 'A2', '3333333333333333333333333333333333333333', \
                         'p1', 'd1', 'gemini-pro', 'gemini-2.5-pro', 'cross_vendor', 'v1', \
                         'FAIL', '[{\"kind\":\"missing_error_handling\",\"message\":\"check empty input\"}]', \
                         '[]', ?1)",
                [NOW - 55.0],
            )?;
            Ok(())
        })
        .unwrap();

        let bundle = ProofBundle {
            bundle_id: "PB1".into(),
            goal_id: "G1".into(),
            card_id: None,
            milestone: Milestone::M1,
            sha: "4444444444444444444444444444444444444444".into(),
            playbook: PlaybookKind::Feature,
            artifacts: vec![
                ProofArtifact {
                    artifact_id: "pa-1".into(),
                    proof_id: Some("cli-help".into()),
                    kind: ProofKind::CliTranscript,
                    path: Some(ProofPath::Success),
                    title: MessageRef {
                        key: MessageKey::ProofCliTranscript,
                        args: BTreeMap::new(),
                        text_args: BTreeMap::new(),
                    },
                    how: MessageRef {
                        key: MessageKey::ProofCliTranscript,
                        args: BTreeMap::new(),
                        text_args: BTreeMap::new(),
                    },
                    command: None,
                    required: true,
                    status: "pass".into(),
                    flaky: false,
                    sha: "4444444444444444444444444444444444444444".into(),
                    file: Some("proofs/G1/cli.txt".into()),
                    excerpt: Some(DisplayText::new("ok: cli started", TextOrigin::Worker)),
                    metric: None,
                },
                ProofArtifact {
                    artifact_id: "pa-2".into(),
                    proof_id: Some("ui-shot".into()),
                    kind: ProofKind::Screenshot,
                    path: Some(ProofPath::Success),
                    title: MessageRef {
                        key: MessageKey::ProofScreenshot,
                        args: BTreeMap::new(),
                        text_args: BTreeMap::new(),
                    },
                    how: MessageRef {
                        key: MessageKey::ProofScreenshot,
                        args: BTreeMap::new(),
                        text_args: BTreeMap::new(),
                    },
                    command: None,
                    required: false,
                    status: "pass".into(),
                    flaky: false,
                    sha: "4444444444444444444444444444444444444444".into(),
                    file: Some("proofs/G1/shot.png".into()),
                    excerpt: None,
                    metric: None,
                },
            ],
            unexercised_transitions: Vec::new(),
            created_at: NOW - 20.0,
        };
        store_bundle(&mut conn, &bundle).unwrap();

        let board = Board::new().with_state_root(root.clone());
        let (handler, desk) = Desk::pair_with(stop_file, || NOW, board);
        let facts = EngineFacts::new("run-dpf", NOW);
        desk.board().publish(&conn, &facts, NOW).unwrap();

        let server = HumanServer::bind(
            &socket,
            Arc::new(handler),
            ServerOptions::new(Arc::new(|_: &UnixStream| {
                PeerContext::new(
                    None,
                    PeerVerdict {
                        level: PeerLevel::Operate,
                        reasons: Vec::new(),
                        agent: None,
                    },
                )
            })),
        )
        .unwrap();
        let stopper = server.stopper();
        let serving = thread::spawn(move || server.serve());

        let (apply_fb_tx, apply_fb_rx) =
            mpsc::channel::<(String, Vec<String>, mpsc::SyncSender<()>)>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let manager = thread::spawn(move || {
            let mut step = 1.0;
            while !stop_flag.load(Ordering::SeqCst) {
                while let Ok((fid, cards, ack)) = apply_fb_rx.try_recv() {
                    let now = NOW + step;
                    step += 1.0;
                    if let TransitionOutcome::Updated(events) =
                        apply_feedback(&mut conn, &fid, &cards, &[], now).unwrap()
                    {
                        desk.board().publish(&conn, &facts, now).unwrap();
                        desk.board()
                            .emit_events(vec![events.receipt_event, events.banner_event], now);
                    }
                    let _ = ack.send(());
                }
                if let Some(ticket) = desk.next(Duration::from_millis(10)) {
                    let now = NOW + step;
                    step += 1.0;
                    ticket.answer(|req| desk.board().answer(&mut conn, &facts, req, 0, now));
                }
            }
        });

        Self {
            root,
            socket,
            apply_fb_tx,
            stop,
            stopper,
            server: Some(serving),
            manager: Some(manager),
        }
    }

    fn apply_feedback_live(&self, feedback_id: &str, affected_cards: Vec<String>) {
        let (tx, rx) = mpsc::sync_channel(1);
        self.apply_fb_tx
            .send((feedback_id.to_owned(), affected_cards, tx))
            .unwrap();
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    fn connect(&self) -> Screen {
        let client = SocketClient::foreground(self.socket.clone());
        let mut link = EngineLink::new(client).with_access(|client| match client.access() {
            Some(SocketAccess::Operate) => LinkAccess::Operate {
                leased: client.has_lease(),
            },
            Some(SocketAccess::StopOnly) => LinkAccess::StopOnly,
            _ => LinkAccess::ReadOnly,
        });
        assert_eq!(link.connect(), Ok(Sync::Snapshot));
        assert!(link.client_mut().has_lease());
        link
    }
}

impl Drop for LiveEngine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.stopper.stop();
        if let Some(m) = self.manager.take() {
            let _ = m.join();
        }
        if let Some(s) = self.server.take() {
            let _ = s.join();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn real_socket_diagnosis_proof_and_feedback_end_to_end() {
    let engine = LiveEngine::start();
    let mut screen = engine.connect();

    // 1. Diagnosis query on held card C00001 surfaced via TodoKind::Unhold.
    let unhold = screen
        .snapshot()
        .unwrap()
        .todo
        .decide_now
        .iter()
        .find(|t| t.kind == TodoKind::Unhold)
        .expect("expected TodoKind::Unhold for held card C00001")
        .clone();
    let diag = screen.diagnosis(&unhold).unwrap();
    let report = diag.report();
    assert_eq!(report.card_id, "C00001");
    assert_eq!(report.lineage_id, "L1");
    assert_eq!(report.strikes, 3);
    assert_eq!(report.blocked_dependents, 1);
    assert_eq!(report.attempts.len(), 2);
    let m0 = &report.attempts[0].model;
    assert_eq!(m0.harness, "codex");
    assert_eq!(m0.vendor, "openai");
    assert_eq!(m0.alias.as_deref(), Some("default"));
    assert_eq!(m0.requested.as_deref(), Some("model-a"));
    assert_eq!(m0.served, vec!["model-b"]);
    assert_eq!(m0.effort.as_deref(), Some("high"));
    assert!(
        m0.mismatch,
        "requested model-a vs served model-b must set mismatch=true"
    );
    // Verdict offering `gemini-pro` is not in `offerings`, so requested must stay None (never route ID).
    let vm = report.attempts[1].verdict_model.as_ref().unwrap();
    assert_eq!(vm.requested, None);
    assert!(!vm.mismatch);
    assert!(
        report.same_gate.is_some(),
        "expected repeated-gate notice for two consecutive lint failures"
    );
    assert!(
        report
            .judge_notes
            .iter()
            .any(|n| n.text.contains("check empty input"))
    );
    assert!(!report.actions.is_empty());

    // 2. Proof query by goal + milestone and by bundle_id, plus redacted proof_text.
    let by_goal = screen
        .proof(ProofTarget::Goal("G1", Some(Milestone::M1)))
        .unwrap();
    assert_eq!(by_goal.bundle_id, "PB1");
    assert_eq!(by_goal.artifacts.len(), 2);

    let by_id = screen.proof(ProofTarget::Bundle("PB1")).unwrap();
    assert_eq!(by_id, by_goal);

    let cli_art = by_goal
        .artifacts
        .iter()
        .find(|a| a.kind == ProofKind::CliTranscript)
        .unwrap();
    let shot_art = by_goal
        .artifacts
        .iter()
        .find(|a| a.kind == ProofKind::Screenshot)
        .unwrap();

    let text = screen.proof_text(&by_goal, &cli_art.artifact_id).unwrap();
    assert!(text.text.contains("ok: cli started"));
    assert!(
        !text.text.contains("sk-ant-api03-AAAAAAAAAAAAAAAAAAAA"),
        "secret leaked in proof_text: {}",
        text.text
    );
    assert_eq!(
        screen.proof_text(&by_goal, &shot_art.artifact_id),
        Err(LinkError::InvalidAction)
    );

    // 3. FeedbackSubmit returns Receipt and streams live Receipt + Banner events over socket.
    let reply = screen
        .submit_feedback("req-fb-1".into(), "G1", "keep CLI flags stable")
        .unwrap();
    assert_eq!(reply.status, ActionStatus::Done);
    let receipt = reply.receipt.expect("expected feedback receipt");
    assert_eq!(receipt.receipt_id, "F1");
    assert_eq!(screen.feedback().len(), 1);
    assert_eq!(screen.feedback()[0].receipt_id, "F1");
    assert_eq!(screen.feedback()[0].state, FeedbackState::Received);

    // Poll receives live Banner event into Snapshot.banners.
    let deadline = Instant::now() + Duration::from_secs(3);
    while screen
        .snapshot()
        .unwrap()
        .banners
        .iter()
        .all(|b| b.banner_id != "receipt:F1")
    {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for feedback banner"
        );
        let _ = screen.poll();
        thread::sleep(Duration::from_millis(15));
    }

    // Applying feedback live streams Receipt(applied) + Banner over the same socket.
    engine.apply_feedback_live("F1", vec!["C00001".into()]);
    let deadline = Instant::now() + Duration::from_secs(3);
    while screen.feedback().last().map(|u| u.state) != Some(FeedbackState::Applied) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for applied feedback receipt"
        );
        let _ = screen.poll();
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(screen.feedback()[0].affected_cards, vec!["C00001"]);
}

/// What the engine offers passes the link, and `intent` reads it as the action it stands for
/// (DESIGN.md §18.1, §26.8). A goal alone is no action: the person goes on writing.
#[test]
fn the_sentences_that_the_engine_offers_are_the_ones_the_line_reads() {
    let engine = LiveEngine::start();
    let mut screen = engine.connect();
    let mut offered = |prefix: &str| -> Vec<(String, String)> {
        let list = screen.autocomplete(prefix).unwrap();
        let found = screen.candidates(&list, prefix).iter();
        found.map(|c| (c.source.clone(), c.text.clone())).collect()
    };
    let held = offered("C");
    assert_eq!(held, [("hold".into(), "C00001 보류 해제".into())]);
    assert_eq!(read(&held[0].1), Some(Intent::Release("C00001".into())));
    assert_eq!(offered("G"), [("goal".into(), "G1".into())]);
    let mut seen = 0;
    for prefix in ["멈", "전", "모두", "일"] {
        for (source, text) in offered(prefix) {
            assert_eq!(source, "wordtable");
            let all = |scope: &str, target: &Option<_>| scope == "all" && target.is_none();
            assert!(
                matches!(
                    read(&text),
                    Some(Intent::Act(
                        ActionParams::Stop { scope, target } | ActionParams::Pause { scope, target }
                    )) if all(&scope, &target)
                ),
                "{text}"
            );
            seen += 1;
        }
    }
    assert_eq!(seen, 4);
}
