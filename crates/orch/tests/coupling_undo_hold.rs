//! Coupling point 2 (PORTING.md S5b): the real TUI protocol driver
//! (`orch_tui::link::EngineLink<SocketClient>`) talks to the real Rust engine
//! (`HumanServer` + `EngineHandler` + `Board`) over a Unix domain socket for:
//! - `ActionParams::UndoLastMerge` (stale preflight, Enter modal, canonical revert,
//!   `human_undo` hold + `unhold` row, live `UxEventBody::Undo`),
//! - `ActionParams::UndoGoal` (Enter modal, canonical revert + source `orch/<goal_id>`
//!   branch fast-forward sync, `active/running` restoration, live `UxEventBody::Undo`),
//! - All 7 `Hold*` recovery actions (`HoldRetryHint`, `HoldRetryRoute`, `HoldEditCard`,
//!   `HoldAcceptReplan`, `HoldSkipCard`, `HoldOpenWorkspace`, `HoldWorkspaceDone`) through
//!   `EngineLink::diagnosis` / `EngineLink::act_on_diagnosis` and `TodoKind::Unhold`.
#![cfg(unix)]

use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use orch_client::{EngineClient as _, SocketAccess, SocketClient};
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionResult, ActionStatus, CardKind, CardState,
    DisplayText, EstimateTier, EtaEstimate, Expect, GoalPhase, LandingTarget, LimitSafety,
    MessageKey, Milestone, PlanCard, PlanPreview, PlaybookKind, PremiseReport, TargetRef,
    TextOrigin, TodoKind, ids::Kind,
};
use orch_engine::hold_actions::{hint_kv_key, workspace_kv_key};
use orch_engine::human::handler::{Board, Desk};
use orch_engine::human::server::{HumanServer, PeerContext, ServerOptions, Stopper};
use orch_engine::peercheck::{PeerLevel, PeerVerdict};
use orch_engine::uxview::EngineFacts;
use orch_tui::link::{EngineLink, LinkAccess, Sync};
use serde_json::json;

const NOW: f64 = 1_765_400_000.0;

type Screen = EngineLink<SocketClient>;

