//! Coupling point 2 (PORTING.md S5b): the real TUI protocol driver
//! (`orch_tui::link::EngineLink<SocketClient>`) talks to the real Rust engine
//! (`HumanServer` + `EngineHandler` + `Board`) over a Unix domain socket for:
//! - `ux_query("peek")` + incremental `poll_peek` + redacted `ux_query("raw_log")`,
//! - `ActionParams::LandingApply` (confirm gate Enter modal, `orch/<goal_id>` branch landing,
//!   dirty-worktree `main` -> branch fallback, `landing_pending` removal, live `Landing` + `Banner`),
//! - `ActionParams::Resume` (`human_only` when lifting full stop vs immediate when lifting pause),
//! - `ActionParams::RecoveryResume` (`RecoveryBanner` -> `resume_interrupted`),
//! - `ActionParams::ExitChoice` (`Pause` and `StopAll` in foreground mode).
#![cfg(unix)]

use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use orch_client::{EngineClient as _, SocketAccess, SocketClient};
use orch_contract::{
    ActionParams, ActionRequest, ActionStatus, EngineState, Expect, GoalPhase, LandingTarget,
    LeaseState, MessageKey, RunMode, TargetRef, TextOrigin, TodoKind, ids::Kind,
};
use orch_engine::human::handler::{Board, Desk};
use orch_engine::human::server::{HumanServer, PeerContext, ServerOptions, Stopper};
use orch_engine::peercheck::{PeerLevel, PeerVerdict};
use orch_engine::uxview::EngineFacts;
use orch_engine::uxview::peek::{
    PeekStore,
    harness_event::{EventBody, ToolUse},
};
use orch_tui::link::{EngineLink, ExitChoice, LinkAccess, Sync};
use serde_json::json;

const NOW: f64 = 1_765_400_000.0;

type Screen = EngineLink<SocketClient>;

