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
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use orch_client::{EngineClient as _, SocketAccess, SocketClient};
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionResponse, ActionResult, ActionStatus, CardKind,
    CardSpecView, CardState, DisplayText, EstimateTier, EtaEstimate, Expect, GoalPhase,
    LandingTarget, LimitSafety, MessageKey, MessageRef, Milestone, PlanCard, PlanPreview,
    PlaybookKind, PremiseReport, Scalar, TargetRef, TextOrigin, TodoKind, ids::Kind,
};
use orch_engine::hold_actions::{hint_kv_key, workspace_kv_key};
use orch_engine::human::handler::{Board, Desk};
use orch_engine::human::server::{HumanServer, PeerContext, ServerOptions, Stopper};
use orch_engine::manager::undo::RevertCheckScope;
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
        Self::start_with_board(tag, seed, |board| board)
    }

    fn start_with_board(
        tag: &str,
        seed: impl FnOnce(&mut orch_store::Connection, &Path),
        configure: impl FnOnce(Board) -> Board,
    ) -> Self {
        let root = short_tmp(tag);
        let state_root = root.join("state");
        private_dir(&state_root);
        let db_path = state_root.join("orch.db");
        let sock = state_root.join("human.sock");
        let stop_file = state_root.join("stop-requested");

        let mut conn = orch_store::open(&db_path).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        seed(&mut conn, &root);

        let board = configure(Board::new().with_state_root(state_root.clone()));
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
                desk.board().settle_action(&mut conn, &facts, now);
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

    /// Why each accepted undo was not done after all, oldest first, as the event log has it.
    fn refusals(&self) -> Vec<String> {
        let ro = orch_store::open_read_only(&self.db_path).unwrap();
        let mut rows = ro
            .prepare(
                "SELECT json_extract(payload, '$.reason') AS reason FROM events \
                 WHERE kind = 'goal_state' AND reason LIKE 'undo %' ORDER BY rowid",
            )
            .unwrap();
        rows.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn reverts(&self) -> i64 {
        let ro = orch_store::open_read_only(&self.db_path).unwrap();
        ro.query_row(
            "SELECT COUNT(*) FROM merges WHERE revert_of IS NOT NULL AND status = 'merged'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// Say yes to the modal of an undo: it is accepted while its checks run.
    fn yes(&self, link: &mut Screen, challenge: &str, id: &str, now: f64) {
        let answer = link.confirm(challenge, id.into(), now).unwrap();
        assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");
        assert_eq!((answer.error, answer.result), (None, None));
    }

    /// Say yes to an undo that is done once its checks passed.
    fn undone(&self, link: &mut Screen, challenge: &str, id: &str, now: f64) {
        let before = self.reverts();
        self.yes(link, challenge, id, now);
        wait_until(|| self.reverts() > before);
    }

    /// Say yes to an undo whose checks do not let it through, and return why.
    fn refused(&self, link: &mut Screen, challenge: &str, id: &str, now: f64) -> String {
        let before = self.refusals().len();
        self.yes(link, challenge, id, now);
        wait_until(|| self.refusals().len() > before);
        self.refusals().pop().unwrap()
    }
}

fn wait_until(mut done: impl FnMut() -> bool) {
    let since = Instant::now();
    while !done() {
        assert!(since.elapsed() < Duration::from_secs(10), "it never came");
        thread::sleep(Duration::from_millis(5));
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

fn label(key: MessageKey, args: &[(&str, Scalar)]) -> MessageRef {
    MessageRef {
        key,
        args: args
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
        text_args: Default::default(),
    }
}

fn unhold(card_id: &str) -> MessageRef {
    label(
        MessageKey::ConfirmUnhold,
        &[("card_id", Scalar::Str(card_id.into()))],
    )
}

/// §7.1: an undo asked for before or after somebody changed the canonical repository is refused
/// until the person goes on with it as it is, and moves nothing.
fn refused_once_changed(link: &mut Screen, can: &Path, hook: &str, undo: &ActionRequest) {
    let main = run_git(can, &["rev-parse", "refs/heads/main"]);
    let ask = |n: i32, action, params| ActionRequest {
        request_id: format!("{hook}-{n}"),
        action,
        params,
        ..undo.clone()
    };
    let confirm = |link: &mut Screen, asked: ActionResponse, n| {
        let id = asked.challenge.expect("a challenge").challenge_id;
        link.confirm(&id, format!("{hook}-{n}"), NOW + 3.0).unwrap()
    };
    let asked = link.act(&ask(1, undo.action, undo.params.clone())).unwrap();
    fs::create_dir_all(can.join("hooks")).unwrap();
    fs::write(can.join("hooks").join(hook), "#!/bin/sh\n").unwrap();
    let confirmed = confirm(link, asked, 2);
    let again = link.act(&ask(3, undo.action, undo.params.clone())).unwrap();
    for refused in [confirmed, again] {
        assert_eq!(refused.error.expect("refused").code, "conflict");
    }
    assert_eq!(run_git(can, &["rev-parse", "refs/heads/main"]), main);

    let row = "resume_scope:R1";
    let shown = |s: &orch_contract::Snapshot| {
        let mut rows = s.todo.decide_now.iter();
        rows.find(|i| i.item_id == row).map(|i| i.version)
    };
    poll_until(link, |s| shown(s).is_some());
    let params = ActionParams::Resume {
        scope: "repo".to_owned(),
        target: Some("R1".to_owned()),
    };
    let resume = ActionRequest {
        item_id: Some(row.to_owned()),
        target: TargetRef::new(Kind::Repo, "R1").ok(),
        expect: Expect {
            item_version: link.snapshot().and_then(shown),
            merge_id: None,
            ..undo.expect.clone()
        },
        ..ask(4, ActionKind::Resume, params)
    };
    let asked = link.act(&resume).unwrap();
    assert_eq!(confirm(link, asked, 5).status, ActionStatus::Done);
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
    let allow_check = Arc::new(AtomicBool::new(false));
    let seen_scopes: Arc<Mutex<Vec<RevertCheckScope>>> = Arc::new(Mutex::new(Vec::new()));
    let allow_hook = Arc::clone(&allow_check);
    let scopes_hook = Arc::clone(&seen_scopes);

    let (tx_paths, rx_paths) = mpsc::channel();
    let eng = LiveEngine::start_with_board(
        "undo",
        |conn, root| {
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
                let spec1 =
                    json!({"slug":"card-a","kind":"build","title":"Card A","instructions":"A"});
                let spec2 =
                    json!({"slug":"card-b","kind":"build","title":"Card B","instructions":"B"});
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
            tx_paths
                .send((root.to_path_buf(), src, can, c2_sha))
                .unwrap();
        },
        move |board| {
            board.with_undo_check(move |_wt, scope| {
                scopes_hook.lock().unwrap().push(scope);
                Ok(allow_hook.load(Ordering::Relaxed))
            })
        },
    );
    let (root, src, can, initial_head) = rx_paths.recv().unwrap();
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

    // 2a. Failing deterministic check (false) rejects UndoLastMerge and preserves canonical ref & DB.
    let undo_last_fail_req = ActionRequest {
        request_id: "undo-m2-fail".to_owned(),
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
    let fail_modal = link.act(&undo_last_fail_req).unwrap();
    assert_eq!(fail_modal.status, ActionStatus::NeedsConfirm);
    let fail_ch = fail_modal.challenge.expect("undo_last_merge challenge");
    let why = eng.refused(
        &mut link,
        &fail_ch.challenge_id,
        "undo-m2-fail-confirm",
        NOW + 3.0,
    );
    assert_eq!(why, "undo refused: check full_test failed");
    assert_eq!(
        run_git(&can, &["rev-parse", "refs/heads/main"]),
        initial_head
    );
    let ro = orch_store::open_read_only(&eng.db_path).unwrap();
    assert_eq!(
        orch_store::read::get_card(&ro, "C00002")
            .unwrap()
            .unwrap()
            .state,
        "merged"
    );
    assert_eq!(
        *seen_scopes.lock().unwrap(),
        vec![RevertCheckScope::TreeUnchanged]
    );

    // 2b. Nor does it run on a canonical repository that somebody changed.
    allow_check.store(true, Ordering::Relaxed);
    refused_once_changed(&mut link, &can, "post-checkout", &undo_last_fail_req);

    // 2c. Passing deterministic check succeeds on UndoLastMerge (M2) and holds C00002.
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
    assert_eq!(
        ch.op_label,
        label(
            MessageKey::ConfirmUndoLastMerge,
            &[
                ("card_id", Scalar::Str("C00002".into())),
                ("merge_id", Scalar::Str("M2".into())),
            ],
        )
    );

    eng.undone(&mut link, &ch.challenge_id, "undo-m2-confirm", NOW + 5.0);
    assert_eq!(
        *seen_scopes.lock().unwrap(),
        vec![
            RevertCheckScope::TreeUnchanged,
            RevertCheckScope::TreeUnchanged
        ]
    );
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

    // 3. Advance canonical main with an unrelated commit (`other.txt`) so UndoGoal reverts M1
    //    into a changed tree (`RevertCheckScope::TreeChanged`), move G1 to Briefing, land to
    //    orch/G1 via LandingApply, then verify UndoGoal fails closed when check returns false
    //    and succeeds once check returns true.
    {
        let work_extra = root.join("work_extra");
        run_git(
            &root,
            &["clone", can.to_str().unwrap(), work_extra.to_str().unwrap()],
        );
        run_git(&work_extra, &["config", "user.name", "Worker"]);
        run_git(&work_extra, &["config", "user.email", "worker@example.com"]);
        fs::write(work_extra.join("other.txt"), "unrelated change\n").unwrap();
        run_git(&work_extra, &["add", "other.txt"]);
        run_git(&work_extra, &["commit", "-m", "unrelated commit"]);
        run_git(&work_extra, &["push", "origin", "main"]);
        let _ = fs::remove_dir_all(&work_extra);
    }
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
                branch: None,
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
    let head_before_undo_goal = run_git(&can, &["rev-parse", "refs/heads/main"]);
    let branch_before_undo_goal = run_git(&src, &["rev-parse", "refs/heads/orch/G1"]);

    // 3a. Failing check blocks UndoGoal without mutating canonical main, orch/G1, or DB.
    allow_check.store(false, Ordering::Relaxed);
    let ug_fail_modal = link
        .act(&ActionRequest {
            request_id: "undo-g1-fail".to_owned(),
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
        })
        .unwrap();
    assert_eq!(ug_fail_modal.status, ActionStatus::NeedsConfirm);
    let ug_fail_ch = ug_fail_modal.challenge.unwrap();
    let why = eng.refused(
        &mut link,
        &ug_fail_ch.challenge_id,
        "undo-g1-fail-confirm",
        NOW + 13.0,
    );
    assert_eq!(why, "undo refused: check full_test failed");
    assert_eq!(
        run_git(&can, &["rev-parse", "refs/heads/main"]),
        head_before_undo_goal
    );
    assert_eq!(
        run_git(&src, &["rev-parse", "refs/heads/orch/G1"]),
        branch_before_undo_goal
    );
    assert_eq!(
        orch_store::v4::get_goal_v4_meta(&ro, "G1")
            .unwrap()
            .unwrap()
            .phase,
        "landed"
    );

    // 3b. Passing check succeeds on UndoGoal, reverting M1 + syncing orch/G1 + restoring G1.
    allow_check.store(true, Ordering::Relaxed);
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
    refused_once_changed(&mut link, &can, "pre-commit", &undo_goal_req);
    let ug_modal = link.act(&undo_goal_req).unwrap();
    assert_eq!(ug_modal.status, ActionStatus::NeedsConfirm);
    let ug_ch = ug_modal.challenge.expect("undo_goal challenge");
    assert!(!ug_ch.human_only);
    assert_eq!(ug_ch.op, ActionKind::UndoGoal);
    // M2 is undone already, so only M1 is left to revert.
    assert_eq!(
        ug_ch.op_label,
        label(
            MessageKey::ConfirmUndoGoal,
            &[
                ("goal_id", Scalar::Str("G1".into())),
                ("merges", Scalar::Int(1)),
            ],
        )
    );

    eng.undone(
        &mut link,
        &ug_ch.challenge_id,
        "undo-g1-confirm",
        NOW + 15.0,
    );
    // M2's revert commit sits on top of M1, so UndoGoal reverts M1 from a changed tree.
    assert_eq!(
        *seen_scopes.lock().unwrap(),
        vec![
            RevertCheckScope::TreeUnchanged,
            RevertCheckScope::TreeUnchanged,
            RevertCheckScope::TreeChanged,
            RevertCheckScope::TreeChanged,
        ]
    );

    poll_until(&mut link, |s| {
        s.goals
            .iter()
            .any(|g| g.goal_id == "G1" && g.phase == GoalPhase::Running)
            && s.cards
                .iter()
                .any(|c| c.card_id == "C00001" && c.state == CardState::Held)
            && s.banners.iter().any(|b| {
                b.banner_id == "landing:G1"
                    && b.message.key == MessageKey::BriefLandingRevertedBranch
                    && b.message.args.get("ref")
                        == Some(&orch_contract::Scalar::Str("orch/G1".into()))
            })
    });
    // Canonical main AND source orch/G1 branch now both match the reverted tree (no a.txt).
    let can_head = run_git(&can, &["rev-parse", "refs/heads/main"]);
    let src_branch = run_git(&src, &["rev-parse", "refs/heads/orch/G1"]);
    assert_eq!(src_branch, can_head);
    let files_after_goal = run_git(&can, &["ls-tree", "--name-only", "refs/heads/main"]);
    assert!(!files_after_goal.lines().any(|l| l == "a.txt"));
}

/// A goal of two merged cards that landed on `orch/G1` of the person's repository, which is
/// returned.
fn landed_on_a_branch(conn: &mut orch_store::Connection, root: &Path) -> PathBuf {
    let (src, can, base_sha, c1_sha, c2_sha) = setup_undo_repos(root);
    run_git(
        &src,
        &[
            "fetch",
            can.to_str().unwrap(),
            "refs/heads/main:refs/heads/orch/G1",
        ],
    );
    orch_store::write(conn, |tx| {
        tx.execute(
            "INSERT INTO repos (id, source_path, canonical_path, default_branch, \
                     created_at) VALUES ('R1', ?1, ?2, 'main', ?3)",
            (src.to_str().unwrap(), can.to_str().unwrap(), NOW - 100.0),
        )?;
        orch_store::work::insert_goal(
            tx,
            &orch_store::work::NewGoal {
                id: "G1",
                repo_id: "R1",
                prompt: "undo while the branch is taken",
                state: "done",
                milestone: Some("M1"),
                allowed_effects: &[],
                created_at: Some(NOW - 90.0),
            },
            NOW - 90.0,
        )?;
        orch_store::v4::set_goal_phase(tx, "G1", "landed", NOW - 40.0)?;
        orch_store::work::insert_lineage(tx, "L1", "R1", &[], &[], NOW - 90.0)?;
        for (card, merge, new, old, at) in [
            ("C00001", "M1", &c1_sha, &base_sha, NOW - 60.0),
            ("C00002", "M2", &c2_sha, &c1_sha, NOW - 50.0),
        ] {
            let spec = json!({"slug":card,"kind":"build","title":card,"instructions":"A"});
            orch_store::work::insert_cards(
                tx,
                &[orch_store::work::NewCard {
                    id: card,
                    goal_id: "G1",
                    repo_id: "R1",
                    lineage_id: "L1",
                    slug: card,
                    kind: "build",
                    spec: &spec,
                    depends_on: &[],
                    state: "merged",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: None,
                    hold_kind: None,
                    created_at: Some(NOW - 80.0),
                }],
                NOW - 80.0,
            )?;
            tx.execute(
                "INSERT INTO merges (id, card_id, repo_id, candidate_sha, \
                         expected_old_sha, status, enqueued_at, updated_at, merged_at) \
                         VALUES (?1, ?2, 'R1', ?3, ?4, 'merged', ?5, ?5, ?5)",
                (merge, card, new, old, at),
            )?;
        }
        orch_store::v4::insert_landing(
            tx,
            &orch_store::v4::NewLanding {
                goal_id: "G1",
                repo_id: "R1",
                target: "branch",
                branch: "orch/G1",
                remote: None,
                sha: Some(&c2_sha),
                state: "landed",
                undo_of_merge_id: None,
                now: NOW - 40.0,
            },
        )?;
        Ok(())
    })
    .unwrap();
    src
}

/// What a screen sends to undo M2 of G1.
fn undo_last_request() -> ActionRequest {
    ActionRequest {
        request_id: "undo-wait".to_owned(),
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
    }
}

/// Ask to undo M2 of G1; the answer is the modal, whose id is returned.
fn ask_undo_last(link: &mut Screen) -> String {
    let asked = link.act(&undo_last_request()).unwrap();
    assert_eq!(asked.status, ActionStatus::NeedsConfirm);
    asked.challenge.unwrap().challenge_id
}

/// Another git command holds the landed branch when an undo is applied: the merge is undone all
/// the same, the event log says what is missing, and the branch follows later.
#[test]
fn an_undo_whose_landed_branch_must_wait_is_done() {
    let source: Arc<Mutex<Option<PathBuf>>> = Arc::default();
    let seen = Arc::clone(&source);
    let eng = LiveEngine::start_with_board(
        "undo-wait",
        move |conn, root| {
            *source.lock().unwrap() = Some(landed_on_a_branch(conn, root));
        },
        move |board| {
            board.with_undo_check(move |_wt, _scope| {
                let src = seen.lock().unwrap().clone().unwrap();
                fs::write(src.join(".git/refs/heads/orch/G1.lock"), "").unwrap();
                Ok(true)
            })
        },
    );
    let mut link = eng.connect();
    let challenge = ask_undo_last(&mut link);
    eng.undone(&mut link, &challenge, "undo-wait-confirm", NOW + 3.0);
    wait_until(|| !eng.refusals().is_empty());
    let why = eng.refusals().pop().unwrap();
    assert!(
        why.starts_with("undo done, its landed branch not yet: "),
        "{why}"
    );
    let ro = orch_store::open_read_only(&eng.db_path).unwrap();
    let card = orch_store::read::get_card(&ro, "C00002").unwrap().unwrap();
    assert_eq!(card.state, "held");
}

/// The person looks at the landed branch while the checks of an undo run. Nothing changes, and
/// the event log says which branch is in the way and how.
#[test]
fn an_undo_refused_for_its_landed_branch_logs_why() {
    let source: Arc<Mutex<Option<PathBuf>>> = Arc::default();
    let seen = Arc::clone(&source);
    let eng = LiveEngine::start_with_board(
        "undo-blocked",
        move |conn, root| {
            *source.lock().unwrap() = Some(landed_on_a_branch(conn, root));
        },
        move |board| {
            board.with_undo_check(move |_wt, _scope| {
                let src = seen.lock().unwrap().clone().unwrap();
                run_git(&src, &["checkout", "-q", "orch/G1"]);
                Ok(true)
            })
        },
    );
    let mut link = eng.connect();
    let challenge = ask_undo_last(&mut link);
    let why = eng.refused(&mut link, &challenge, "undo-blocked-confirm", NOW + 3.0);
    assert_eq!(why, "undo refused: landed on orch/G1: BranchCheckedOut");
    assert_eq!(eng.reverts(), 0);
}

/// Ask to undo M2, and then the whole goal, where `obstacle` stands in the way from the start:
/// no check runs, and the event log says `why` as for an undo refused after its checks.
fn refused_at_once(
    tag: &str,
    obstacle: impl FnOnce(&mut orch_store::Connection, &Path),
    why: &str,
) {
    let eng = LiveEngine::start_with_board(
        tag,
        |conn, root| {
            landed_on_a_branch(conn, root);
            obstacle(conn, root);
        },
        |board| board.with_undo_check(|_wt, _scope| panic!("a check ran")),
    );
    let mut link = eng.connect();
    let confirm = |link: &mut Screen, challenge: &str, id: &str| {
        let answer = link.confirm(challenge, id.into(), NOW + 3.0).unwrap();
        assert_eq!(answer.status, ActionStatus::Rejected);
        assert_eq!(answer.error.unwrap().code, "conflict");
        eng.refusals()
    };
    let last = ask_undo_last(&mut link);
    assert_eq!(confirm(&mut link, &last, "undo-last-confirm"), [why]);

    let whole = link
        .act(&ActionRequest {
            request_id: "undo-goal-at-once".to_owned(),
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
        })
        .unwrap();
    let whole = whole.challenge.unwrap().challenge_id;
    assert_eq!(confirm(&mut link, &whole, "undo-goal-confirm"), [why, why]);
    assert_eq!(eng.reverts(), 0);
}

#[test]
fn an_undo_refused_at_once_for_its_landed_branch_logs_why() {
    refused_at_once(
        "undo-at-once",
        |_, root| {
            run_git(&root.join("src"), &["checkout", "-q", "orch/G1"]);
        },
        "undo refused: landed on orch/G1: BranchCheckedOut",
    );
}

/// A canonical main that somebody else moved is no longer the repository a person accepted: an
/// undo is refused when it is asked for, before its question and its checks.
#[test]
fn an_undo_on_a_main_that_somebody_else_moved_is_refused_when_asked_for() {
    let eng = LiveEngine::start_with_board(
        "undo-moved",
        |conn, root| {
            landed_on_a_branch(conn, root);
            let src = root.join("src");
            run_git(&src, &["checkout", "-q", "--detach", "orch/G1"]);
            run_git(&src, &["commit", "-q", "--allow-empty", "-m", "theirs"]);
            run_git(&src, &["push", "-q", "../can.git", "HEAD:refs/heads/main"]);
            run_git(&src, &["checkout", "-q", "main"]);
            orch_store::write(conn, |tx| {
                let none = json!({"commits": [], "at": NOW});
                orch_store::write::kv_set(tx, "repo:R1:known_main", &none, NOW)
            })
            .unwrap();
        },
        |board| board.with_undo_check(|_wt, _scope| panic!("a check ran")),
    );
    let refused = eng.connect().act(&undo_last_request()).unwrap();
    assert_eq!(refused.status, ActionStatus::Rejected);
    assert_eq!(refused.error.unwrap().code, "conflict");
    assert!(refused.challenge.is_none());
    assert_eq!(eng.reverts(), 0);
}

#[test]
fn undo_without_check_hook_refuses_both_actions_and_preserves_refs_and_db() {
    let (tx_paths, rx_paths) = mpsc::channel();
    let eng = LiveEngine::start("undo-nohook", |conn, root| {
        let (src, can, base_sha, c1_sha, _c2_sha) = setup_undo_repos(root);
        // Reset canonical main to c1_sha so M1 is the single latest merge.
        run_git(&can, &["update-ref", "refs/heads/main", &c1_sha]);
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
                    prompt: "no-hook undo test",
                    state: "done",
                    milestone: Some("M1"),
                    allowed_effects: &[],
                    created_at: Some(NOW - 90.0),
                },
                NOW - 90.0,
            )?;
            orch_store::v4::set_goal_phase(tx, "G1", "briefing", NOW - 90.0)?;
            orch_store::work::insert_lineage(tx, "L1", "R1", &[], &[], NOW - 90.0)?;
            let spec1 = json!({"slug":"card-a","kind":"build","title":"Card A","instructions":"A"});
            orch_store::work::insert_cards(
                tx,
                &[orch_store::work::NewCard {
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
                }],
                NOW - 80.0,
            )?;
            tx.execute(
                "INSERT INTO merges \
                 (id, card_id, repo_id, candidate_sha, expected_old_sha, status, \
                  enqueued_at, updated_at, merged_at) \
                 VALUES ('M1', 'C00001', 'R1', ?1, ?2, 'merged', ?3, ?3, ?3)",
                (&c1_sha, &base_sha, NOW - 60.0),
            )?;
            Ok(())
        })
        .unwrap();
        tx_paths.send((can, c1_sha)).unwrap();
    });
    let (can, head_sha) = rx_paths.recv().unwrap();
    let mut link = eng.connect();

    let ulm_resp = link
        .act(&ActionRequest {
            request_id: "nohook-ulm".to_owned(),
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
        })
        .unwrap();
    assert_eq!(ulm_resp.status, ActionStatus::Rejected);
    let why = ulm_resp.error.expect("a reason");
    assert_eq!(why.code, "refused");
    assert_eq!(why.message.key, MessageKey::UndoRefusedNoChecks);

    let ug_resp = link
        .act(&ActionRequest {
            request_id: "nohook-ug".to_owned(),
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
        })
        .unwrap();
    assert_eq!(ug_resp.status, ActionStatus::Rejected);
    let why = ug_resp.error.expect("a reason");
    assert_eq!(why.code, "refused");
    assert_eq!(why.message.key, MessageKey::UndoRefusedNoChecks);

    assert_eq!(run_git(&can, &["rev-parse", "refs/heads/main"]), head_sha);
    let ro = orch_store::open_read_only(&eng.db_path).unwrap();
    assert_eq!(
        orch_store::read::get_card(&ro, "C00001")
            .unwrap()
            .unwrap()
            .state,
        "merged"
    );
    assert_eq!(
        orch_store::v4::get_goal_v4_meta(&ro, "G1")
            .unwrap()
            .unwrap()
            .phase,
        "briefing"
    );
}

#[test]
fn repo_scoped_undo_last_merge_blocks_fallthrough_across_goals_until_new_merge() {
    let (tx_paths, rx_paths) = mpsc::channel();
    let eng = LiveEngine::start_with_board(
        "undo-repo",
        |conn, root| {
            let (src, can, base_sha, c1_sha, c2_sha) = setup_undo_repos(root);
            orch_store::write(conn, |tx| {
                tx.execute(
                    "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                     VALUES ('R1', ?1, ?2, 'main', ?3)",
                    (src.to_str().unwrap(), can.to_str().unwrap(), NOW - 100.0),
                )?;
                for (gid, ts) in [("G1", NOW - 95.0), ("G2", NOW - 90.0)] {
                    orch_store::work::insert_goal(
                        tx,
                        &orch_store::work::NewGoal {
                            id: gid,
                            repo_id: "R1",
                            prompt: "repo undo goal",
                            state: "active",
                            milestone: Some("M1"),
                            allowed_effects: &[],
                            created_at: Some(ts),
                        },
                        ts,
                    )?;
                    orch_store::v4::set_goal_phase(tx, gid, "running", ts)?;
                }
                orch_store::work::insert_lineage(tx, "L1", "R1", &[], &[], NOW - 90.0)?;
                orch_store::work::insert_lineage(tx, "L2", "R1", &[], &[], NOW - 85.0)?;
                let spec1 =
                    json!({"slug":"g1-card","kind":"build","title":"G1 Card","instructions":"A"});
                let spec2 =
                    json!({"slug":"g2-card","kind":"build","title":"G2 Card","instructions":"B"});
                orch_store::work::insert_cards(
                    tx,
                    &[
                        orch_store::work::NewCard {
                            id: "C00001",
                            goal_id: "G1",
                            repo_id: "R1",
                            lineage_id: "L1",
                            slug: "g1-card",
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
                            goal_id: "G2",
                            repo_id: "R1",
                            lineage_id: "L2",
                            slug: "g2-card",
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
            tx_paths.send((root.to_path_buf(), can)).unwrap();
        },
        |board| board.with_undo_check(|_wt, _scope| Ok(true)),
    );
    let (root, can) = rx_paths.recv().unwrap();
    let mut link = eng.connect();

    // 1. Repo-scoped undo of latest merge M2 (on G2) succeeds.
    let m2_modal = link
        .act(&ActionRequest {
            request_id: "repo-undo-m2".to_owned(),
            action: ActionKind::UndoLastMerge,
            item_id: None,
            target: Some(TargetRef {
                kind: Kind::Repo,
                id: "R1".to_owned(),
            }),
            params: ActionParams::UndoLastMerge {
                goal_id: None,
                repo_id: Some("R1".to_owned()),
            },
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: Some("M2".to_owned()),
            },
        })
        .unwrap();
    assert_eq!(m2_modal.status, ActionStatus::NeedsConfirm);
    let ch = m2_modal.challenge.unwrap();
    eng.undone(&mut link, &ch.challenge_id, "repo-undo-m2-ok", NOW + 2.0);
    poll_until(&mut link, |s| {
        s.cards
            .iter()
            .any(|c| c.card_id == "C00002" && c.state == CardState::Held)
    });

    // 2. Calling repo-scoped undo again with G1's older M1 (or already-reverted M2) MUST be STALE
    //    until a newer merge lands on R1.
    for (req_id, mid) in [("repo-undo-m1-blocked", "M1"), ("repo-undo-m2-again", "M2")] {
        let resp = link
            .act(&ActionRequest {
                request_id: req_id.to_owned(),
                action: ActionKind::UndoLastMerge,
                item_id: None,
                target: Some(TargetRef {
                    kind: Kind::Repo,
                    id: "R1".to_owned(),
                }),
                params: ActionParams::UndoLastMerge {
                    goal_id: None,
                    repo_id: Some("R1".to_owned()),
                },
                expect: Expect {
                    snapshot_seq: None,
                    item_version: None,
                    blueprint: None,
                    merge_id: Some(mid.to_owned()),
                },
            })
            .unwrap();
        assert_eq!(resp.status, ActionStatus::Stale, "expected Stale for {mid}");
    }
    let ro = orch_store::open_read_only(&eng.db_path).unwrap();
    assert_eq!(
        orch_store::read::get_card(&ro, "C00001")
            .unwrap()
            .unwrap()
            .state,
        "merged"
    );

    // 3. Land a brand-new merge M4 (C00003 on G2) on canonical main; repo-scoped undo is now
    //    unlocked for M4.
    let work2 = root.join("work2");
    let before_m4 = run_git(&can, &["rev-parse", "refs/heads/main"]);
    run_git(
        &root,
        &["clone", can.to_str().unwrap(), work2.to_str().unwrap()],
    );
    run_git(&work2, &["config", "user.name", "Worker"]);
    run_git(&work2, &["config", "user.email", "worker@example.com"]);
    fs::write(work2.join("c.txt"), "feature c\n").unwrap();
    run_git(&work2, &["add", "c.txt"]);
    run_git(&work2, &["commit", "-m", "card 3"]);
    let c3_sha = run_git(&work2, &["rev-parse", "HEAD"]);
    run_git(&work2, &["push", "origin", "main"]);
    let _ = fs::remove_dir_all(&work2);
    {
        let mut conn = orch_store::open(&eng.db_path).unwrap();
        orch_store::write(&mut conn, |tx| {
            let spec3 =
                json!({"slug":"g2-card-2","kind":"build","title":"G2 Card 2","instructions":"C"});
            orch_store::work::insert_cards(
                tx,
                &[orch_store::work::NewCard {
                    id: "C00003",
                    goal_id: "G2",
                    repo_id: "R1",
                    lineage_id: "L2",
                    slug: "g2-card-2",
                    kind: "build",
                    spec: &spec3,
                    depends_on: &[],
                    state: "merged",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: None,
                    hold_kind: None,
                    created_at: Some(NOW + 20.0),
                }],
                NOW + 20.0,
            )?;
            tx.execute(
                "INSERT INTO merges \
                 (id, card_id, repo_id, candidate_sha, expected_old_sha, status, \
                  enqueued_at, updated_at, merged_at) \
                 VALUES ('M4', 'C00003', 'R1', ?1, ?2, 'merged', ?3, ?3, ?3)",
                (&c3_sha, &before_m4, NOW + 25.0),
            )?;
            Ok(())
        })
        .unwrap();
    }

    let m4_modal = link
        .act(&ActionRequest {
            request_id: "repo-undo-m4".to_owned(),
            action: ActionKind::UndoLastMerge,
            item_id: None,
            target: Some(TargetRef {
                kind: Kind::Repo,
                id: "R1".to_owned(),
            }),
            params: ActionParams::UndoLastMerge {
                goal_id: None,
                repo_id: Some("R1".to_owned()),
            },
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: Some("M4".to_owned()),
            },
        })
        .unwrap();
    assert_eq!(m4_modal.status, ActionStatus::NeedsConfirm);
    let ch4 = m4_modal.challenge.unwrap();
    eng.undone(&mut link, &ch4.challenge_id, "repo-undo-m4-ok", NOW + 30.0);
    let files_after_m4 = run_git(&can, &["ls-tree", "--name-only", "refs/heads/main"]);
    assert!(!files_after_m4.lines().any(|l| l == "c.txt"));
    assert!(files_after_m4.lines().any(|l| l == "a.txt"));
}

#[test]
fn hold_diagnosis_and_all_seven_recovery_actions_over_real_unix_socket() {
    let eng = LiveEngine::start("holds", |conn, root| {
        let (src, can, base_sha, c1_sha, _) = setup_undo_repos(root);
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
                        requirement_ids: None,
                        difficulty: None,
                        route: None,
                        model: None,
                        skills: None,
                        notes: None,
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
                        requirement_ids: None,
                        difficulty: None,
                        route: None,
                        model: None,
                        skills: None,
                        notes: None,
                    },
                ],
                review_rounds: 1,
                violations: Vec::new(),
                m1_eta: sample_eta.clone(),
                total_eta: sample_eta,
                limit_safety: LimitSafety::Ok,
                one_way: None,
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
            let work_plan = orch_contract::WorkPlan {
                zones: vec![orch_contract::WorkZone {
                    zone_id: "z1".to_owned(),
                    name: DisplayText::new("Core", TextOrigin::Model),
                    owns_paths: vec!["src/**".to_owned()],
                }],
                milestones: Vec::new(),
                landing: orch_contract::LandingPlan {
                    target: orch_contract::LandingTarget::Branch,
                    branch: "orch/G1".to_owned(),
                    remote: None,
                    auto_apply: false,
                    available: vec![orch_contract::LandingTarget::Branch], remote_public: None },
                limits: orch_contract::LimitPlan {
                    preset: orch_contract::LimitPreset::Reserve20,
                    human_reserve_pct: 20,
                    allow_api_fallback: false,
                    time_box_min: None,
                },
            };
            orch_store::v4::insert_blueprint(
                tx,
                &orch_store::v4::BlueprintRow {
                    goal_id: "G1".to_owned(),
                    version: 1,
                    hash: "sha256:bp-holds-v1".to_owned(),
                    form: "cli".to_owned(),
                    form_label: None,
                    approval_mode: "review_important".to_owned(),
                    summary: json!({}),
                    contracts: json!({ "work": serde_json::to_value(&work_plan).unwrap() }),
                    skeleton: Vec::new(),
                    field_origins: std::collections::BTreeMap::new(),
                    quality: json!({}),
                    violations: Vec::new(),
                    applied_skills: Vec::new(),
                    origin: "ai".to_owned(),
                    made_by: None,
                    confirmed_at: Some(NOW - 85.0),
                    confirmed_by: Some("human".to_owned()),
                    created_at: NOW - 85.0,
                },
            )?;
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
                    "owns_paths": [format!("src/c{i}.rs"), "a.txt"],
                    "context_files": ["README.md"]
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
            let base_tree = run_git(&can, &["rev-parse", &format!("{base_sha}^{{tree}}")]);
            let c1_tree = run_git(&can, &["rev-parse", &format!("{c1_sha}^{{tree}}")]);
            tx.execute(
                "INSERT INTO attempts \
                 (id, card_id, lineage_id, role, offering_id, host_id, base_sha, start_tree, \
                  started_at, ended_at, outcome, result_tree) \
                 VALUES ('A00004', 'C00004', 'L4', 'worker', 'offering-b', 'local', ?1, ?2, \
                         ?3, ?4, 'failed', ?5)",
                (&base_sha, &base_tree, NOW - 60.0, NOW - 55.0, &c1_tree),
            )?;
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
    assert_eq!(ch1.op_label, unhold("C00001"));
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
    assert_eq!(ch2.op_label, unhold("C00002"));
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

    // 3. HoldEditCard via Diagnosis (human_only modal), with the text the card_spec query gives.
    let item3 = find_unhold(link.snapshot().unwrap(), "C00003");
    let diag3 = link.diagnosis(&item3).unwrap();
    let mut direct = SocketClient::foreground(eng.sock.clone());
    direct.hello().unwrap();
    let mut card_spec = |args| direct.query("card_spec", &args);
    let spec = card_spec(json!({"card_id": "C00003"})).unwrap();
    let spec: CardSpecView = serde_json::from_value(spec).unwrap();
    assert_eq!(
        (spec.goal_id.as_str(), spec.card_id.as_deref()),
        ("G1", Some("C00003"))
    );
    for args in [
        json!({}),
        json!({"card_id": "G1"}),
        json!({"goal_id": "G1", "card_id": "C00003"}),
    ] {
        assert!(card_spec(args.clone()).is_err(), "{args}");
    }
    let mut edited: serde_json::Value = serde_json::from_str(&spec.cards_json).unwrap();
    edited["instructions"] = json!("Updated instructions");
    // What the person takes out of the text is out of the card.
    assert!(
        edited
            .as_object_mut()
            .unwrap()
            .remove("context_files")
            .is_some()
    );
    let edit = |base: &str| ActionParams::HoldEditCard {
        card_id: "C00003".into(),
        card_json: edited.to_string(),
        base_hash: Some(base.into()),
    };
    // The card is not the one that was edited.
    let other = edit(&"0".repeat(64));
    let other = link.act_on_diagnosis("h-edit-old".into(), &diag3, other);
    assert_eq!(other.unwrap().status, ActionStatus::Stale);
    let item3 = find_unhold(link.snapshot().unwrap(), "C00003");
    let diag3 = link.diagnosis(&item3).unwrap();
    let m3 = link
        .act_on_diagnosis("h-edit".into(), &diag3, edit(&spec.hash))
        .unwrap();
    assert_eq!(m3.status, ActionStatus::NeedsConfirm);
    let ch3 = m3.challenge.unwrap();
    assert!(ch3.human_only);
    assert_eq!(ch3.op_label, unhold("C00003"));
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
    let stored = orch_store::read::get_card(&ro, "C00003")
        .unwrap()
        .unwrap()
        .spec;
    assert_eq!(stored["instructions"], "Updated instructions");
    assert!(stored.get("context_files").is_none(), "{stored}");

    // 4. HoldOpenWorkspace (materializes last attempt tree into <state_root>/human/<card_id>, 0700)
    //    + HoldWorkspaceDone (records offering="human" attempt + runs deterministic checks).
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
    let Some(ActionResult::WorkspacePath { path: ws_path, .. }) = ws_resp.result else {
        panic!("expected WorkspacePath, got {:?}", ws_resp.result);
    };
    assert_eq!(Path::new(&ws_path), eng.state_root.join("human/C00004"));
    assert_eq!(
        fs::metadata(&ws_path).unwrap().permissions().mode() & 0o777,
        0o700
    );
    // Last attempt's `result_tree` (`c1_tree`) must be materialized on disk.
    assert_eq!(
        fs::read_to_string(Path::new(&ws_path).join("a.txt")).unwrap(),
        "feature a\n"
    );
    // Handed back as it was filled, it is refused, and both the answer and the hold's row say
    // that nothing was changed.
    let unchanged = link
        .act_on_diagnosis(
            "h-ws-done-unchanged".into(),
            &diag4,
            ActionParams::HoldWorkspaceDone {
                card_id: "C00004".into(),
                note: None,
            },
        )
        .unwrap();
    let challenge = unchanged.challenge.unwrap().challenge_id;
    let unchanged = link
        .confirm(&challenge, "h-ws-done-unchanged-ok".into(), NOW + 4.2)
        .unwrap();
    assert_eq!(unchanged.status, ActionStatus::Rejected);
    let error = unchanged.error.unwrap();
    assert_eq!(error.code, "conflict");
    assert_eq!(error.message.key, MessageKey::HoldWorkspaceNoChanges);
    let refused = |s: &orch_contract::Snapshot| find_unhold(s, "C00004").detail.map(|d| d.text);
    poll_until(&mut link, |s| {
        refused(s).as_deref() == Some("manual_fix#1:no_changes")
    });
    let diag4 = link
        .diagnosis(&find_unhold(link.snapshot().unwrap(), "C00004"))
        .unwrap();
    // Re-opening an already-open workspace must preserve unsaved human edits (no confirmation modal).
    fs::write(Path::new(&ws_path).join("a.txt"), "unsaved human draft\n").unwrap();
    let ws_resp_again = link
        .act_on_diagnosis(
            "h-open-ws-again".into(),
            &diag4,
            ActionParams::HoldOpenWorkspace {
                card_id: "C00004".into(),
            },
        )
        .unwrap();
    assert_eq!(ws_resp_again.status, ActionStatus::Done);
    assert_eq!(
        ws_resp_again.result,
        Some(ActionResult::WorkspacePath {
            path: ws_path.clone(),
            put_back: None,
            put_back_left_out: None,
            moved_to: None,
        })
    );
    assert_eq!(
        fs::read_to_string(Path::new(&ws_path).join("a.txt")).unwrap(),
        "unsaved human draft\n"
    );
    assert!(
        orch_store::read::kv_get(&ro, &workspace_kv_key("C00004"))
            .unwrap()
            .is_some()
    );

    // 4a. Modifying a protected file (`pyproject.toml`) must be rejected by nonexec deterministic
    //     checks, recording a failed `offering_id = "human"` attempt while keeping C00004 held.
    fs::write(
        Path::new(&ws_path).join("pyproject.toml"),
        "[project]\nname = \"tampered\"\n",
    )
    .unwrap();
    let m4_bad = link
        .act_on_diagnosis(
            "h-ws-done-bad".into(),
            &diag4,
            ActionParams::HoldWorkspaceDone {
                card_id: "C00004".into(),
                note: None,
            },
        )
        .unwrap();
    assert_eq!(m4_bad.status, ActionStatus::NeedsConfirm);
    let ch4_bad = m4_bad.challenge.unwrap();
    assert!(ch4_bad.human_only);
    assert_eq!(ch4_bad.op_label, unhold("C00004"));
    let bad_resp = link
        .confirm(&ch4_bad.challenge_id, "h-ws-done-bad-ok".into(), NOW + 4.5)
        .unwrap();
    assert_eq!(bad_resp.status, ActionStatus::Rejected);
    // The answer names the rule and the file, and the hold's row the rule.
    let error = bad_resp.error.unwrap();
    assert_eq!(error.code, "conflict");
    assert_eq!(error.message.key, MessageKey::HoldWorkspaceBrokenRule);
    let rule = Scalar::Str("outside_owns".into());
    assert_eq!(error.message.args["code"], rule);
    assert_eq!(error.message.text_args["paths"].text(), "pyproject.toml");
    poll_until(&mut link, |s| {
        refused(s).as_deref() == Some("manual_fix#2:check_failed:outside_owns")
    });
    assert_eq!(
        orch_store::read::get_card(&ro, "C00004")
            .unwrap()
            .unwrap()
            .state,
        "held"
    );
    let attempts_after_bad = orch_store::read::list_attempts_for_card(&ro, "C00004").unwrap();
    let failed_human = attempts_after_bad.last().unwrap();
    assert_eq!(failed_human.offering_id, "human");
    assert_eq!(failed_human.outcome.as_deref(), Some("failed"));
    assert!(
        failed_human
            .reason
            .as_deref()
            .is_some_and(|r| !r.is_empty())
    );

    // 4b. Removing the protected file and saving a valid human edit passes deterministic checks,
    //     records an `offering_id = "human"` attempt with the edited `result_tree`, and moves
    //     C00004 to `checking`.
    fs::remove_file(Path::new(&ws_path).join("pyproject.toml")).unwrap();
    fs::write(Path::new(&ws_path).join("a.txt"), "human fixed a\n").unwrap();
    let item4_retry = find_unhold(link.snapshot().unwrap(), "C00004");
    let diag4_retry = link.diagnosis(&item4_retry).unwrap();
    let m4 = link
        .act_on_diagnosis(
            "h-ws-done".into(),
            &diag4_retry,
            ActionParams::HoldWorkspaceDone {
                card_id: "C00004".into(),
                note: None,
            },
        )
        .unwrap();
    assert_eq!(m4.status, ActionStatus::NeedsConfirm);
    let ch4 = m4.challenge.unwrap();
    assert!(ch4.human_only);
    assert_eq!(ch4.op_label, unhold("C00004"));
    assert_eq!(
        link.confirm(&ch4.challenge_id, "h-ws-done-ok".into(), NOW + 5.0)
            .unwrap()
            .status,
        ActionStatus::Done
    );
    poll_until(&mut link, |s| {
        s.cards
            .iter()
            .any(|c| c.card_id == "C00004" && c.state == CardState::Checking)
    });
    let attempts_after_ok = orch_store::read::list_attempts_for_card(&ro, "C00004").unwrap();
    let ok_human = attempts_after_ok.last().unwrap();
    assert_eq!(ok_human.offering_id, "human");
    assert_eq!(ok_human.role, "build");
    assert_eq!(ok_human.outcome.as_deref(), Some("succeeded"));
    assert!(
        orch_store::work::attempt_end_mark(&ro, &ok_human.id)
            .unwrap()
            .is_some(),
        "human workspace fix attempt must persist an EndMark for Resident/Engine"
    );
    let collected_tree = ok_human.result_tree.as_deref().expect("human result_tree");
    let can_repo = eng.root.join("can.git");
    assert_eq!(
        run_git(&can_repo, &["show", &format!("{collected_tree}:a.txt")]),
        "human fixed a"
    );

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
    assert_eq!(ch6.op_label, unhold("C00006"));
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

/// Two goals of one card each, both merged: the last merge is `M2`, of `C00002` and `G2`. Returns
/// the canonical repository and its main.
fn seed_two_goals(conn: &mut orch_store::Connection, root: &Path) -> (PathBuf, String) {
    let (src, can, base_sha, c1_sha, c2_sha) = setup_undo_repos(root);
    orch_store::write(conn, |tx| {
        tx.execute(
            "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
             VALUES ('R1', ?1, ?2, 'main', ?3)",
            (src.to_str().unwrap(), can.to_str().unwrap(), NOW - 100.0),
        )?;
        for (gid, lid, cid, mid, old_sha, new_sha, ts) in [
            ("G1", "L1", "C00001", "M1", &base_sha, &c1_sha, NOW - 50.0),
            ("G2", "L2", "C00002", "M2", &c1_sha, &c2_sha, NOW - 40.0),
        ] {
            orch_store::work::insert_goal(
                tx,
                &orch_store::work::NewGoal {
                    id: gid,
                    repo_id: "R1",
                    prompt: "undo check test",
                    state: "done",
                    milestone: Some("M1"),
                    allowed_effects: &[],
                    created_at: Some(ts - 10.0),
                },
                ts - 10.0,
            )?;
            orch_store::v4::set_goal_phase(tx, gid, "briefing", ts)?;
            orch_store::work::insert_lineage(tx, lid, "R1", &[], &[], ts - 10.0)?;
            let spec = json!({
                "slug": cid,
                "kind": "chore",
                "title": cid,
                "instructions": "Work",
                "owns_paths": ["a.txt", "b.txt"]
            });
            orch_store::work::insert_cards(
                tx,
                &[orch_store::work::NewCard {
                    id: cid,
                    goal_id: gid,
                    repo_id: "R1",
                    lineage_id: lid,
                    slug: cid,
                    kind: "chore",
                    spec: &spec,
                    depends_on: &[],
                    state: "merged",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: None,
                    hold_kind: None,
                    created_at: Some(ts - 5.0),
                }],
                ts,
            )?;
            tx.execute(
                "INSERT INTO merges \
                 (id, card_id, repo_id, candidate_sha, expected_old_sha, status, \
                  enqueued_at, updated_at, merged_at) \
                 VALUES (?1, ?2, 'R1', ?3, ?4, 'merged', ?5, ?5, ?5)",
                (mid, cid, new_sha, old_sha, ts),
            )?;
        }
        Ok(())
    })
    .unwrap();
    (can, c2_sha)
}

fn set_checks(db_path: &Path, verification: serde_json::Value) {
    let mut rw = orch_store::open(db_path).unwrap();
    orch_store::write(&mut rw, |tx| {
        orch_store::v4::upsert_repo_profile(
            tx,
            &orch_store::v4::RepoProfileRow {
                repo_id: "R1".to_owned(),
                profile_version: 1,
                source_kind: "local_git".to_owned(),
                default_branch: "main".to_owned(),
                remote: None,
                form: "cli".to_owned(),
                languages: vec!["rust".to_owned()],
                manifests: vec![],
                verification,
                env: json!({}),
                guardrail_tools: vec![],
                guardrail_gaps: vec![],
                protected_extra: vec![],
                landing_default: "branch".to_owned(),
                hash: "sha256:profile".to_owned(),
                confirmed_at: NOW,
            },
        )
    })
    .unwrap();
}

#[test]
fn plain_board_runs_configured_repo_profile_undo_checks_without_custom_hook() {
    let can_holder = Arc::new(Mutex::new(PathBuf::new()));
    let can_ref = Arc::clone(&can_holder);
    let c2_holder = Arc::new(Mutex::new(String::new()));
    let c2_ref = Arc::clone(&c2_holder);

    // Plain `Board::new()` (no `with_undo_check` override — same production path as `Resident::serve`).
    let eng = LiveEngine::start("plain-undo-check", move |conn, root| {
        let (can, c2_sha) = seed_two_goals(conn, root);
        *can_ref.lock().unwrap() = can;
        *c2_ref.lock().unwrap() = c2_sha;
    });

    let can = can_holder.lock().unwrap().clone();
    let c2_sha = c2_holder.lock().unwrap().clone();
    let mut link = eng.connect();

    // 1. Without `repo_profiles` verification or `full_test`, plain Board fails closed (`refused`).
    let refused_resp = link
        .act(&ActionRequest {
            request_id: "plain-undo-refused".to_owned(),
            action: ActionKind::UndoLastMerge,
            item_id: None,
            target: Some(TargetRef {
                kind: Kind::Goal,
                id: "G2".to_owned(),
            }),
            params: ActionParams::UndoLastMerge {
                goal_id: Some("G2".to_owned()),
                repo_id: None,
            },
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: Some("M2".to_owned()),
            },
        })
        .unwrap();
    assert_eq!(refused_resp.status, ActionStatus::Rejected);
    assert_eq!(refused_resp.error.unwrap().code, "refused");
    assert_eq!(run_git(&can, &["rev-parse", "refs/heads/main"]), c2_sha);

    let fake_pytest_dir = eng.root.join("fake-pytest");
    private_dir(&fake_pytest_dir);
    let write_fake_pytest = |name: &str, cond_cmd: &str| -> Vec<String> {
        let script_path = fake_pytest_dir.join(name);
        let script = format!(
            "#!/bin/sh\n\
             out=''\n\
             for a in \"$@\"; do\n\
               case \"$a\" in\n\
                 --junitxml=*) out=\"${{a#--junitxml=}}\" ;;\n\
               esac\n\
             done\n\
             test -n \"$out\" || exit 2\n\
             if {cond_cmd}; then\n\
               cat <<'EOF' > \"$out\"\n\
<testsuite name=\"pytest\" tests=\"1\" errors=\"0\" failures=\"0\" skipped=\"0\"><testcase classname=\"test_undo\" file=\"test_undo.py\" name=\"test_ok\"/></testsuite>\n\
EOF\n\
               exit 0\n\
             else\n\
               cat <<'EOF' > \"$out\"\n\
<testsuite name=\"pytest\" tests=\"1\" errors=\"0\" failures=\"1\" skipped=\"0\"><testcase classname=\"test_undo\" file=\"test_undo.py\" name=\"test_ok\"><failure message=\"cond\">cond</failure></testcase></testsuite>\n\
EOF\n\
               exit 1\n\
             fi\n"
        );
        fs::write(&script_path, script).unwrap();
        vec![
            "/bin/sh".to_owned(),
            script_path.to_string_lossy().into_owned(),
        ]
    };

    let set_verification_json = |verification| set_checks(&eng.db_path, verification);

    let set_verification = |smoke_cmd: &str, full_argv: Vec<String>, timeout_s: u64| {
        set_verification_json(json!({
            "spec_version": 1,
            "checks": [
                {
                    "kind": "smoke_cli",
                    "check_id": "smoke_revert",
                    "command": {
                        "argv": ["/bin/sh", "-c", smoke_cmd],
                        "cwd": ".",
                        "env": [],
                        "timeout_s": timeout_s,
                        "display": "smoke"
                    },
                    "stdin": null,
                    "expect_exit": 0,
                    "stdout_contains": [],
                    "stdout_json_keys": ["ok"]
                },
                {
                    "kind": "junit",
                    "check_id": "full_revert",
                    "runner": "pytest",
                    "argv": full_argv,
                    "expect": { "tests_min": 1, "failed": 0, "skipped": 0 },
                    "scope": "full"
                }
            ],
            "seed_check": "smoke_revert",
            "full_test": ["full_revert"],
            "m1_checks": ["smoke_revert"],
            "network": "none",
            "gpu": "none",
            "metric_scoring": "local",
            "proofs": [],
            "red_on_base": {},
            "feature_map_checks": { "areas": [] },
            "ratchet": null,
            "hash": "sha256:test"
        }));
    };

    let db_undo_snapshot = |goal_id: &str, card_id: &str| -> (String, String, i64) {
        let ro = orch_store::open_read_only(&eng.db_path).unwrap();
        let goal_state: String = ro
            .query_row("SELECT state FROM goals WHERE id = ?1", [goal_id], |r| {
                r.get(0)
            })
            .unwrap();
        let card_state: String = ro
            .query_row("SELECT state FROM cards WHERE id = ?1", [card_id], |r| {
                r.get(0)
            })
            .unwrap();
        let revert_count: i64 = ro
            .query_row(
                "SELECT COUNT(*) FROM merges WHERE revert_of IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        (goal_state, card_state, revert_count)
    };

    // 2. Failing deterministic check in `repo_profiles.verification` refuses the accepted undo,
    //    leaving canonical `main` and DB rows untouched.
    let g2_before = db_undo_snapshot("G2", "C00002");
    set_verification(
        "test -f missing_file.txt && printf '{\"ok\":true}'",
        vec!["/usr/bin/true".to_owned()],
        30,
    );
    let m_fail = link
        .act(&ActionRequest {
            request_id: "plain-undo-fail".to_owned(),
            action: ActionKind::UndoLastMerge,
            item_id: None,
            target: Some(TargetRef {
                kind: Kind::Goal,
                id: "G2".to_owned(),
            }),
            params: ActionParams::UndoLastMerge {
                goal_id: Some("G2".to_owned()),
                repo_id: None,
            },
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: Some("M2".to_owned()),
            },
        })
        .unwrap();
    assert_eq!(m_fail.status, ActionStatus::NeedsConfirm);
    let why = eng.refused(
        &mut link,
        &m_fail.challenge.unwrap().challenge_id,
        "plain-undo-fail-ok",
        NOW + 1.0,
    );
    assert_eq!(why, "undo refused: check smoke_revert failed");
    assert_eq!(run_git(&can, &["rev-parse", "refs/heads/main"]), c2_sha);
    assert_eq!(db_undo_snapshot("G2", "C00002"), g2_before);

    // 2a. `smoke_cli` exiting 0 with missing `stdout_json_keys` (`{}`) must also fail closed
    //     without moving canonical `main` or mutating DB state.
    set_verification("printf '{}'", vec!["/usr/bin/true".to_owned()], 30);
    let m_bad_json = link
        .act(&ActionRequest {
            request_id: "plain-undo-bad-json".to_owned(),
            action: ActionKind::UndoLastMerge,
            item_id: None,
            target: Some(TargetRef {
                kind: Kind::Goal,
                id: "G2".to_owned(),
            }),
            params: ActionParams::UndoLastMerge {
                goal_id: Some("G2".to_owned()),
                repo_id: None,
            },
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: Some("M2".to_owned()),
            },
        })
        .unwrap();
    assert_eq!(m_bad_json.status, ActionStatus::NeedsConfirm);
    let why = eng.refused(
        &mut link,
        &m_bad_json.challenge.unwrap().challenge_id,
        "plain-undo-bad-json-ok",
        NOW + 1.2,
    );
    assert_eq!(why, "undo refused: check smoke_revert failed");
    assert_eq!(run_git(&can, &["rev-parse", "refs/heads/main"]), c2_sha);
    assert_eq!(db_undo_snapshot("G2", "C00002"), g2_before);

    // 2b. Timed-out check with a grandchild holding stdout open must kill the process group and
    //     refuse the undo promptly.
    set_verification(
        "sleep 600 & exec sleep 600",
        vec!["/usr/bin/true".to_owned()],
        1,
    );
    let m_timeout = link
        .act(&ActionRequest {
            request_id: "plain-undo-timeout".to_owned(),
            action: ActionKind::UndoLastMerge,
            item_id: None,
            target: Some(TargetRef {
                kind: Kind::Goal,
                id: "G2".to_owned(),
            }),
            params: ActionParams::UndoLastMerge {
                goal_id: Some("G2".to_owned()),
                repo_id: None,
            },
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: Some("M2".to_owned()),
            },
        })
        .unwrap();
    assert_eq!(m_timeout.status, ActionStatus::NeedsConfirm);
    let t0 = Instant::now();
    let why = eng.refused(
        &mut link,
        &m_timeout.challenge.unwrap().challenge_id,
        "plain-undo-timeout-ok",
        NOW + 1.5,
    );
    assert_eq!(why, "undo refused: check smoke_revert failed");
    assert!(
        t0.elapsed() < Duration::from_secs(6),
        "grandchild timeout stalled the checks for {:?}",
        t0.elapsed()
    );
    assert_eq!(run_git(&can, &["rev-parse", "refs/heads/main"]), c2_sha);
    assert_eq!(db_undo_snapshot("G2", "C00002"), g2_before);

    // 3. Passing smoke check (including `stdout_json_keys`) + failing full-only check succeeds on
    //    `TreeUnchanged` (`UndoLastMerge` on latest merge M2 skips the `Full`-only check).
    let fail_full_pytest = write_fake_pytest("fail_full.sh", "test -f only_when_tree_changed.txt");
    set_verification(
        "test -f a.txt && test ! -f b.txt && printf '{\"ok\":true}'",
        fail_full_pytest.clone(),
        30,
    );
    let m_ok = link
        .act(&ActionRequest {
            request_id: "plain-undo-ok".to_owned(),
            action: ActionKind::UndoLastMerge,
            item_id: None,
            target: Some(TargetRef {
                kind: Kind::Goal,
                id: "G2".to_owned(),
            }),
            params: ActionParams::UndoLastMerge {
                goal_id: Some("G2".to_owned()),
                repo_id: None,
            },
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: Some("M2".to_owned()),
            },
        })
        .unwrap();
    assert_eq!(m_ok.status, ActionStatus::NeedsConfirm);
    eng.undone(
        &mut link,
        &m_ok.challenge.unwrap().challenge_id,
        "plain-undo-ok-confirm",
        NOW + 2.0,
    );
    let after_m2_undo = run_git(&can, &["rev-parse", "refs/heads/main"]);
    assert_ne!(after_m2_undo, c2_sha);

    // 4. Push an unrelated commit `c.txt` onto canonical `main` so undoing G1/M1 runs under
    //    `RevertCheckScope::TreeChanged` (must execute the `Full` check too!).
    let work3 = eng.root.join("work3");
    run_git(
        &eng.root,
        &["clone", can.to_str().unwrap(), work3.to_str().unwrap()],
    );
    run_git(&work3, &["config", "user.name", "Worker"]);
    run_git(&work3, &["config", "user.email", "worker@example.com"]);
    fs::write(work3.join("c.txt"), "feature c\n").unwrap();
    run_git(&work3, &["add", "c.txt"]);
    run_git(&work3, &["commit", "-m", "later commit c"]);
    run_git(&work3, &["push", "origin", "main"]);
    let c3_sha = run_git(&can, &["rev-parse", "refs/heads/main"]);
    let g1_before = db_undo_snapshot("G1", "C00001");

    // 4a. Unsupported `artifact` check in `full_test` is refused under `TreeChanged`,
    //     leaving canonical `main` and DB rows unchanged.
    set_verification_json(json!({
        "spec_version": 1,
        "checks": [
            {
                "kind": "smoke_cli",
                "check_id": "smoke_revert",
                "command": {
                    "argv": ["/bin/sh", "-c", "test ! -f a.txt && printf '{\"ok\":true}'"],
                    "cwd": ".",
                    "env": [],
                    "timeout_s": 30,
                    "display": "smoke"
                },
                "stdin": null,
                "expect_exit": 0,
                "stdout_contains": [],
                "stdout_json_keys": ["ok"]
            },
            {
                "kind": "artifact",
                "check_id": "full_revert",
                "produce": null,
                "path_glob": "absent.csv",
                "format": "csv",
                "columns": [],
                "rows_min": 1,
                "size_max_mb": 10
            }
        ],
        "seed_check": "smoke_revert",
        "full_test": ["full_revert"],
        "m1_checks": ["smoke_revert"],
        "network": "none",
        "gpu": "none",
        "metric_scoring": "local",
        "proofs": [],
        "red_on_base": {},
        "feature_map_checks": { "areas": [] },
        "ratchet": null,
        "hash": "sha256:test"
    }));
    let m_g1_art = link
        .act(&ActionRequest {
            request_id: "plain-undo-g1-artifact".to_owned(),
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
        })
        .unwrap();
    assert_eq!(m_g1_art.status, ActionStatus::NeedsConfirm);
    let why = eng.refused(
        &mut link,
        &m_g1_art.challenge.unwrap().challenge_id,
        "plain-undo-g1-artifact-ok",
        NOW + 2.5,
    );
    assert_eq!(why, "undo refused: check full_revert failed");
    assert_eq!(run_git(&can, &["rev-parse", "refs/heads/main"]), c3_sha);
    assert_eq!(db_undo_snapshot("G1", "C00001"), g1_before);

    // 4b. `junit` check exiting 0 without writing any JUnit report (`/usr/bin/true`) fails closed
    //     under `TreeChanged`, leaving canonical `main` and DB rows unchanged.
    set_verification(
        "test ! -f a.txt && printf '{\"ok\":true}'",
        vec!["/usr/bin/true".to_owned()],
        30,
    );
    let m_g1_nojunit = link
        .act(&ActionRequest {
            request_id: "plain-undo-g1-nojunit".to_owned(),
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
        })
        .unwrap();
    assert_eq!(m_g1_nojunit.status, ActionStatus::NeedsConfirm);
    let why = eng.refused(
        &mut link,
        &m_g1_nojunit.challenge.unwrap().challenge_id,
        "plain-undo-g1-nojunit-ok",
        NOW + 2.8,
    );
    assert_eq!(why, "undo refused: check full_revert failed");
    assert_eq!(run_git(&can, &["rev-parse", "refs/heads/main"]), c3_sha);
    assert_eq!(db_undo_snapshot("G1", "C00001"), g1_before);

    // 4c. Failing `junit` test case (`only_when_tree_changed.txt` missing) refuses the undo.
    set_verification(
        "test ! -f a.txt && printf '{\"ok\":true}'",
        fail_full_pytest,
        30,
    );
    let m_g1_fail = link
        .act(&ActionRequest {
            request_id: "plain-undo-g1-fail".to_owned(),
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
        })
        .unwrap();
    assert_eq!(m_g1_fail.status, ActionStatus::NeedsConfirm);
    let why = eng.refused(
        &mut link,
        &m_g1_fail.challenge.unwrap().challenge_id,
        "plain-undo-g1-fail-ok",
        NOW + 3.0,
    );
    assert_eq!(why, "undo refused: check full_revert failed");
    assert_eq!(run_git(&can, &["rev-parse", "refs/heads/main"]), c3_sha);
    assert_eq!(db_undo_snapshot("G1", "C00001"), g1_before);

    // 4c-2. Long pytest stdout (>256 KiB) ending in `1 passed, 1 deselected` must still fail
    //       closed and preserve canonical `main` and DB rows unchanged.
    let long_deselected_path = fake_pytest_dir.join("long_deselected.sh");
    fs::write(
        &long_deselected_path,
        "#!/bin/sh\n\
         out=''\n\
         for a in \"$@\"; do\n\
           case \"$a\" in\n\
             --junitxml=*) out=\"${a#--junitxml=}\" ;;\n\
           esac\n\
         done\n\
         test -n \"$out\" || exit 2\n\
         cat <<'EOF' > \"$out\"\n\
<testsuite name=\"pytest\" tests=\"1\" errors=\"0\" failures=\"0\" skipped=\"0\"><testcase classname=\"test_undo\" file=\"test_undo.py\" name=\"test_ok\"/></testsuite>\n\
EOF\n\
         awk 'BEGIN { for (i = 0; i < 4200; i++) print \"................................................................\" }'\n\
         printf '1 passed, 1 deselected in 0.10s\\n'\n\
         exit 0\n",
    )
    .unwrap();
    set_verification(
        "test ! -f a.txt && printf '{\"ok\":true}'",
        vec![
            "/bin/sh".to_owned(),
            long_deselected_path.to_string_lossy().into_owned(),
        ],
        30,
    );
    let m_g1_deselected = link
        .act(&ActionRequest {
            request_id: "plain-undo-g1-long-deselected".to_owned(),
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
        })
        .unwrap();
    assert_eq!(m_g1_deselected.status, ActionStatus::NeedsConfirm);
    let why = eng.refused(
        &mut link,
        &m_g1_deselected.challenge.unwrap().challenge_id,
        "plain-undo-g1-long-deselected-ok",
        NOW + 3.5,
    );
    assert_eq!(why, "undo refused: check full_revert failed");
    assert_eq!(run_git(&can, &["rev-parse", "refs/heads/main"]), c3_sha);
    assert_eq!(db_undo_snapshot("G1", "C00001"), g1_before);

    // 4d. Passing control: `smoke_cli` (`stdout_json_keys = ["ok"]`) + `junit` producing a valid
    //     1-test passing XML report on the reverted tree (`c.txt` present, `a.txt` removed) -> `Done`.
    let pass_full_pytest = write_fake_pytest("pass_full.sh", "test -f c.txt && test ! -f a.txt");
    set_verification(
        "test ! -f a.txt && printf '{\"ok\":true}'",
        pass_full_pytest,
        30,
    );
    let m_g1_ok = link
        .act(&ActionRequest {
            request_id: "plain-undo-g1-ok".to_owned(),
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
        })
        .unwrap();
    assert_eq!(m_g1_ok.status, ActionStatus::NeedsConfirm);
    eng.undone(
        &mut link,
        &m_g1_ok.challenge.unwrap().challenge_id,
        "plain-undo-g1-ok-confirm",
        NOW + 4.0,
    );
    let final_sha = run_git(&can, &["rev-parse", "refs/heads/main"]);
    assert_ne!(final_sha, c3_sha);
    assert_eq!(
        run_git(&can, &["show", &format!("{final_sha}:c.txt")]),
        "feature c"
    );
}

#[test]
fn accepted_checks_run_on_while_the_screen_is_answered_and_say_what_came_of_them() {
    let (tx_can, rx_can) = mpsc::channel();
    let eng = LiveEngine::start("slow-checks", move |conn, root| {
        tx_can.send(seed_two_goals(conn, root)).unwrap();
    });
    let (can, c2_sha) = rx_can.recv().unwrap();
    // The check waits for a file, and passes if that says so.
    let go = eng.root.join("go");
    let wait = format!(
        "while ! [ -f '{0}' ]; do sleep 0.02; done; read -r how < '{0}'; \
         printf '{{\"%s\":true}}' \"$how\"",
        go.display()
    );
    set_checks(
        &eng.db_path,
        json!({
            "spec_version": 1,
            "checks": [{
                "kind": "smoke_cli",
                "check_id": "smoke",
                "command": {
                    "argv": ["/bin/sh", "-c", wait], "cwd": ".", "env": [],
                    "timeout_s": 60, "display": "smoke"
                },
                "stdin": null,
                "expect_exit": 0,
                "stdout_contains": [],
                "stdout_json_keys": ["ok"]
            }],
            "seed_check": "smoke",
            "full_test": ["smoke"],
            "m1_checks": ["smoke"],
            "network": "none",
            "gpu": "none",
            "metric_scoring": "local",
            "proofs": [],
            "red_on_base": {},
            "feature_map_checks": { "areas": [] },
            "ratchet": null,
            "hash": "sha256:test"
        }),
    );
    let mut link = eng.connect();
    let banner = |s: &orch_contract::Snapshot, id: &str| {
        let shown = s.banners.iter().find(|b| b.banner_id == id)?;
        Some((
            shown.message.key,
            shown.message.args.get("check_id").cloned(),
        ))
    };
    let failed = Some((
        MessageKey::PrepareDetailCheckFailed,
        Some(Scalar::Str("smoke".into())),
    ));
    let undo = |id: &str| ActionRequest {
        request_id: id.to_owned(),
        action: ActionKind::UndoLastMerge,
        item_id: None,
        target: Some(TargetRef {
            kind: Kind::Goal,
            id: "G2".to_owned(),
        }),
        params: ActionParams::UndoLastMerge {
            goal_id: Some("G2".to_owned()),
            repo_id: None,
        },
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: Some("M2".to_owned()),
        },
    };

    // An undo, first with checks that fail and then with checks that pass.
    for (n, how) in ["no", "ok"].into_iter().enumerate() {
        let _ = fs::remove_file(&go);
        let modal = link.act(&undo(&format!("slow-undo-{n}"))).unwrap();
        // What the last try said is gone before this one starts: a screen that waits goes on
        // when its page changes.
        poll_until(&mut link, |s| banner(s, "landing:G2").is_none());
        let challenge = modal.challenge.unwrap().challenge_id;
        eng.yes(
            &mut link,
            &challenge,
            &format!("slow-undo-yes-{n}"),
            NOW + 1.0,
        );
        // The engine goes on: it answers, and says that it is busy with this one.
        let again = link.act(&undo(&format!("slow-undo-again-{n}"))).unwrap();
        assert_eq!(again.status, ActionStatus::Rejected);
        assert_eq!(again.error.unwrap().message.key, MessageKey::ErrorBusy);
        assert_eq!(run_git(&can, &["rev-parse", "refs/heads/main"]), c2_sha);
        fs::write(eng.root.join("how"), format!("{how}\n")).unwrap();
        fs::rename(eng.root.join("how"), &go).unwrap();
        if how == "no" {
            poll_until(&mut link, |s| banner(s, "landing:G2") == failed);
            assert_eq!(run_git(&can, &["rev-parse", "refs/heads/main"]), c2_sha);
        }
    }
    poll_until(&mut link, |s| {
        s.cards
            .iter()
            .any(|c| c.card_id == "C00002" && c.state == CardState::Held)
            && banner(s, "landing:G2").is_none()
    });
    assert_ne!(run_git(&can, &["rev-parse", "refs/heads/main"]), c2_sha);

    // The person fixes the held card by hand, with the same two ends.
    let held = |s: &orch_contract::Snapshot| {
        let rows = &s.todo.decide_now;
        rows.iter().find(|i| i.item_id == "unhold:C00002").cloned()
    };
    let row = held(link.snapshot().unwrap()).unwrap();
    let diagnosis = link.diagnosis(&row).unwrap();
    let card_id = || "C00002".to_owned();
    let open = ActionParams::HoldOpenWorkspace { card_id: card_id() };
    let opened = link.act_on_diagnosis("slow-open".into(), &diagnosis, open);
    let Some(ActionResult::WorkspacePath { path, .. }) = opened.unwrap().result else {
        panic!("no workspace");
    };
    fs::write(Path::new(&path).join("b.txt"), "by hand\n").unwrap();
    for (n, how) in ["no", "ok"].into_iter().enumerate() {
        let _ = fs::remove_file(&go);
        let before = held(link.snapshot().unwrap()).unwrap();
        let diagnosis = link.diagnosis(&before).unwrap();
        let done = || ActionParams::HoldWorkspaceDone {
            card_id: card_id(),
            note: None,
        };
        let modal = link
            .act_on_diagnosis(format!("slow-done-{n}"), &diagnosis, done())
            .unwrap();
        let challenge = modal.challenge.unwrap().challenge_id;
        eng.yes(
            &mut link,
            &challenge,
            &format!("slow-done-yes-{n}"),
            NOW + 2.0,
        );
        // Nothing else is done to that card meanwhile.
        let skip = ActionParams::HoldSkipCard { card_id: card_id() };
        for (what, params) in [("again", done()), ("skip", skip)] {
            let id = format!("slow-done-{what}-{n}");
            let busy = link.act_on_diagnosis(id, &diagnosis, params).unwrap();
            assert_eq!(busy.status, ActionStatus::Rejected, "{what}");
            assert_eq!(busy.error.unwrap().message.key, MessageKey::ErrorBusy);
        }

        fs::write(eng.root.join("how"), format!("{how}\n")).unwrap();
        fs::rename(eng.root.join("how"), &go).unwrap();
        if how == "no" {
            // The row is not the one the person acted on, so a screen that waits goes on. It
            // says why, and the hold is no newer than it was.
            poll_until(&mut link, |s| {
                banner(s, "hold:C00002") == failed && held(s).is_some_and(|row| row != before)
            });
            let row = held(link.snapshot().unwrap()).unwrap();
            assert_eq!(row.detail.unwrap().text, "manual_fix#1:check_failed:smoke");
            assert_eq!(row.created_at, before.created_at);
        }
    }
    poll_until(&mut link, |s| {
        s.cards
            .iter()
            .any(|c| c.card_id == "C00002" && c.state == CardState::Checking)
            && banner(s, "hold:C00002").is_none()
    });
}