fn private_dir(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn short_tmp(tag: &str) -> PathBuf {
    let n = RandomState::new().hash_one((std::process::id(), tag, Instant::now()));
    let dir = std::env::temp_dir().join(format!("orch-uh-{tag}-{:08x}", n as u32));
    private_dir(&dir);
    dir
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.to_str().is_some_and(|s| s.starts_with("GIT_")) {
            cmd.env_remove(k);
        }
    }
    let out = cmd
        .current_dir(dir)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .output()
        .expect("git spawn");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Set up a source repo (`src`) and canonical bare repo (`can.git`) with 2 sequential commits
/// (`c1_sha` on `a.txt` and `c2_sha` on `b.txt`) on canonical `refs/heads/main`.
fn setup_undo_repos(root: &Path) -> (PathBuf, PathBuf, String, String, String) {
    let src = root.join("src");
    let can = root.join("can.git");
    let work = root.join("work");
    fs::create_dir_all(&src).unwrap();

    run_git(&src, &["init", "-b", "main"]);
    run_git(&src, &["config", "user.name", "Tester"]);
    run_git(&src, &["config", "user.email", "tester@example.com"]);
    fs::write(src.join("README.md"), "base\n").unwrap();
    run_git(&src, &["add", "README.md"]);
    run_git(&src, &["commit", "-m", "initial"]);
    let base_sha = run_git(&src, &["rev-parse", "HEAD"]);

    run_git(
        root,
        &[
            "clone",
            "--bare",
            src.to_str().unwrap(),
            can.to_str().unwrap(),
        ],
    );
    run_git(
        root,
        &["clone", can.to_str().unwrap(), work.to_str().unwrap()],
    );
    run_git(&work, &["config", "user.name", "Worker"]);
    run_git(&work, &["config", "user.email", "worker@example.com"]);

    fs::write(work.join("a.txt"), "feature a\n").unwrap();
    run_git(&work, &["add", "a.txt"]);
    run_git(&work, &["commit", "-m", "card 1"]);
    let c1_sha = run_git(&work, &["rev-parse", "HEAD"]);

    fs::write(work.join("b.txt"), "feature b\n").unwrap();
    run_git(&work, &["add", "b.txt"]);
    run_git(&work, &["commit", "-m", "card 2"]);
    let c2_sha = run_git(&work, &["rev-parse", "HEAD"]);
    run_git(&work, &["push", "origin", "main"]);
    let _ = fs::remove_dir_all(&work);

    (src, can, base_sha, c1_sha, c2_sha)
}

struct LiveEngine {
    root: PathBuf,
    state_root: PathBuf,
    db_path: PathBuf,
    sock: PathBuf,
    done: Arc<AtomicBool>,
    stopper: Stopper,
    manager: Option<thread::JoinHandle<()>>,
    server: Option<thread::JoinHandle<()>>,
}

impl LiveEngine {
    fn start(tag: &str, seed: impl FnOnce(&mut orch_store::Connection, &Path)) -> Self {
        let root = short_tmp(tag);
        let state_root = root.join("state");
        private_dir(&state_root);
        let db_path = state_root.join("orch.db");
        let sock = state_root.join("human.sock");
        let stop_file = state_root.join("stop-requested");

        let mut conn = orch_store::open(&db_path).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        seed(&mut conn, &root);

        let board = Board::new().with_state_root(state_root.clone());
        let facts = EngineFacts::new("run-uh", NOW);
        board.publish(&conn, &facts, NOW).unwrap();
        let (handler, desk) = Desk::pair_with(stop_file, || NOW + 1.0, board);
        let opts = ServerOptions::new(Arc::new(|_: &UnixStream| {
            PeerContext::new(
                None,
                PeerVerdict {
                    level: PeerLevel::Operate,
                    reasons: Vec::new(),
                    agent: None,
                },
            )
        }));
        let server = HumanServer::bind(&sock, Arc::new(handler), opts).unwrap();
        let stopper = server.stopper();
        let server_thread = thread::spawn(move || {
            let _ = server.serve();
        });

        let done = Arc::new(AtomicBool::new(false));
        let done_mgr = Arc::clone(&done);
        let manager_thread = thread::spawn(move || {
            let mut now = NOW + 1.0;
            while !done_mgr.load(Ordering::Relaxed) {
                if let Some(ticket) = desk.next(Duration::from_millis(15)) {
                    now += 1.0;
                    ticket.answer(|req| desk.board().answer(&mut conn, &facts, req, 0, now));
                }
            }
        });

        Self {
            root,
            state_root,
            db_path,
            sock,
            done,
            stopper,
            manager: Some(manager_thread),
            server: Some(server_thread),
        }
    }

    fn connect(&self) -> Screen {
        let client = SocketClient::foreground(self.sock.clone());
        let mut link = EngineLink::new(client).with_access(|c| match c.access() {
            Some(SocketAccess::Operate) => LinkAccess::Operate {
                leased: c.has_lease(),
            },
            Some(SocketAccess::StopOnly) => LinkAccess::StopOnly,
            _ => LinkAccess::ReadOnly,
        });
        assert_eq!(link.connect(), Ok(Sync::Snapshot));
        link
    }
}

impl Drop for LiveEngine {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
        self.stopper.stop();
        if let Some(h) = self.manager.take() {
            let _ = h.join();
        }
        if let Some(h) = self.server.take() {
            let _ = h.join();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn poll_until(link: &mut Screen, mut pred: impl FnMut(&orch_contract::Snapshot) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Some(s) = link.snapshot()
            && pred(s)
        {
            return;
        }
        let _ = link.poll().unwrap();
        thread::sleep(Duration::from_millis(15));
    }
    panic!("condition not satisfied before timeout");
}

#[test]
fn undo_last_merge_and_undo_goal_over_real_unix_socket() {
    let (tx_paths, rx_paths) = mpsc::channel();
    let eng = LiveEngine::start("undo", |conn, root| {
        let (src, can, base_sha, c1_sha, c2_sha) = setup_undo_repos(root);
        orch_store::write(conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', ?1, ?2, 'main', ?3)",
                (src.to_str().unwrap(), can.to_str().unwrap(), NOW - 100.0),
            )?;
            orch_store::work::insert_goal(
                tx,
                &orch_store::work::NewGoal {
                    id: "G1",
                    repo_id: "R1",
                    prompt: "undo coupling test",
                    state: "active",
                    milestone: Some("M1"),
                    allowed_effects: &[],
                    created_at: Some(NOW - 90.0),
                },
                NOW - 90.0,
            )?;
            orch_store::v4::set_goal_phase(tx, "G1", "running", NOW - 90.0)?;
            orch_store::work::insert_lineage(tx, "L1", "R1", &[], &[], NOW - 90.0)?;
            let spec1 = json!({"slug":"card-a","kind":"build","title":"Card A","instructions":"A"});
            let spec2 = json!({"slug":"card-b","kind":"build","title":"Card B","instructions":"B"});
            orch_store::work::insert_cards(
                tx,
                &[
                    orch_store::work::NewCard {
                        id: "C00001",
                        goal_id: "G1",
                        repo_id: "R1",
                        lineage_id: "L1",
                        slug: "card-a",
                        kind: "build",
                        spec: &spec1,
                        depends_on: &[],
                        state: "merged",
                        acceptance_ref: None,
                        acceptance_hashes: &[],
                        hold_reason: None,
                        hold_kind: None,
                        created_at: Some(NOW - 80.0),
                    },
                    orch_store::work::NewCard {
                        id: "C00002",
                        goal_id: "G1",
                        repo_id: "R1",
                        lineage_id: "L1",
                        slug: "card-b",
                        kind: "build",
                        spec: &spec2,
                        depends_on: &[],
                        state: "merged",
                        acceptance_ref: None,
                        acceptance_hashes: &[],
                        hold_reason: None,
                        hold_kind: None,
                        created_at: Some(NOW - 70.0),
                    },
                ],
                NOW - 70.0,
            )?;
            tx.execute(
                "INSERT INTO merges \
                 (id, card_id, repo_id, candidate_sha, expected_old_sha, status, \
                  enqueued_at, updated_at, merged_at) \
                 VALUES ('M1', 'C00001', 'R1', ?1, ?2, 'merged', ?3, ?3, ?3)",
                (&c1_sha, &base_sha, NOW - 60.0),
            )?;
            tx.execute(
                "INSERT INTO merges \
                 (id, card_id, repo_id, candidate_sha, expected_old_sha, status, \
                  enqueued_at, updated_at, merged_at) \
                 VALUES ('M2', 'C00002', 'R1', ?1, ?2, 'merged', ?3, ?3, ?3)",
                (&c2_sha, &c1_sha, NOW - 50.0),
            )?;
            Ok(())
        })
        .unwrap();
        tx_paths.send((src, can, c1_sha)).unwrap();
    });
    let (src, can, _c1_sha) = rx_paths.recv().unwrap();
    let mut link = eng.connect();

    // 1. Stale merge_id (M1 instead of latest M2) is rejected with Stale BEFORE any modal.
    let stale_req = ActionRequest {
        request_id: "undo-stale".to_owned(),
        action: ActionKind::UndoLastMerge,
        item_id: None,
        target: Some(TargetRef {
            kind: Kind::Goal,
            id: "G1".to_owned(),
        }),
        params: ActionParams::UndoLastMerge {
            goal_id: Some("G1".to_owned()),
            repo_id: None,
        },
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: Some("M1".to_owned()),
        },
    };
    assert_eq!(link.act(&stale_req).unwrap().status, ActionStatus::Stale);

    // 2. Valid UndoLastMerge on M2 opens Enter modal, then reverts C00002 & holds it.
    let undo_last_req = ActionRequest {
        request_id: "undo-m2".to_owned(),
        action: ActionKind::UndoLastMerge,
        item_id: None,
        target: Some(TargetRef {
            kind: Kind::Goal,
            id: "G1".to_owned(),
        }),
        params: ActionParams::UndoLastMerge {
            goal_id: Some("G1".to_owned()),
            repo_id: None,
        },
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: Some("M2".to_owned()),
        },
    };
    let modal = link.act(&undo_last_req).unwrap();
    assert_eq!(modal.status, ActionStatus::NeedsConfirm);
    let ch = modal.challenge.expect("undo_last_merge challenge");
    assert!(!ch.human_only);
    assert_eq!(ch.op, ActionKind::UndoLastMerge);
    assert_eq!(ch.op_label.key, MessageKey::ActionUndoLastMergeLabel);

    let done = link
        .confirm(&ch.challenge_id, "undo-m2-confirm".into(), NOW + 5.0)
        .unwrap();
    assert_eq!(done.status, ActionStatus::Done);
    poll_until(&mut link, |s| {
        s.cards
            .iter()
            .any(|c| c.card_id == "C00002" && c.state == CardState::Held)
            && s.todo
                .decide_now
                .iter()
                .any(|i| i.item_id == "unhold:C00002")
    });
    // Canonical main no longer has b.txt, still has a.txt.
    let files_after_m2 = run_git(&can, &["ls-tree", "--name-only", "refs/heads/main"]);
    assert!(!files_after_m2.lines().any(|l| l == "b.txt"));
    assert!(files_after_m2.lines().any(|l| l == "a.txt"));

    // 3. Move G1 to Briefing, land to orch/G1 via LandingApply, then UndoGoal reverts M1 +
    //    syncs orch/G1 in source repo + restores G1 to active/running.
    {
        let mut conn = orch_store::open(&eng.db_path).unwrap();
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "UPDATE goals SET state = 'done', phase = 'briefing', updated_at = ?1 WHERE id = 'G1'",
                [NOW + 10.0],
            )?;
            Ok(())
        })
        .unwrap();
    }
    // Trigger a publish via a harmless action or direct landing on raw socket; wait for briefing.
    let mut raw = SocketClient::new(eng.sock.clone());
    raw.hello().unwrap();
    let land_modal = raw
        .act(&ActionRequest {
            request_id: "land-g1".to_owned(),
            action: ActionKind::LandingApply,
            item_id: None,
            target: Some(TargetRef {
                kind: Kind::Goal,
                id: "G1".to_owned(),
            }),
            params: ActionParams::LandingApply {
                goal_id: "G1".to_owned(),
                target: LandingTarget::Branch,
            },
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        })
        .unwrap();
    assert_eq!(land_modal.status, ActionStatus::NeedsConfirm);
    let land_ch = land_modal.challenge.unwrap();
    let land_done = raw
        .act(&ActionRequest {
            request_id: "land-g1-confirm".to_owned(),
            action: ActionKind::Confirm,
            item_id: None,
            target: None,
            params: ActionParams::Confirm {
                challenge_id: land_ch.challenge_id,
            },
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        })
        .unwrap();
    assert_eq!(land_done.status, ActionStatus::Done);
    poll_until(&mut link, |s| {
        s.goals
            .iter()
            .any(|g| g.goal_id == "G1" && g.phase == GoalPhase::Landed)
    });

    let undo_goal_req = ActionRequest {
        request_id: "undo-g1".to_owned(),
        action: ActionKind::UndoGoal,
        item_id: None,
        target: Some(TargetRef {
            kind: Kind::Goal,
            id: "G1".to_owned(),
        }),
        params: ActionParams::UndoGoal {
            goal_id: "G1".to_owned(),
        },
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    };
    let ug_modal = link.act(&undo_goal_req).unwrap();
    assert_eq!(ug_modal.status, ActionStatus::NeedsConfirm);
    let ug_ch = ug_modal.challenge.expect("undo_goal challenge");
    assert!(!ug_ch.human_only);
    assert_eq!(ug_ch.op, ActionKind::UndoGoal);
    assert_eq!(ug_ch.op_label.key, MessageKey::ActionUndoGoalLabel);

    let ug_done = link
        .confirm(&ug_ch.challenge_id, "undo-g1-confirm".into(), NOW + 15.0)
        .unwrap();
    assert_eq!(ug_done.status, ActionStatus::Done);

    poll_until(&mut link, |s| {
        s.goals
            .iter()
            .any(|g| g.goal_id == "G1" && g.phase == GoalPhase::Running)
            && s.cards
                .iter()
                .any(|c| c.card_id == "C00001" && c.state == CardState::Held)
    });
    // Canonical main AND source orch/G1 branch now both match the reverted tree (no a.txt).
    let can_head = run_git(&can, &["rev-parse", "refs/heads/main"]);
    let src_branch = run_git(&src, &["rev-parse", "refs/heads/orch/G1"]);
    assert_eq!(src_branch, can_head);
    let files_after_goal = run_git(&can, &["ls-tree", "--name-only", "refs/heads/main"]);
    assert!(!files_after_goal.lines().any(|l| l == "a.txt"));
}