fn private_dir(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn short_tmp(tag: &str) -> PathBuf {
    let n = RandomState::new().hash_one((std::process::id(), tag, Instant::now()));
    let dir = std::env::temp_dir().join(format!("orch-plc-{tag}-{:08x}", n as u32));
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
        .expect("git command failed to spawn");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Create a person's source git repo (`src`, branch `main`) and a canonical bare repo (`can`)
/// that has one extra merged commit on `refs/heads/main`.
fn setup_source_and_canonical_repos_with_branch(
    root: &Path,
    default_branch: &str,
    extra_commits: usize,
) -> (PathBuf, PathBuf, String) {
    let src = root.join("src");
    let can = root.join("can.git");
    let work = root.join("work");
    fs::create_dir_all(&src).unwrap();

    run_git(&src, &["init", "-b", default_branch]);
    run_git(&src, &["config", "user.name", "Tester"]);
    run_git(&src, &["config", "user.email", "tester@example.com"]);
    fs::write(src.join("README.md"), "base\n").unwrap();
    run_git(&src, &["add", "README.md"]);
    run_git(&src, &["commit", "-m", "initial"]);

    run_git(
        root,
        &[
            "clone",
            "--bare",
            src.to_str().unwrap(),
            can.to_str().unwrap(),
        ],
    );
    if default_branch != "main" {
        let base_sha = run_git(&src, &["rev-parse", "HEAD"]);
        run_git(&can, &["update-ref", "refs/heads/main", &base_sha]);
    }
    run_git(
        root,
        &["clone", can.to_str().unwrap(), work.to_str().unwrap()],
    );
    run_git(&work, &["checkout", "-B", "main", "origin/main"]);
    run_git(&work, &["config", "user.name", "Orch"]);
    run_git(&work, &["config", "user.email", "orch@example.com"]);
    for i in 1..=extra_commits {
        let fname = format!("feature_{i}.txt");
        fs::write(work.join(&fname), format!("landed feature {i}\n")).unwrap();
        run_git(&work, &["add", &fname]);
        run_git(&work, &["commit", "-m", &format!("goal work {i}")]);
    }
    run_git(&work, &["push", "origin", "HEAD:refs/heads/main"]);

    let canonical_sha = run_git(&can, &["rev-parse", "refs/heads/main"]);
    (src, can, canonical_sha)
}

fn setup_source_and_canonical_repos(root: &Path) -> (PathBuf, PathBuf, String) {
    setup_source_and_canonical_repos_with_branch(root, "main", 1)
}

enum MgmtCmd {
    PauseForLeaseLoss(mpsc::SyncSender<()>),
    Publish(mpsc::SyncSender<()>),
}

struct LiveEngine {
    root: PathBuf,
    /// Where `seed_db` puts the person's repositories: a sibling of the state root, as the guard
    /// landing re-checks refuses a source inside it.
    repos: PathBuf,
    socket: PathBuf,
    stop_file: PathBuf,
    peek_store: Arc<Mutex<PeekStore>>,
    mgmt_tx: mpsc::Sender<MgmtCmd>,
    stop: Arc<AtomicBool>,
    stopper: Stopper,
    server: Option<thread::JoinHandle<std::io::Result<()>>>,
    manager: Option<thread::JoinHandle<()>>,
}

impl LiveEngine {
    fn start(
        tag: &str,
        run_mode: RunMode,
        seed_db: impl FnOnce(&mut orch_store::Connection, &Path) + Send + 'static,
    ) -> Self {
        let root = short_tmp(tag);
        let repos = short_tmp(&format!("{tag}-repos"));
        let db_path = root.join("orch.db");
        let socket = root.join("engine.sock");
        let stop_file = root.join("stop-request");

        let mut conn = orch_store::open(&db_path).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        seed_db(&mut conn, &repos);

        let board = Board::new().with_state_root(root.clone());
        let peek_store = board.peek_store();
        let (handler, desk) = Desk::pair_with(stop_file.clone(), || NOW, board);

        let mut facts = EngineFacts::new("run-plc-1", NOW - 10.0);
        facts.modes.run_mode = run_mode;
        if run_mode == RunMode::Foreground {
            facts.lease = LeaseState::Held;
        }
        desk.board().publish(&conn, &facts, NOW).unwrap();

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
        let server = HumanServer::bind(&socket, Arc::new(handler), opts).unwrap();
        let stopper = server.stopper();
        let server_thread = thread::spawn(move || server.serve());

        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let (mgmt_tx, mgmt_rx) = mpsc::channel::<MgmtCmd>();
        let manager_thread = thread::spawn(move || {
            let mut tick_now = NOW;
            while !stop_flag.load(Ordering::Relaxed) {
                while let Ok(cmd) = mgmt_rx.try_recv() {
                    tick_now += 1.0;
                    match cmd {
                        MgmtCmd::PauseForLeaseLoss(ack) => {
                            orch_store::write(&mut conn, |tx| {
                                orch_engine::control::pause_for_lease_loss(tx, tick_now)
                                    .map_err(|_| orch_store::StoreError::Invalid("pause failed"))
                            })
                            .unwrap();
                            facts.lease = desk.board().lease_state();
                            desk.board().publish(&conn, &facts, tick_now).unwrap();
                            let _ = ack.send(());
                        }
                        MgmtCmd::Publish(ack) => {
                            desk.board().publish(&conn, &facts, tick_now).unwrap();
                            let _ = ack.send(());
                        }
                    }
                }
                if let Some(ticket) = desk.next(Duration::from_millis(15)) {
                    tick_now += 1.0;
                    ticket.answer(|req| desk.board().answer(&mut conn, &facts, req, 1, tick_now));
                }
            }
        });

        Self {
            root,
            repos,
            socket,
            stop_file,
            peek_store,
            mgmt_tx,
            stop,
            stopper,
            server: Some(server_thread),
            manager: Some(manager_thread),
        }
    }

    fn connect(&self) -> Screen {
        let client = SocketClient::foreground(self.socket.clone());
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

    fn pause_for_lease_loss(&self) {
        let (tx, rx) = mpsc::sync_channel(1);
        self.mgmt_tx.send(MgmtCmd::PauseForLeaseLoss(tx)).unwrap();
        rx.recv().unwrap();
    }

    fn publish_now(&self) {
        let (tx, rx) = mpsc::sync_channel(1);
        self.mgmt_tx.send(MgmtCmd::Publish(tx)).unwrap();
        rx.recv().unwrap();
    }
}

impl Drop for LiveEngine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.stopper.stop();
        if let Some(h) = self.manager.take() {
            let _ = h.join();
        }
        if let Some(h) = self.server.take() {
            let _ = h.join();
        }
        let _ = fs::remove_dir_all(&self.root);
        let _ = fs::remove_dir_all(&self.repos);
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
fn peek_and_raw_log_over_real_unix_socket() {
    let engine = LiveEngine::start("peek", RunMode::Unattended, |conn, _| {
        orch_store::write(conn, |tx| {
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
                    prompt: "peek test",
                    state: "active",
                    milestone: Some("M1"),
                    allowed_effects: &[],
                    created_at: Some(NOW - 400.0),
                },
                NOW - 400.0,
            )?;
            orch_store::v4::set_goal_phase(tx, "G1", "running", NOW - 400.0)?;
            orch_store::work::insert_lineage(tx, "L1", "R1", &[], &[], NOW - 400.0)?;
            let spec = json!({"title": "Implement parser"});
            orch_store::work::insert_cards(
                tx,
                &[orch_store::work::NewCard {
                    id: "C00001",
                    goal_id: "G1",
                    repo_id: "R1",
                    lineage_id: "L1",
                    slug: "parser",
                    kind: "build",
                    spec: &spec,
                    depends_on: &[],
                    state: "running",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: None,
                    hold_kind: None,
                    created_at: Some(NOW - 300.0),
                }],
                NOW - 300.0,
            )?;
            tx.execute(
                "INSERT INTO attempts \
                 (id, card_id, lineage_id, role, offering_id, host_id, base_sha, start_tree, started_at) \
                 VALUES ('A00001', 'C00001', 'L1', 'build', 'claude-sonnet', 'local', \
                         '1111111111111111111111111111111111111111', \
                         '2222222222222222222222222222222222222222', ?1)",
                [NOW - 200.0],
            )?;
            Ok(())
        })
        .unwrap();
    });

    {
        let mut store = engine.peek_store.lock().unwrap();
        assert!(store.start_attempt("A00001", "C00001", None));
        store.record_body(
            "A00001",
            NOW - 10.0,
            &EventBody::ToolUse(ToolUse {
                id: Some("t1".into()),
                name: "Bash".into(),
                input: json!({"command": "cargo test -q"}),
            }),
        );
        store.record_raw_chunk(
            "A00001",
            "starting parser tests\nTOKEN=sk-ant-api03-AAAAAAAAAAAAAAAAAAAA\nall green\n",
        );
    }

    let mut screen = engine.connect();
    let t0 = Instant::now();
    let mut live = screen.peek("C00001", "A00001", t0).unwrap();
    assert_eq!(live.view().card_id, "C00001");
    assert_eq!(live.view().attempt_id, "A00001");
    assert_eq!(live.view().entries.len(), 1);
    assert_eq!(live.view().raw_pages, 1);

    // Push a second event and poll after 2s to verify incremental since_index advancing.
    {
        let mut store = engine.peek_store.lock().unwrap();
        store.record_body(
            "A00001",
            NOW - 5.0,
            &EventBody::ToolUse(ToolUse {
                id: Some("t2".into()),
                name: "Edit".into(),
                input: json!({"file_path": "src/lib.rs"}),
            }),
        );
    }
    assert!(
        !screen
            .poll_peek(&mut live, t0 + Duration::from_millis(200))
            .unwrap()
    );
    assert!(
        screen
            .poll_peek(&mut live, t0 + Duration::from_secs(2))
            .unwrap()
    );
    assert_eq!(live.view().entries.len(), 2);
    assert!(live.view().next_index >= 2);

    // Raw log page returns sanitized, redacted worker lines.
    let page = screen.raw_log(&live, 0).unwrap();
    assert_eq!(page.page, 0);
    assert_eq!(page.pages, 1);
    assert!(page.lines.iter().all(|l| l.origin == TextOrigin::Worker));
    let joined: String = page
        .lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("starting parser tests"));
    assert!(joined.contains("all green"));
    assert!(
        !joined.contains("sk-ant-api03-AAAAAAAAAAAAAAAAAAAA"),
        "raw_log leaked secret: {joined}"
    );
}

