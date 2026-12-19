//! Coupling point 2 (PORTING.md S5b): the real TUI protocol driver
//! (`orch_tui::link::EngineLink<SocketClient>`) talks to the real Rust engine
//! (`HumanServer` + `EngineHandler` + `Board`) over a Unix domain socket for
//! `ux_query("detect", {})`, `ux_query("orchestration", {})`, and `cli_recheck`.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use orch_client::{EngineClient, SocketAccess, SocketClient};
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionResult, ActionStatus, CliDetect, DockerDetect,
    Expect, FolderInfo, FolderKind, Locale, LoginState, QuotaSource,
};
use orch_engine::human::handler::{Board, Desk};
use orch_engine::human::server::{HumanServer, PeerContext, ServerOptions, Stopper};
use orch_engine::peercheck::{PeerLevel, PeerVerdict};
use orch_engine::phase0::detect::{
    DetectInputs, build_detect_report, detect_platform, detect_terminal,
};
use orch_engine::uxview::EngineFacts;
use orch_tui::link::{EngineLink, LinkAccess, LinkError, Sync};

const NOW: f64 = 1_765_420_000.0;

type Screen = EngineLink<SocketClient>;

fn private_dir(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn short_tmp(tag: &str) -> PathBuf {
    let n = RandomState::new().hash_one((std::process::id(), tag, Instant::now()));
    let dir = std::env::temp_dir().join(format!("orch-do-{tag}-{:08x}", n as u32));
    private_dir(&dir);
    dir
}

struct LiveEngine {
    root: PathBuf,
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    stopper: Stopper,
    server: Option<thread::JoinHandle<std::io::Result<()>>>,
    manager: Option<thread::JoinHandle<()>>,
}

impl LiveEngine {
    fn start(board: Board, seed_work: bool) -> Self {
        let root = short_tmp("live");
        let db_path = root.join("orch.db");
        let socket = root.join("engine.sock");
        let stop_file = root.join("stop-request");
        let (handler, desk) = Desk::pair_with(stop_file, || NOW, board);

        let mut conn = orch_store::open(&db_path).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        if seed_work {
            conn.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, \
                 created_at) VALUES ('R1', '/tmp/src', '/tmp/can', 'main', 1.0)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, \
                 updated_at) VALUES ('G1', 'R1', 'goal', 'active', '[]', 1.0, 1.0)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO lineages (id, repo_id, owns_paths, test_ids, created_at, updated_at) \
                 VALUES ('L1', 'R1', '[]', '[]', 1.0, 1.0)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
                 created_at, updated_at) VALUES ('C1', 'G1', 'R1', 'L1', 'code-card', 'code', \
                 '{}', 'running', 1.0, 1.0)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, \
                 base_sha, start_tree, started_at, outcome, served_model) \
                 VALUES ('A1', 'C1', 'L1', 'build_fast', 'claude:fast', 'local', 'abc', 'def', \
                 10.0, NULL, 'claude-sonnet-4-6')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, \
                 role_tag) VALUES (20.0, 'A1', 'claude:fast', 20, 10, 'build')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, \
                 role_tag) VALUES (21.0, 'A1', 'codex:verify', 50, 20, 'sweep')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, \
                 role_tag) VALUES (22.0, 'A1', 'claude:fast', 500, 0, 'unrelated_tag')",
                [],
            )
            .unwrap();
        }

        let facts = EngineFacts::new("run-detect-orch", NOW);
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

        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let manager = thread::spawn(move || {
            let mut step = 1.0;
            while !stop_flag.load(Ordering::SeqCst) {
                if let Some(ticket) = desk.next(Duration::from_millis(10)) {
                    let now = NOW + step;
                    step += 1.0;
                    ticket.answer(|req| desk.board().answer(&mut conn, &facts, req, 1, now));
                }
            }
        });

        Self {
            root,
            socket,
            stop,
            stopper,
            server: Some(serving),
            manager: Some(manager),
        }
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
        if let Some(h) = self.server.take() {
            let _ = h.join();
        }
        if let Some(h) = self.manager.take() {
            let _ = h.join();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn detect_orchestration_and_cli_recheck_round_trip_over_socket() {
    let platform = detect_platform();
    let terminal = detect_terminal(Some("iTerm.app"), Some("truecolor"), &platform.os);
    let initial_report = build_detect_report(DetectInputs {
        at: NOW,
        clis: vec![CliDetect {
            harness: "claude".into(),
            path_display: Some("/usr/local/bin/claude".into()),
            version: Some("2.1.336".into()),
            tested: true,
            adapter: "claude".into(),
            login: LoginState::Missing,
            credential: "oauth".into(),
            model_tiers: Some(2),
            quota_source: QuotaSource::Probe,
            catalog_source: "cli".into(),
        }],
        docker: DockerDetect {
            installed: true,
            running: true,
            version: Some("27.0.0".into()),
            memory_gib: Some(8.0),
        },
        git_ok: true,
        python_ok: true,
        platform,
        terminal,
        folder: FolderInfo {
            path_display: "/tmp/demo".into(),
            kind: FolderKind::Git,
            default_branch: Some("main".into()),
            dirty_files: Some(0),
            manifests: vec!["Cargo.toml".into()],
            languages: vec!["rust".into()],
        },
        locale: Locale::Ko,
        loose_secret_accounts: Vec::new(),
        agent_terminal: false,
        tested_version_specs: BTreeMap::new(),
    });

    let board = Board::new()
        .with_detect(initial_report)
        .with_cli_probe(|harness| CliDetect {
            harness: harness.to_owned(),
            path_display: Some("/usr/local/bin/claude".into()),
            version: Some("2.1.337".into()),
            tested: true,
            adapter: harness.to_owned(),
            login: LoginState::Ok,
            credential: "oauth".into(),
            model_tiers: Some(3),
            quota_source: QuotaSource::Probe,
            catalog_source: "cli".into(),
        });

    let engine = LiveEngine::start(board, true);
    let mut link = engine.connect();

    // 1. Initial detect report validates through EngineLink::detect().
    let report = link.detect().expect("detect query");
    assert_eq!(report.clis.len(), 1);
    assert_eq!(report.clis[0].harness, "claude");
    assert_eq!(report.clis[0].login, LoginState::Missing);

    // 2. Orchestration query validates live running workers + verify_share.actual.
    let orch = link.orchestration().expect("orchestration query");
    assert_eq!(orch.roles.len(), 1);
    assert_eq!(orch.roles[0].role, "build_fast");
    assert_eq!(orch.roles[0].running_attempts, 1);
    assert_eq!(orch.workers_by_model.len(), 1);
    assert_eq!(orch.workers_by_model[0].vendor, "anthropic");
    assert_eq!(orch.workers_by_model[0].label, "claude-sonnet-4-6");
    assert_eq!(orch.workers_by_model[0].running, 1);
    assert!((orch.verify_share.actual.unwrap() - 0.7).abs() < 1e-9);

    // 3. cli_recheck invokes probe, returns ActionResult::CliDetect, and updates cached detect.
    let resp = link
        .recheck_cli("req-recheck-1".into(), "claude")
        .expect("recheck_cli");
    assert_eq!(resp.status, ActionStatus::Done);
    match resp.result {
        Some(ActionResult::CliDetect { detect }) => {
            assert_eq!(detect.harness, "claude");
            assert_eq!(detect.login, LoginState::Ok);
            assert_eq!(detect.version.as_deref(), Some("2.1.337"));
        }
        other => panic!("unexpected result: {other:?}"),
    }

    let updated = link.detect().expect("updated detect query");
    assert_eq!(updated.clis[0].login, LoginState::Ok);
    assert_eq!(updated.clis[0].version.as_deref(), Some("2.1.337"));

    // 4. Invalid harness is rejected both client-side by EngineLink and server-side by Board.
    assert!(matches!(
        link.recheck_cli("req-recheck-bad-client".into(), "bad\nharness"),
        Err(LinkError::InvalidAction)
    ));
    let bad = link
        .client_mut()
        .act(&ActionRequest {
            request_id: "req-recheck-bad-server".into(),
            action: ActionKind::CliRecheck,
            target: None,
            item_id: None,
            params: ActionParams::CliRecheck {
                harness: "bad\nharness".into(),
            },
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        })
        .expect("raw act");
    assert_eq!(bad.status, ActionStatus::Rejected);
}

#[test]
fn detect_and_cli_recheck_without_probe_refuses_and_probe_without_seed_persists() {
    // 1. Without a probe, detect falls back to default report and cli_recheck is refused (not Done).
    let engine_no_probe = LiveEngine::start(Board::new(), false);
    let mut link = engine_no_probe.connect();
    let report = link.detect().expect("default detect report");
    assert!(report.clis.is_empty());
    let before_at = report.at;
    let refused_resp = link
        .recheck_cli("req-no-probe".into(), "claude")
        .expect("recheck without probe");
    assert_eq!(refused_resp.status, ActionStatus::Rejected);
    assert!(refused_resp.result.is_none());
    let after = link.detect().expect("detect unchanged");
    assert!(after.clis.is_empty());
    assert_eq!(after.at, before_at);

    let orch = link.orchestration().expect("empty orchestration");
    assert!(orch.roles.is_empty());
    assert!(orch.workers_by_model.is_empty());
    assert_eq!(orch.verify_share.actual, None);

    // 2. With a probe and NO seeded DetectReport, cli_recheck persists its result for subsequent detect().
    let board_probe_only = Board::new().with_cli_probe(|harness| CliDetect {
        harness: harness.to_owned(),
        path_display: Some("/usr/local/bin/codex".into()),
        version: Some("0.175.0".into()),
        tested: true,
        adapter: harness.to_owned(),
        login: LoginState::Ok,
        credential: "oauth".into(),
        model_tiers: Some(2),
        quota_source: QuotaSource::Probe,
        catalog_source: "cli".into(),
    });
    let engine_probe = LiveEngine::start(board_probe_only, false);
    let mut link2 = engine_probe.connect();
    let ok = link2
        .recheck_cli("req-probe-unseeded".into(), "codex")
        .expect("recheck with probe on unseeded board");
    assert_eq!(ok.status, ActionStatus::Done);
    let after_probe = link2.detect().expect("detect reflects persisted probe");
    assert_eq!(after_probe.clis.len(), 1);
    assert_eq!(after_probe.clis[0].harness, "codex");
    assert_eq!(after_probe.clis[0].login, LoginState::Ok);
    assert_eq!(after_probe.clis[0].version.as_deref(), Some("0.175.0"));
}