#[test]
fn hold_diagnosis_and_all_seven_recovery_actions_over_real_unix_socket() {
    let eng = LiveEngine::start("holds", |conn, root| {
        let src = root.join("src");
        let can = root.join("can.git");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&can).unwrap();
        let sample_eta = EtaEstimate {
            stage: "replan".to_owned(),
            elapsed_s: 0,
            min_s: Some(60),
            max_s: Some(120),
            tier: Some(EstimateTier::Short),
            provisional: true,
            overrun_reason: None,
            from_history: false,
        };
        let premise_report = PremiseReport {
            card_id: "C00006".to_owned(),
            attempt_id: "A00006".to_owned(),
            premise: DisplayText::new("Needs split", TextOrigin::Model),
            evidence: DisplayText::new("Repeated failure", TextOrigin::Model),
            proposal: DisplayText::new("Split into 2 cards", TextOrigin::Model),
            reviewer: None,
            replan: Some(PlanPreview {
                cards: vec![
                    PlanCard {
                        card_id: None,
                        slug: "part-1".to_owned(),
                        title: DisplayText::new("Part 1", TextOrigin::Model),
                        kind: CardKind::Build,
                        milestone: Milestone::M1,
                        zone_id: Some("z1".to_owned()),
                        depends_on: Vec::new(),
                        playbook: PlaybookKind::Feature,
                        arena: false,
                    },
                    PlanCard {
                        card_id: None,
                        slug: "part-2".to_owned(),
                        title: DisplayText::new("Part 2", TextOrigin::Model),
                        kind: CardKind::Test,
                        milestone: Milestone::M1,
                        zone_id: Some("z1".to_owned()),
                        depends_on: vec!["part-1".to_owned()],
                        playbook: PlaybookKind::Feature,
                        arena: false,
                    },
                ],
                review_rounds: 1,
                violations: Vec::new(),
                m1_eta: sample_eta.clone(),
                total_eta: sample_eta,
                limit_safety: LimitSafety::Ok,
            }),
            weakens_acceptance: false,
        };
        let premise_json = serde_json::to_string(&premise_report).unwrap();

        orch_store::write(conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', ?1, ?2, 'main', ?3)",
                (src.to_str().unwrap(), can.to_str().unwrap(), NOW - 100.0),
            )?;
            tx.execute(
                "INSERT INTO offerings \
                 (id, harness, route, model_alias, model, model_vendor, limit_owner, \
                  in_config, disabled, updated_at) \
                 VALUES ('offering-b', 'codex', 'sub', 'gpt5', 'gpt-5', 'openai', 'openai-sub', 1, 0, ?1)",
                [NOW - 100.0],
            )?;
            orch_store::work::insert_goal(
                tx,
                &orch_store::work::NewGoal {
                    id: "G1",
                    repo_id: "R1",
                    prompt: "hold actions test",
                    state: "active",
                    milestone: Some("M1"),
                    allowed_effects: &[],
                    created_at: Some(NOW - 90.0),
                },
                NOW - 90.0,
            )?;
            orch_store::v4::set_goal_phase(tx, "G1", "running", NOW - 90.0)?;
            for i in 1..=6 {
                let lid = format!("L{i}");
                let cid = format!("C0000{i}");
                let slug = format!("card-{i}");
                orch_store::work::insert_lineage(tx, &lid, "R1", &[], &[], NOW - 80.0)?;
                tx.execute(
                    "UPDATE lineages SET strikes = 3, held = 1, hold_reason = 'three_strikes', \
                     updated_at = ?1 WHERE id = ?2",
                    (NOW - 50.0, &lid),
                )?;
                let spec = json!({
                    "slug": slug,
                    "kind": "build",
                    "title": format!("Held card {i}"),
                    "instructions": "Fix it",
                    "owns_paths": [format!("src/c{i}.rs")]
                });
                orch_store::work::insert_cards(
                    tx,
                    &[orch_store::work::NewCard {
                        id: &cid,
                        goal_id: "G1",
                        repo_id: "R1",
                        lineage_id: &lid,
                        slug: &slug,
                        kind: "build",
                        spec: &spec,
                        depends_on: &[],
                        state: "held",
                        acceptance_ref: None,
                        acceptance_hashes: &[],
                        hold_reason: Some("three_strikes"),
                        hold_kind: Some("strikes"),
                        created_at: Some(NOW - 70.0),
                    }],
                    NOW - 50.0,
                )?;
            }
            tx.execute(
                "INSERT INTO attempts \
                 (id, card_id, lineage_id, role, offering_id, host_id, base_sha, start_tree, \
                  started_at, mode, premise_json) \
                 VALUES ('A00006', 'C00006', 'L6', 'build', 'offering-b', 'local', \
                         '1111111111111111111111111111111111111111', \
                         '2222222222222222222222222222222222222222', ?1, 'premise_review', ?2)",
                (NOW - 40.0, &premise_json),
            )?;
            Ok(())
        })
        .unwrap();
    });

    let mut link = eng.connect();
    let snap = link.snapshot().unwrap().clone();
    let find_unhold = |s: &orch_contract::Snapshot, cid: &str| {
        s.todo
            .decide_now
            .iter()
            .find(|i| i.kind == TodoKind::Unhold && i.item_id == format!("unhold:{cid}"))
            .cloned()
            .expect("unhold todo item")
    };

    // 1. HoldRetryHint via Diagnosis (human_only modal).
    let item1 = find_unhold(&snap, "C00001");
    let diag1 = link.diagnosis(&item1).unwrap();
    let m1 = link
        .act_on_diagnosis(
            "h-hint".into(),
            &diag1,
            ActionParams::HoldRetryHint {
                card_id: "C00001".into(),
                hint: "Check boundary condition".into(),
            },
        )
        .unwrap();
    assert_eq!(m1.status, ActionStatus::NeedsConfirm);
    let ch1 = m1.challenge.unwrap();
    assert!(ch1.human_only);
    assert_eq!(ch1.op_label.key, MessageKey::ActionHoldRetryHintLabel);
    assert_eq!(
        link.confirm(&ch1.challenge_id, "h-hint-ok".into(), NOW + 2.0)
            .unwrap()
            .status,
        ActionStatus::Done
    );
    poll_until(&mut link, |s| {
        s.cards
            .iter()
            .any(|c| c.card_id == "C00001" && c.state == CardState::Waiting)
    });
    let ro = orch_store::open_read_only(&eng.db_path).unwrap();
    assert!(
        orch_store::read::kv_get(&ro, &hint_kv_key("C00001"))
            .unwrap()
            .is_some()
    );

    // 2. HoldRetryRoute via Diagnosis (human_only modal).
    let item2 = find_unhold(link.snapshot().unwrap(), "C00002");
    let diag2 = link.diagnosis(&item2).unwrap();
    let m2 = link
        .act_on_diagnosis(
            "h-route".into(),
            &diag2,
            ActionParams::HoldRetryRoute {
                card_id: "C00002".into(),
                offering_id: "offering-b".into(),
            },
        )
        .unwrap();
    assert_eq!(m2.status, ActionStatus::NeedsConfirm);
    let ch2 = m2.challenge.unwrap();
    assert!(ch2.human_only);
    assert_eq!(ch2.op_label.key, MessageKey::ActionHoldRetryRouteLabel);
    assert_eq!(
        link.confirm(&ch2.challenge_id, "h-route-ok".into(), NOW + 3.0)
            .unwrap()
            .status,
        ActionStatus::Done
    );
    poll_until(&mut link, |s| {
        s.cards
            .iter()
            .any(|c| c.card_id == "C00002" && c.state == CardState::Waiting)
    });
    let pinned: Option<String> = ro
        .query_row(
            "SELECT pinned_offering FROM cards WHERE id = 'C00002'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pinned.as_deref(), Some("offering-b"));

    // 3. HoldEditCard via Diagnosis (human_only modal).
    let item3 = find_unhold(link.snapshot().unwrap(), "C00003");
    let diag3 = link.diagnosis(&item3).unwrap();
    let m3 = link
        .act_on_diagnosis(
            "h-edit".into(),
            &diag3,
            ActionParams::HoldEditCard {
                card_id: "C00003".into(),
                card_json: json!({"instructions": "Updated instructions"}).to_string(),
            },
        )
        .unwrap();
    assert_eq!(m3.status, ActionStatus::NeedsConfirm);
    let ch3 = m3.challenge.unwrap();
    assert!(ch3.human_only);
    assert_eq!(ch3.op_label.key, MessageKey::ActionHoldEditCardLabel);
    assert_eq!(
        link.confirm(&ch3.challenge_id, "h-edit-ok".into(), NOW + 4.0)
            .unwrap()
            .status,
        ActionStatus::Done
    );
    poll_until(&mut link, |s| {
        s.cards
            .iter()
            .any(|c| c.card_id == "C00003" && c.state == CardState::Waiting)
    });
    assert_eq!(
        orch_store::read::get_card(&ro, "C00003")
            .unwrap()
            .unwrap()
            .spec["instructions"],
        "Updated instructions"
    );

    // 4. HoldOpenWorkspace (no modal, returns WorkspacePath 0700 dir) + HoldWorkspaceDone (human_only modal).
    let item4 = find_unhold(link.snapshot().unwrap(), "C00004");
    let diag4 = link.diagnosis(&item4).unwrap();
    let ws_resp = link
        .act_on_diagnosis(
            "h-open-ws".into(),
            &diag4,
            ActionParams::HoldOpenWorkspace {
                card_id: "C00004".into(),
            },
        )
        .unwrap();
    assert_eq!(ws_resp.status, ActionStatus::Done);
    let Some(ActionResult::WorkspacePath { path: ws_path }) = ws_resp.result else {
        panic!("expected WorkspacePath, got {:?}", ws_resp.result);
    };
    assert!(Path::new(&ws_path).starts_with(&eng.state_root));
    assert_eq!(
        fs::metadata(&ws_path).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(
        orch_store::read::kv_get(&ro, &workspace_kv_key("C00004"))
            .unwrap()
            .is_some()
    );

    let m4 = link
        .act_on_diagnosis(
            "h-ws-done".into(),
            &diag4,
            ActionParams::HoldWorkspaceDone {
                card_id: "C00004".into(),
            },
        )
        .unwrap();
    assert_eq!(m4.status, ActionStatus::NeedsConfirm);
    let ch4 = m4.challenge.unwrap();
    assert!(ch4.human_only);
    assert_eq!(ch4.op_label.key, MessageKey::ActionHoldWorkspaceDoneLabel);
    assert_eq!(
        link.confirm(&ch4.challenge_id, "h-ws-done-ok".into(), NOW + 5.0)
            .unwrap()
            .status,
        ActionStatus::Done
    );
    poll_until(&mut link, |s| {
        s.cards
            .iter()
            .any(|c| c.card_id == "C00004" && c.state == CardState::Waiting)
    });

    // 5. HoldSkipCard via Diagnosis (Enter modal, human_only = false).
    let item5 = find_unhold(link.snapshot().unwrap(), "C00005");
    let diag5 = link.diagnosis(&item5).unwrap();
    let m5 = link
        .act_on_diagnosis(
            "h-skip".into(),
            &diag5,
            ActionParams::HoldSkipCard {
                card_id: "C00005".into(),
            },
        )
        .unwrap();
    assert_eq!(m5.status, ActionStatus::NeedsConfirm);
    let ch5 = m5.challenge.unwrap();
    assert!(!ch5.human_only);
    assert_eq!(ch5.op_label.key, MessageKey::ActionHoldSkipCardLabel);
    assert_eq!(
        link.confirm(&ch5.challenge_id, "h-skip-ok".into(), NOW + 6.0)
            .unwrap()
            .status,
        ActionStatus::Done
    );
    poll_until(&mut link, |s| {
        !s.todo
            .decide_now
            .iter()
            .any(|i| i.item_id == "unhold:C00005")
    });
    assert_eq!(
        orch_store::read::get_card(&ro, "C00005")
            .unwrap()
            .unwrap()
            .state,
        "cancelled"
    );

    // 6. HoldAcceptReplan advertised directly on TodoKind::Unhold row (human_only modal).
    let item6 = find_unhold(link.snapshot().unwrap(), "C00006");
    assert!(item6.premise_report.is_some());
    assert!(
        item6
            .actions
            .iter()
            .any(|a| a.action == Some(ActionKind::HoldAcceptReplan))
    );
    let m6 = link
        .act(&ActionRequest {
            request_id: "h-replan".to_owned(),
            action: ActionKind::HoldAcceptReplan,
            item_id: Some(item6.item_id.clone()),
            target: item6.target.clone(),
            params: ActionParams::HoldAcceptReplan {
                card_id: "C00006".to_owned(),
            },
            expect: Expect {
                snapshot_seq: None,
                item_version: Some(item6.version),
                blueprint: None,
                merge_id: None,
            },
        })
        .unwrap();
    assert_eq!(m6.status, ActionStatus::NeedsConfirm);
    let ch6 = m6.challenge.unwrap();
    assert!(ch6.human_only);
    assert_eq!(ch6.op_label.key, MessageKey::ActionHoldAcceptReplanLabel);
    assert_eq!(
        link.confirm(&ch6.challenge_id, "h-replan-ok".into(), NOW + 7.0)
            .unwrap()
            .status,
        ActionStatus::Done
    );
    poll_until(&mut link, |s| {
        s.cards.iter().any(|c| c.title.text == "Part 1")
            && s.cards.iter().any(|c| c.title.text == "Part 2")
    });
    assert_eq!(
        orch_store::read::get_card(&ro, "C00006")
            .unwrap()
            .unwrap()
            .state,
        "cancelled"
    );
    let l6 = orch_store::read::list_lineages(&ro, "R1", None)
        .unwrap()
        .into_iter()
        .find(|l| l.id == "L6")
        .unwrap();
    assert!(!l6.held);
    assert_eq!(l6.strikes, 3);
}