#[test]
fn landing_apply_branch_and_dirty_main_fallback_over_real_unix_socket() {
    let repo_holder = Arc::new(Mutex::new((PathBuf::new(), PathBuf::new(), String::new())));
    let holder_setup = Arc::clone(&repo_holder);

    let engine = LiveEngine::start("land", RunMode::Unattended, move |conn, repos| {
        let (src, can, sha) = setup_source_and_canonical_repos(repos);
        *holder_setup.lock().unwrap() = (src.clone(), can.clone(), sha);

        orch_store::write(conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', ?1, ?2, 'main', ?3)",
                (src.to_str().unwrap(), can.to_str().unwrap(), NOW - 500.0),
            )?;
            for (gid, prompt) in [("G1", "first goal"), ("G2", "second goal")] {
                orch_store::work::insert_goal(
                    tx,
                    &orch_store::work::NewGoal {
                        id: gid,
                        repo_id: "R1",
                        prompt,
                        state: "done",
                        milestone: Some("M1"),
                        allowed_effects: &[],
                        created_at: Some(NOW - 400.0),
                    },
                    NOW - 400.0,
                )?;
                orch_store::v4::set_goal_phase(tx, gid, "briefing", NOW - 100.0)?;
            }
            Ok(())
        })
        .unwrap();
    });

    let (src_repo, _can_repo, canonical_sha) = repo_holder.lock().unwrap().clone();
    let mut screen = engine.connect();

    // Both G1 and G2 surface landing_pending in Snapshot.todo.fyi.
    let g1_item_version = {
        let snap = screen.snapshot().unwrap();
        let item = snap
            .todo
            .fyi
            .iter()
            .find(|i| i.item_id == "landing_pending:G1" && i.kind == TodoKind::LandingPending)
            .expect("expected landing_pending:G1 in todo.fyi");
        item.version
    };

    // 1. Landing G1 onto orch/G1 branch requires Enter confirm (not human_only).
    let req_g1 = ActionRequest {
        request_id: "land-g1".into(),
        action: orch_contract::ActionKind::LandingApply,
        item_id: Some("landing_pending:G1".into()),
        target: Some(TargetRef::new(Kind::Goal, "G1").unwrap()),
        params: ActionParams::LandingApply {
            goal_id: "G1".into(),
            target: LandingTarget::Branch,
            branch: None,
        },
        expect: Expect {
            snapshot_seq: Some(screen.snapshot().unwrap().seq),
            item_version: Some(g1_item_version),
            blueprint: None,
            merge_id: None,
        },
    };
    let resp1 = screen.act(&req_g1).unwrap();
    assert_eq!(resp1.status, ActionStatus::NeedsConfirm);
    let challenge1 = resp1.challenge.expect("expected confirm challenge");
    assert!(!challenge1.human_only);
    assert_eq!(challenge1.op, orch_contract::ActionKind::LandingApply);
    assert_eq!(challenge1.op_label.key, MessageKey::ConfirmLandingBranch);
    assert_eq!(
        challenge1.op_label.args.get("ref"),
        Some(&orch_contract::Scalar::Str("orch/G1".into()))
    );
    assert_eq!(
        challenge1.op_label.args.get("commits"),
        Some(&orch_contract::Scalar::Int(1))
    );
    assert!(challenge1.op_label.text_args.is_empty());

    let done1 = screen
        .confirm(
            &challenge1.challenge_id,
            "land-g1-confirm".into(),
            NOW + 5.0,
        )
        .unwrap();
    assert_eq!(done1.status, ActionStatus::Done);
    assert_eq!(
        run_git(&src_repo, &["rev-parse", "refs/heads/orch/G1"]),
        canonical_sha
    );

    poll_until(&mut screen, |s| {
        s.goals
            .iter()
            .any(|g| g.goal_id == "G1" && g.phase == GoalPhase::Landed)
            && s.todo.fyi.iter().all(|i| i.item_id != "landing_pending:G1")
            && s.banners.iter().any(|b| {
                b.banner_id == "landing:G1" && b.message.key == MessageKey::BriefLandingDoneBranch
            })
    });

    // 2. Dirty worktree in src_repo forces Main landing on G2 to fall back safely to orch/G2.
    fs::write(src_repo.join("README.md"), "uncommitted local edit\n").unwrap();
    let g2_item_version = screen
        .snapshot()
        .unwrap()
        .todo
        .fyi
        .iter()
        .find(|i| i.item_id == "landing_pending:G2")
        .unwrap()
        .version;
    let req_g2 = ActionRequest {
        request_id: "land-g2".into(),
        action: orch_contract::ActionKind::LandingApply,
        item_id: Some("landing_pending:G2".into()),
        target: Some(TargetRef::new(Kind::Goal, "G2").unwrap()),
        params: ActionParams::LandingApply {
            goal_id: "G2".into(),
            target: LandingTarget::Main,
            branch: None,
        },
        expect: Expect {
            snapshot_seq: Some(screen.snapshot().unwrap().seq),
            item_version: Some(g2_item_version),
            blueprint: None,
            merge_id: None,
        },
    };
    let resp2 = screen.act(&req_g2).unwrap();
    assert_eq!(resp2.status, ActionStatus::NeedsConfirm);
    let challenge2 = resp2.challenge.expect("expected confirm challenge for G2");
    assert!(!challenge2.human_only);
    assert_eq!(challenge2.op, orch_contract::ActionKind::LandingApply);
    assert_eq!(challenge2.op_label.key, MessageKey::ConfirmLandingMain);
    assert_eq!(
        challenge2.op_label.args.get("commits"),
        Some(&orch_contract::Scalar::Int(1))
    );
    assert_eq!(
        challenge2.op_label.text_args.get("branch"),
        Some(&orch_contract::DisplayText::new("main", TextOrigin::Human))
    );
    let done2 = screen
        .confirm(
            &challenge2.challenge_id,
            "land-g2-confirm".into(),
            NOW + 10.0,
        )
        .unwrap();
    assert_eq!(done2.status, ActionStatus::Done);

    // Fallback branch landed, person's dirty README.md left completely untouched.
    assert_eq!(
        run_git(&src_repo, &["rev-parse", "refs/heads/orch/G2"]),
        canonical_sha
    );
    assert_eq!(
        fs::read_to_string(src_repo.join("README.md")).unwrap(),
        "uncommitted local edit\n"
    );
    poll_until(&mut screen, |s| {
        s.goals
            .iter()
            .any(|g| g.goal_id == "G2" && g.phase == GoalPhase::Landed)
            && s.banners.iter().any(|b| {
                b.banner_id == "landing:G2"
                    && b.message.key == MessageKey::BriefLandingFallbackDirty
            })
    });
}

/// §27.5 `landing_apply`: the name that `brief.landing.branch_moved` suggests is the person's to
/// choose, and only such a name.
#[test]
fn landing_on_the_suggested_branch_leaves_the_persons_branch_alone() {
    let repo_holder = Arc::new(Mutex::new((PathBuf::new(), String::new())));
    let holder_setup = Arc::clone(&repo_holder);
    let engine = LiveEngine::start("land-on", RunMode::Unattended, move |conn, repos| {
        let (src, can, sha) = setup_source_and_canonical_repos(repos);
        run_git(&src, &["branch", "orch/G1"]);
        *holder_setup.lock().unwrap() = (src.clone(), sha);
        orch_store::write(conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', ?1, ?2, 'main', ?3)",
                (src.to_str().unwrap(), can.to_str().unwrap(), NOW - 500.0),
            )?;
            let goal = orch_store::work::NewGoal {
                id: "G1",
                repo_id: "R1",
                prompt: "first goal",
                state: "done",
                milestone: Some("M1"),
                allowed_effects: &[],
                created_at: Some(NOW - 400.0),
            };
            orch_store::work::insert_goal(tx, &goal, NOW - 400.0)?;
            orch_store::v4::set_goal_phase(tx, "G1", "briefing", NOW - 100.0)
        })
        .unwrap();
    });
    let (src, sha) = repo_holder.lock().unwrap().clone();
    let theirs = run_git(&src, &["rev-parse", "refs/heads/orch/G1"]);
    let mut screen = SocketClient::foreground(engine.socket.clone());
    screen.hello().unwrap();
    let request = |id: &str, params, goal| {
        let expect = Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        };
        ActionRequest::new(id, params, None, goal, expect)
    };
    let mut ask = |id: &str, target, branch: &str| {
        let params = ActionParams::LandingApply {
            goal_id: "G1".into(),
            target,
            branch: Some(branch.into()),
        };
        let goal = TargetRef::new(Kind::Goal, "G1").unwrap();
        screen.act(&request(id, params, Some(goal))).unwrap()
    };
    for (n, target, branch) in [
        (1, LandingTarget::Branch, "main"),
        (2, LandingTarget::Branch, "orch/G2"),
        (3, LandingTarget::Branch, "orch/G1-02"),
        (4, LandingTarget::Main, "orch/G1-2"),
    ] {
        let answer = ask(&format!("bad-{n}"), target, branch);
        assert_eq!(answer.error.expect(branch).code, "bad_request", "{branch}");
    }
    let asked = ask("land", LandingTarget::Branch, "orch/G1-2");
    let challenge = asked.challenge.expect("a challenge");
    assert_eq!(
        challenge.op_label.args.get("ref"),
        Some(&orch_contract::Scalar::Str("orch/G1-2".into()))
    );
    let yes = ActionParams::Confirm {
        challenge_id: challenge.challenge_id,
    };
    let done = screen.act(&request("land-yes", yes, None)).unwrap();
    assert_eq!(done.status, ActionStatus::Done);
    assert_eq!(run_git(&src, &["rev-parse", "refs/heads/orch/G1-2"]), sha);
    assert_eq!(run_git(&src, &["rev-parse", "refs/heads/orch/G1"]), theirs);
    assert_ne!(theirs, sha);
}

#[test]
fn landing_pending_reappears_and_relands_safely_after_reverted_landing() {
    let repo_holder = Arc::new(Mutex::new((PathBuf::new(), String::new())));
    let holder_setup = Arc::clone(&repo_holder);

    let engine = LiveEngine::start("reland", RunMode::Unattended, move |conn, repos| {
        let (src, can, canonical_sha) = setup_source_and_canonical_repos(repos);
        let initial_sha = run_git(&src, &["rev-parse", "refs/heads/main"]);
        // Simulate an earlier landing (`orch/G3` at `canonical_sha`) followed by a full goal undo
        // that moved `orch/G3` to `initial_sha` and appended a `reverted` landing row, after which
        // the goal completed again into `done/briefing`.
        run_git(&src, &["update-ref", "refs/heads/orch/G3", &initial_sha]);
        *holder_setup.lock().unwrap() = (src.clone(), canonical_sha.clone());

        orch_store::write(conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', ?1, ?2, 'main', ?3)",
                (src.to_str().unwrap(), can.to_str().unwrap(), NOW - 500.0),
            )?;
            orch_store::work::insert_goal(
                tx,
                &orch_store::work::NewGoal {
                    id: "G3",
                    repo_id: "R1",
                    prompt: "reland after undo",
                    state: "done",
                    milestone: Some("M1"),
                    allowed_effects: &[],
                    created_at: Some(NOW - 400.0),
                },
                NOW - 400.0,
            )?;
            orch_store::v4::set_goal_phase(tx, "G3", "briefing", NOW - 100.0)?;
            orch_store::work::insert_lineage(tx, "L3", "R1", &[], &[], NOW - 400.0)?;
            let spec = json!({"title": "Merged card"});
            orch_store::work::insert_cards(
                tx,
                &[orch_store::work::NewCard {
                    id: "C00003",
                    goal_id: "G3",
                    repo_id: "R1",
                    lineage_id: "L3",
                    slug: "merged-card",
                    kind: "build",
                    spec: &spec,
                    depends_on: &[],
                    state: "merged",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: None,
                    hold_kind: None,
                    created_at: Some(NOW - 350.0),
                }],
                NOW - 350.0,
            )?;
            tx.execute(
                "INSERT INTO merges (id, repo_id, card_id, status, enqueued_at, updated_at) \
                 VALUES ('M1', 'R1', 'C00003', 'merged', ?1, ?1)",
                [NOW - 320.0],
            )?;
            // History: [landed(old_sha), reverted(initial_sha)] — orch/G3 is currently at initial_sha.
            orch_store::v4::insert_landing(
                tx,
                &orch_store::v4::NewLanding {
                    goal_id: "G3",
                    repo_id: "R1",
                    target: "branch",
                    branch: "orch/G3",
                    remote: None,
                    sha: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
                    state: "landed",
                    undo_of_merge_id: None,
                    now: NOW - 300.0,
                },
            )?;
            orch_store::v4::insert_landing(
                tx,
                &orch_store::v4::NewLanding {
                    goal_id: "G3",
                    repo_id: "R1",
                    target: "branch",
                    branch: "orch/G3",
                    remote: None,
                    sha: Some(&initial_sha),
                    state: "reverted",
                    undo_of_merge_id: Some("M1"),
                    now: NOW - 200.0,
                },
            )?;
            Ok(())
        })
        .unwrap();
    });

    let (src_repo, canonical_sha) = repo_holder.lock().unwrap().clone();
    let mut screen = engine.connect();

    // Before re-landing, landing_pending:G3 MUST appear exactly once despite prior landed row.
    let g3_pending: Vec<_> = screen
        .snapshot()
        .unwrap()
        .todo
        .fyi
        .iter()
        .filter(|i| i.item_id == "landing_pending:G3" && i.kind == TodoKind::LandingPending)
        .collect();
    assert_eq!(
        g3_pending.len(),
        1,
        "expected landing_pending:G3 after [landed, reverted] history"
    );
    let item_version = g3_pending[0].version;

    let req = ActionRequest {
        request_id: "reland-g3".into(),
        action: orch_contract::ActionKind::LandingApply,
        item_id: Some("landing_pending:G3".into()),
        target: Some(TargetRef::new(Kind::Goal, "G3").unwrap()),
        params: ActionParams::LandingApply {
            goal_id: "G3".into(),
            target: LandingTarget::Branch,
            branch: None,
        },
        expect: Expect {
            snapshot_seq: Some(screen.snapshot().unwrap().seq),
            item_version: Some(item_version),
            blueprint: None,
            merge_id: None,
        },
    };
    let resp = screen.act(&req).unwrap();
    assert_eq!(resp.status, ActionStatus::NeedsConfirm);
    let challenge = resp.challenge.expect("expected confirm challenge for G3");
    let done = screen
        .confirm(
            &challenge.challenge_id,
            "reland-g3-confirm".into(),
            NOW + 5.0,
        )
        .unwrap();
    assert_eq!(
        done.status,
        ActionStatus::Done,
        "re-landing after revert should CAS against the reverted branch SHA and succeed"
    );
    assert_eq!(
        run_git(&src_repo, &["rev-parse", "refs/heads/orch/G3"]),
        canonical_sha
    );

    // After re-landing, landing_pending:G3 count drops from 1 to 0.
    poll_until(&mut screen, |s| {
        s.goals
            .iter()
            .any(|g| g.goal_id == "G3" && g.phase == GoalPhase::Landed)
            && s.todo
                .fyi
                .iter()
                .filter(|i| i.item_id == "landing_pending:G3")
                .count()
                == 0
    });
}

#[test]
fn control_resume_recovery_resume_and_exit_choice_over_real_unix_socket() {
    let engine = LiveEngine::start("ctrl", RunMode::Foreground, |conn, _| {
        orch_store::write(conn, |tx| {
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
                    prompt: "foreground goal",
                    state: "active",
                    milestone: Some("M1"),
                    allowed_effects: &[],
                    created_at: Some(NOW - 400.0),
                },
                NOW - 400.0,
            )?;
            orch_store::v4::set_goal_phase(tx, "G1", "running", NOW - 400.0)?;
            orch_store::work::insert_lineage(tx, "L1", "R1", &[], &[], NOW - 400.0)?;
            let spec = json!({"title": "Active card"});
            orch_store::work::insert_cards(
                tx,
                &[orch_store::work::NewCard {
                    id: "C00001",
                    goal_id: "G1",
                    repo_id: "R1",
                    lineage_id: "L1",
                    slug: "active-card",
                    kind: "build",
                    spec: &spec,
                    depends_on: &[],
                    state: "running",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: None,
                    hold_kind: None,
                    created_at: Some(NOW - 300.0),
                }],
                NOW - 300.0,
            )?;
            Ok(())
        })
        .unwrap();
    });

    let mut screen = engine.connect();

    // 1. Full stop -> Resume requires HumanOnly confirmation, then confirm clears full stop.
    let stop_resp = screen.stop_all("stop-1".into()).unwrap();
    assert_eq!(stop_resp.status, ActionStatus::Done);
    poll_until(&mut screen, |s| {
        s.engine.stops.iter().any(|st| st.scope == "all")
            && s.todo
                .decide_now
                .iter()
                .any(|i| i.item_id == "resume_all:all")
    });

    let resume_all_version = screen
        .snapshot()
        .unwrap()
        .todo
        .decide_now
        .iter()
        .find(|i| i.item_id == "resume_all:all")
        .unwrap()
        .version;
    let resume_all_req = ActionRequest {
        request_id: "res-full-1".into(),
        action: orch_contract::ActionKind::Resume,
        item_id: Some("resume_all:all".into()),
        target: None,
        params: ActionParams::Resume {
            scope: "all".into(),
            target: None,
        },
        expect: Expect {
            snapshot_seq: Some(screen.snapshot().unwrap().seq),
            item_version: Some(resume_all_version),
            blueprint: None,
            merge_id: None,
        },
    };
    let challenge_resp = screen.act(&resume_all_req).unwrap();
    assert_eq!(challenge_resp.status, ActionStatus::NeedsConfirm);
    let challenge_full = challenge_resp
        .challenge
        .as_ref()
        .expect("expected human_only confirm challenge");
    assert!(
        challenge_full.human_only,
        "lifting a full stop must require human_only confirmation"
    );
    assert_eq!(challenge_full.op_label.key, MessageKey::ConfirmResumeAll);
    let confirmed = screen
        .confirm(
            &challenge_full.challenge_id,
            "res-full-confirm".into(),
            NOW + 5.0,
        )
        .unwrap();
    assert_eq!(confirmed.status, ActionStatus::Done);
    poll_until(&mut screen, |s| s.engine.stops.is_empty());

    // 2. Plain pause via ExitChoice::Pause -> Resume runs immediately without confirmation!
    let ex_pause = screen
        .exit_choice("ex-pause".into(), ExitChoice::Pause)
        .unwrap();
    assert_eq!(ex_pause.status, ActionStatus::Done);
    poll_until(&mut screen, |s| {
        s.engine.state == EngineState::Paused
            && s.todo
                .decide_now
                .iter()
                .any(|i| i.item_id == "resume_pause:all")
    });

    let resume_pause_version = screen
        .snapshot()
        .unwrap()
        .todo
        .decide_now
        .iter()
        .find(|i| i.item_id == "resume_pause:all")
        .unwrap()
        .version;
    let resume_pause_req = ActionRequest {
        request_id: "res-pause-1".into(),
        action: orch_contract::ActionKind::Resume,
        item_id: Some("resume_pause:all".into()),
        target: None,
        params: ActionParams::Resume {
            scope: "all".into(),
            target: None,
        },
        expect: Expect {
            snapshot_seq: Some(screen.snapshot().unwrap().seq),
            item_version: Some(resume_pause_version),
            blueprint: None,
            merge_id: None,
        },
    };
    let resumed_pause = screen.act(&resume_pause_req).unwrap();
    assert_eq!(resumed_pause.status, ActionStatus::Done);
    poll_until(&mut screen, |s| s.engine.state == EngineState::Running);

    // 3. Foreground lease-loss pause -> RecoveryBanner appears -> resume_interrupted clears it!
    engine.pause_for_lease_loss();
    poll_until(&mut screen, |s| s.recovery.is_some());
    let banner = screen.snapshot().unwrap().recovery.clone().unwrap();
    assert_eq!(banner.cause, "lease_lost");
    assert_eq!(banner.goal_ids, vec!["G1"]);
    assert_eq!(banner.cards_left, 1);

    let rec_resp = screen.resume_interrupted("rec-1".into(), &banner).unwrap();
    assert_eq!(rec_resp.status, ActionStatus::Done);
    poll_until(&mut screen, |s| {
        s.recovery.is_none() && s.engine.state == EngineState::Running
    });

    // 4. Foreground ExitChoice::StopAll records full stop and writes stop-request file.
    let _ = fs::remove_file(&engine.stop_file);
    engine.publish_now();
    let ex_stop = screen
        .exit_choice("ex-stop".into(), ExitChoice::StopAll)
        .unwrap();
    assert_eq!(ex_stop.status, ActionStatus::Done);
    assert!(
        engine.stop_file.is_file(),
        "foreground ExitChoice::StopAll must write stop-request file"
    );
    poll_until(&mut screen, |s| {
        s.engine.stops.iter().any(|st| st.scope == "all")
    });
}

#[test]
fn landing_confirm_reports_non_main_default_branch_and_commit_count_over_real_unix_socket() {
    let repo_holder = Arc::new(Mutex::new((PathBuf::new(), PathBuf::new(), String::new())));
    let holder_setup = Arc::clone(&repo_holder);

    let engine = LiveEngine::start("land-trunk", RunMode::Unattended, move |conn, repos| {
        let (src, can, sha) = setup_source_and_canonical_repos_with_branch(repos, "trunk", 2);
        *holder_setup.lock().unwrap() = (src.clone(), can.clone(), sha);

        orch_store::write(conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', ?1, ?2, 'trunk', ?3)",
                (src.to_str().unwrap(), can.to_str().unwrap(), NOW - 500.0),
            )?;
            for (gid, prompt) in [("G1", "branch goal"), ("G2", "trunk goal")] {
                orch_store::work::insert_goal(
                    tx,
                    &orch_store::work::NewGoal {
                        id: gid,
                        repo_id: "R1",
                        prompt,
                        state: "done",
                        milestone: Some("M1"),
                        allowed_effects: &[],
                        created_at: Some(NOW - 400.0),
                    },
                    NOW - 400.0,
                )?;
                orch_store::v4::set_goal_phase(tx, gid, "briefing", NOW - 100.0)?;
            }
            Ok(())
        })
        .unwrap();
    });

    let (src_repo, _can_repo, canonical_sha) = repo_holder.lock().unwrap().clone();
    let mut screen = engine.connect();

    // 1. Branch landing modal carries `ConfirmLandingBranch` with `ref = orch/G1` and `commits = 2`.
    let g1_item_version = screen
        .snapshot()
        .unwrap()
        .todo
        .fyi
        .iter()
        .find(|i| i.item_id == "landing_pending:G1")
        .unwrap()
        .version;
    let req_branch = ActionRequest {
        request_id: "land-trunk-g1".into(),
        action: orch_contract::ActionKind::LandingApply,
        item_id: Some("landing_pending:G1".into()),
        target: Some(TargetRef::new(Kind::Goal, "G1").unwrap()),
        params: ActionParams::LandingApply {
            goal_id: "G1".into(),
            target: LandingTarget::Branch,
            branch: None,
        },
        expect: Expect {
            snapshot_seq: Some(screen.snapshot().unwrap().seq),
            item_version: Some(g1_item_version),
            blueprint: None,
            merge_id: None,
        },
    };
    let resp_branch = screen.act(&req_branch).unwrap();
    assert_eq!(resp_branch.status, ActionStatus::NeedsConfirm);
    let ch_branch = resp_branch.challenge.expect("expected branch challenge");
    assert!(!ch_branch.human_only);
    assert_eq!(ch_branch.op_label.key, MessageKey::ConfirmLandingBranch);
    assert_eq!(
        ch_branch.op_label.args.get("ref"),
        Some(&orch_contract::Scalar::Str("orch/G1".into()))
    );
    assert_eq!(
        ch_branch.op_label.args.get("commits"),
        Some(&orch_contract::Scalar::Int(2))
    );
    assert!(ch_branch.op_label.text_args.is_empty());
    assert_eq!(
        screen
            .confirm(
                &ch_branch.challenge_id,
                "land-trunk-g1-confirm".into(),
                NOW + 5.0,
            )
            .unwrap()
            .status,
        ActionStatus::Done
    );
    assert_eq!(
        run_git(&src_repo, &["rev-parse", "refs/heads/orch/G1"]),
        canonical_sha
    );

    // 2. Default-branch landing modal carries `ConfirmLandingMain` with real default branch
    //    `trunk` as `TextOrigin::Human` and `commits = 2`, then fast-forwards `trunk`.
    let g2_item_version = screen
        .snapshot()
        .unwrap()
        .todo
        .fyi
        .iter()
        .find(|i| i.item_id == "landing_pending:G2")
        .unwrap()
        .version;
    let req_main = ActionRequest {
        request_id: "land-trunk-g2".into(),
        action: orch_contract::ActionKind::LandingApply,
        item_id: Some("landing_pending:G2".into()),
        target: Some(TargetRef::new(Kind::Goal, "G2").unwrap()),
        params: ActionParams::LandingApply {
            goal_id: "G2".into(),
            target: LandingTarget::Main,
            branch: None,
        },
        expect: Expect {
            snapshot_seq: Some(screen.snapshot().unwrap().seq),
            item_version: Some(g2_item_version),
            blueprint: None,
            merge_id: None,
        },
    };
    let resp_main = screen.act(&req_main).unwrap();
    assert_eq!(resp_main.status, ActionStatus::NeedsConfirm);
    let ch_main = resp_main
        .challenge
        .expect("expected default-branch challenge");
    assert!(!ch_main.human_only);
    assert_eq!(ch_main.op_label.key, MessageKey::ConfirmLandingMain);
    assert_eq!(
        ch_main.op_label.args.get("commits"),
        Some(&orch_contract::Scalar::Int(2))
    );
    assert_eq!(
        ch_main.op_label.text_args.get("branch"),
        Some(&orch_contract::DisplayText::new("trunk", TextOrigin::Human))
    );
    assert_eq!(
        screen
            .confirm(
                &ch_main.challenge_id,
                "land-trunk-g2-confirm".into(),
                NOW + 10.0,
            )
            .unwrap()
            .status,
        ActionStatus::Done
    );
    assert_eq!(
        run_git(&src_repo, &["rev-parse", "refs/heads/trunk"]),
        canonical_sha
    );
}

#[test]
fn landing_confirm_handles_local_source_commits_and_rejects_unrelated_history() {
    let repo_holder = Arc::new(Mutex::new((PathBuf::new(), PathBuf::new(), String::new())));
    let holder_setup = Arc::clone(&repo_holder);

    let engine = LiveEngine::start("land-div", RunMode::Unattended, move |conn, repos| {
        let (src, can, sha) = setup_source_and_canonical_repos_with_branch(repos, "trunk", 2);
        // Add a local commit ONLY on source `trunk` so its tip is not in canonical.
        run_git(
            &src,
            &["commit", "--allow-empty", "-m", "local trunk commit"],
        );
        *holder_setup.lock().unwrap() = (src.clone(), can.clone(), sha);

        orch_store::write(conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', ?1, ?2, 'trunk', ?3)",
                (src.to_str().unwrap(), can.to_str().unwrap(), NOW - 500.0),
            )?;
            for (gid, prompt) in [
                ("G1", "diverged branch"),
                ("G2", "diverged main"),
                ("G3", "orphan"),
            ] {
                orch_store::work::insert_goal(
                    tx,
                    &orch_store::work::NewGoal {
                        id: gid,
                        repo_id: "R1",
                        prompt,
                        state: "done",
                        milestone: Some("M1"),
                        allowed_effects: &[],
                        created_at: Some(NOW - 400.0),
                    },
                    NOW - 400.0,
                )?;
                orch_store::v4::set_goal_phase(tx, gid, "briefing", NOW - 100.0)?;
            }
            Ok(())
        })
        .unwrap();
    });

    let (src_repo, _can_repo, canonical_sha) = repo_holder.lock().unwrap().clone();
    let local_trunk_sha = run_git(&src_repo, &["rev-parse", "refs/heads/trunk"]);
    let mut screen = engine.connect();

    // 1. Even with a local commit on `trunk` and zero DB merge rows, `orch/G1` modal must report
    //    the exact 2 canonical commits ahead of the common ancestor (not 0).
    let g1_ver = screen
        .snapshot()
        .unwrap()
        .todo
        .fyi
        .iter()
        .find(|i| i.item_id == "landing_pending:G1")
        .unwrap()
        .version;
    let resp1 = screen
        .act(&ActionRequest {
            request_id: "land-div-g1".into(),
            action: orch_contract::ActionKind::LandingApply,
            item_id: Some("landing_pending:G1".into()),
            target: Some(TargetRef::new(Kind::Goal, "G1").unwrap()),
            params: ActionParams::LandingApply {
                goal_id: "G1".into(),
                target: LandingTarget::Branch,
                branch: None,
            },
            expect: Expect {
                snapshot_seq: Some(screen.snapshot().unwrap().seq),
                item_version: Some(g1_ver),
                blueprint: None,
                merge_id: None,
            },
        })
        .unwrap();
    assert_eq!(resp1.status, ActionStatus::NeedsConfirm);
    let ch1 = resp1.challenge.expect("expected branch challenge");
    assert_eq!(ch1.op_label.key, MessageKey::ConfirmLandingBranch);
    assert_eq!(
        ch1.op_label.args.get("ref"),
        Some(&orch_contract::Scalar::Str("orch/G1".into()))
    );
    assert_eq!(
        ch1.op_label.args.get("commits"),
        Some(&orch_contract::Scalar::Int(2))
    );
    assert_eq!(
        screen
            .confirm(&ch1.challenge_id, "land-div-g1-ok".into(), NOW + 5.0)
            .unwrap()
            .status,
        ActionStatus::Done
    );
    assert_eq!(
        run_git(&src_repo, &["rev-parse", "refs/heads/orch/G1"]),
        canonical_sha
    );
    assert_eq!(
        run_git(&src_repo, &["rev-parse", "refs/heads/trunk"]),
        local_trunk_sha
    );

    // 2. Main target on diverged `trunk` also shows exact 2 commits + `trunk` (Human), then
    //    safely falls back to `orch/G2` without touching local `trunk`.
    let g2_ver = screen
        .snapshot()
        .unwrap()
        .todo
        .fyi
        .iter()
        .find(|i| i.item_id == "landing_pending:G2")
        .unwrap()
        .version;
    let resp2 = screen
        .act(&ActionRequest {
            request_id: "land-div-g2".into(),
            action: orch_contract::ActionKind::LandingApply,
            item_id: Some("landing_pending:G2".into()),
            target: Some(TargetRef::new(Kind::Goal, "G2").unwrap()),
            params: ActionParams::LandingApply {
                goal_id: "G2".into(),
                target: LandingTarget::Main,
                branch: None,
            },
            expect: Expect {
                snapshot_seq: Some(screen.snapshot().unwrap().seq),
                item_version: Some(g2_ver),
                blueprint: None,
                merge_id: None,
            },
        })
        .unwrap();
    assert_eq!(resp2.status, ActionStatus::NeedsConfirm);
    let ch2 = resp2.challenge.expect("expected main challenge");
    assert_eq!(ch2.op_label.key, MessageKey::ConfirmLandingMain);
    assert_eq!(
        ch2.op_label.args.get("commits"),
        Some(&orch_contract::Scalar::Int(2))
    );
    assert_eq!(
        ch2.op_label.text_args.get("branch"),
        Some(&orch_contract::DisplayText::new("trunk", TextOrigin::Human))
    );
    assert_eq!(
        screen
            .confirm(&ch2.challenge_id, "land-div-g2-ok".into(), NOW + 10.0)
            .unwrap()
            .status,
        ActionStatus::Done
    );
    assert_eq!(
        run_git(&src_repo, &["rev-parse", "refs/heads/orch/G2"]),
        canonical_sha
    );
    assert_eq!(
        run_git(&src_repo, &["rev-parse", "refs/heads/trunk"]),
        local_trunk_sha
    );

    // 3. When source `trunk` has completely unrelated history (exact count cannot be computed),
    //    refuse before emitting a NeedsConfirm modal with a guessed count.
    run_git(&src_repo, &["checkout", "--orphan", "orphan-tmp"]);
    run_git(&src_repo, &["commit", "--allow-empty", "-m", "unrelated"]);
    run_git(&src_repo, &["branch", "-M", "trunk"]);
    let g3_ver = screen
        .snapshot()
        .unwrap()
        .todo
        .fyi
        .iter()
        .find(|i| i.item_id == "landing_pending:G3")
        .unwrap()
        .version;
    let resp3 = screen
        .act(&ActionRequest {
            request_id: "land-div-g3".into(),
            action: orch_contract::ActionKind::LandingApply,
            item_id: Some("landing_pending:G3".into()),
            target: Some(TargetRef::new(Kind::Goal, "G3").unwrap()),
            params: ActionParams::LandingApply {
                goal_id: "G3".into(),
                target: LandingTarget::Branch,
                branch: None,
            },
            expect: Expect {
                snapshot_seq: Some(screen.snapshot().unwrap().seq),
                item_version: Some(g3_ver),
                blueprint: None,
                merge_id: None,
            },
        })
        .unwrap();
    assert_eq!(resp3.status, ActionStatus::Rejected);
    assert!(resp3.challenge.is_none());
}

/// Append `n` empty commits to `branch` in `dir` only, as a `git pull` of upstream work that
/// the canonical repository (fetched from the source once, at registration) never sees.
fn add_source_only_commits(dir: &Path, branch: &str, n: usize) {
    use std::io::Write as _;
    let tip = run_git(dir, &["rev-parse", &format!("refs/heads/{branch}")]);
    let mut stream = String::new();
    for i in 1..=n {
        let msg = format!("upstream commit {i}\n");
        stream.push_str(&format!(
            "commit refs/heads/{branch}\ncommitter Upstream <up@example.com> {} +0000\ndata {}\n{msg}",
            1_700_000_000 + i,
            msg.len()
        ));
        if i == 1 {
            stream.push_str(&format!("from {tip}\n"));
        }
        stream.push('\n');
    }
    let mut cmd = Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.to_str().is_some_and(|s| s.starts_with("GIT_")) {
            cmd.env_remove(k);
        }
    }
    let mut child = cmd
        .current_dir(dir)
        .args(["fast-import", "--quiet"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stream.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

/// Source-only commits on the person's default branch since registration.
const UPSTREAM_COMMITS: usize = 600;

#[test]
fn landing_confirm_still_offers_a_landing_after_the_source_pulled_many_commits() {
    use orch_engine::manager::landing::{LandingOutcome, LandingRequest, land};
    use orch_engine::phase0::folder::FolderGuard;

    let repo_holder = Arc::new(Mutex::new((PathBuf::new(), PathBuf::new(), String::new())));
    let holder_setup = Arc::clone(&repo_holder);
    let engine = LiveEngine::start("land-many", RunMode::Unattended, move |conn, repos| {
        let (src, can, sha) = setup_source_and_canonical_repos_with_branch(repos, "trunk", 2);
        add_source_only_commits(&src, "trunk", UPSTREAM_COMMITS);
        *holder_setup.lock().unwrap() = (src.clone(), can.clone(), sha);
        orch_store::write(conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', ?1, ?2, 'trunk', ?3)",
                (src.to_str().unwrap(), can.to_str().unwrap(), NOW - 500.0),
            )?;
            for gid in ["G1", "G2"] {
                orch_store::work::insert_goal(
                    tx,
                    &orch_store::work::NewGoal {
                        id: gid,
                        repo_id: "R1",
                        prompt: "many upstream commits",
                        state: "done",
                        milestone: Some("M1"),
                        allowed_effects: &[],
                        created_at: Some(NOW - 400.0),
                    },
                    NOW - 400.0,
                )?;
                orch_store::v4::set_goal_phase(tx, gid, "briefing", NOW - 100.0)?;
            }
            Ok(())
        })
        .unwrap();
    });
    let (src_repo, can_repo, canonical_sha) = repo_holder.lock().unwrap().clone();
    let trunk_before = run_git(&src_repo, &["rev-parse", "refs/heads/trunk"]);

    // land() itself has no trouble: it builds a fresh `orch/G2` from canonical main.
    let guard = FolderGuard::default();
    let landed = land(&LandingRequest {
        goal_id: "G2",
        canonical_repo: &can_repo,
        source_repo: &src_repo,
        default_branch: "trunk",
        target: LandingTarget::Branch,
        branch: None,
        last_landed_branch_sha: None,
        guard: &guard,
    })
    .unwrap();
    assert!(
        matches!(landed, LandingOutcome::Landed { .. }),
        "{landed:?}"
    );
    assert_eq!(
        run_git(&src_repo, &["rev-parse", "refs/heads/orch/G2"]),
        canonical_sha
    );

    // The same branch landing chosen on the screen must reach its confirm modal.
    let mut screen = engine.connect();
    let g1_ver = screen
        .snapshot()
        .unwrap()
        .todo
        .fyi
        .iter()
        .find(|i| i.item_id == "landing_pending:G1")
        .unwrap()
        .version;
    let resp = screen
        .act(&ActionRequest {
            request_id: "land-many-g1".into(),
            action: orch_contract::ActionKind::LandingApply,
            item_id: Some("landing_pending:G1".into()),
            target: Some(TargetRef::new(Kind::Goal, "G1").unwrap()),
            params: ActionParams::LandingApply {
                goal_id: "G1".into(),
                target: LandingTarget::Branch,
                branch: None,
            },
            expect: Expect {
                snapshot_seq: Some(screen.snapshot().unwrap().seq),
                item_version: Some(g1_ver),
                blueprint: None,
                merge_id: None,
            },
        })
        .unwrap();
    assert_eq!(
        resp.status,
        ActionStatus::NeedsConfirm,
        "branch landing refused after {UPSTREAM_COMMITS} source-only commits: {resp:?}"
    );
    let ch = resp.challenge.expect("expected branch challenge");
    assert_eq!(ch.op_label.key, MessageKey::ConfirmLandingBranch);
    assert_eq!(
        screen
            .confirm(&ch.challenge_id, "land-many-g1-ok".into(), NOW + 5.0)
            .unwrap()
            .status,
        ActionStatus::Done
    );
    assert_eq!(
        run_git(&src_repo, &["rev-parse", "refs/heads/orch/G1"]),
        canonical_sha
    );
    assert_eq!(
        run_git(&src_repo, &["rev-parse", "refs/heads/trunk"]),
        trunk_before
    );
}
