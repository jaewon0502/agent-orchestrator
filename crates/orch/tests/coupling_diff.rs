//! Coupling point 2 (PORTING.md S5b): the real TUI protocol driver
//! (`orch_tui::link::EngineLink<SocketClient>`) talks to the real Rust engine
//! (`HumanServer` + `EngineHandler` + `Board`) over a Unix domain socket for
//! `ux_query("diff", {goal_id | card_id, path?})` covering merged goals, single-file
//! rename filtering, merged cards, unmerged card WIP refs, and `NotFound` handling.
#![cfg(unix)]

use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use orch_client::{SocketAccess, SocketClient};
use orch_contract::CardKind;
use orch_engine::gitops::WIP_PREFIX;
use orch_engine::human::handler::{Board, Desk};
use orch_engine::human::server::{HumanServer, PeerContext, ServerOptions, Stopper};
use orch_engine::peercheck::{PeerLevel, PeerVerdict};
use orch_engine::uxview::EngineFacts;
use orch_tui::link::{DiffTarget, EngineLink, LinkAccess, LinkError, Sync};

const NOW: f64 = 1_765_400_000.0;

type Screen = EngineLink<SocketClient>;

fn private_dir(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn short_tmp(tag: &str) -> PathBuf {
    let n = RandomState::new().hash_one((std::process::id(), tag, Instant::now()));
    let dir = std::env::temp_dir().join(format!("orch-df-{tag}-{:08x}", n as u32));
    private_dir(&dir);
    dir
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "orch-test")
        .env("GIT_AUTHOR_EMAIL", "orch-test@example.com")
        .env("GIT_COMMITTER_NAME", "orch-test")
        .env("GIT_COMMITTER_EMAIL", "orch-test@example.com")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("git execution");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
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
    fn start() -> Self {
        let root = short_tmp("live");
        let work_repo = root.join("work");
        let canonical = root.join("canonical.git");
        fs::create_dir_all(&work_repo).unwrap();

        run_git(&work_repo, &["init", "-q", "-b", "main"]);
        fs::create_dir_all(work_repo.join("src")).unwrap();
        fs::write(
            work_repo.join("src/old_name.rs"),
            "pub fn alpha() -> i32 {\n    1\n}\n\npub fn beta() -> i32 {\n    2\n}\n",
        )
        .unwrap();
        fs::write(work_repo.join("src/lib.rs"), "pub mod old_name;\n").unwrap();
        run_git(&work_repo, &["add", "."]);
        run_git(&work_repo, &["commit", "-q", "-m", "base"]);
        let c0 = run_git(&work_repo, &["rev-parse", "HEAD"]);

        // Card 1 commit: rename src/old_name.rs -> src/renamed.rs with a small edit.
        run_git(&work_repo, &["mv", "src/old_name.rs", "src/renamed.rs"]);
        fs::write(
            work_repo.join("src/renamed.rs"),
            "pub fn alpha() -> i32 {\n    1\n}\n\npub fn beta() -> i32 {\n    20\n}\n",
        )
        .unwrap();
        run_git(&work_repo, &["add", "."]);
        run_git(&work_repo, &["commit", "-q", "-m", "card1"]);
        let c1 = run_git(&work_repo, &["rev-parse", "HEAD"]);

        // Card 2 commit: update src/lib.rs.
        fs::write(
            work_repo.join("src/lib.rs"),
            "pub mod renamed;\npub const READY: bool = true;\n",
        )
        .unwrap();
        run_git(&work_repo, &["add", "."]);
        run_git(&work_repo, &["commit", "-q", "-m", "card2"]);
        let c2 = run_git(&work_repo, &["rev-parse", "HEAD"]);

        // Card 3 WIP commit (unmerged): create src/wip.rs on a detached commit pushed to refs/orch/wip/A00001.
        fs::write(work_repo.join("src/wip.rs"), "pub fn draft() {}\n").unwrap();
        run_git(&work_repo, &["add", "."]);
        run_git(&work_repo, &["commit", "-q", "-m", "card3-wip"]);
        let c3_wip = run_git(&work_repo, &["rev-parse", "HEAD"]);

        // Card 4 committing candidate (no WIP ref): create src/committing.rs on top of c2.
        run_git(&work_repo, &["checkout", "-q", &c2]);
        fs::write(
            work_repo.join("src/committing.rs"),
            "pub fn landing_now() {}\n",
        )
        .unwrap();
        run_git(&work_repo, &["add", "."]);
        run_git(&work_repo, &["commit", "-q", "-m", "card4-committing"]);
        let c4_cand = run_git(&work_repo, &["rev-parse", "HEAD"]);

        // Card 5 requeued merge (stale candidate) + newer WIP ref (refs/orch/wip/A00005).
        run_git(&work_repo, &["checkout", "-q", &c2]);
        fs::write(work_repo.join("src/stale_queued.rs"), "pub fn old() {}\n").unwrap();
        run_git(&work_repo, &["add", "."]);
        run_git(&work_repo, &["commit", "-q", "-m", "card5-stale-queued"]);
        let c5_stale = run_git(&work_repo, &["rev-parse", "HEAD"]);

        run_git(&work_repo, &["checkout", "-q", &c2]);
        fs::write(work_repo.join("src/fresh_wip.rs"), "pub fn fresh() {}\n").unwrap();
        run_git(&work_repo, &["add", "."]);
        run_git(&work_repo, &["commit", "-q", "-m", "card5-fresh-wip"]);
        let c5_wip = run_git(&work_repo, &["rev-parse", "HEAD"]);

        // Restore main to c2 and keep all commits reachable in the bare canonical clone.
        run_git(&work_repo, &["checkout", "-q", "main"]);
        run_git(&work_repo, &["reset", "--hard", "-q", &c2]);
        run_git(&work_repo, &["update-ref", "refs/test/c3-wip", &c3_wip]);
        run_git(&work_repo, &["update-ref", "refs/test/c4-cand", &c4_cand]);
        run_git(&work_repo, &["update-ref", "refs/test/c5-stale", &c5_stale]);
        run_git(&work_repo, &["update-ref", "refs/test/c5-wip", &c5_wip]);

        run_git(
            &root,
            &[
                "clone",
                "--bare",
                "--mirror",
                "-q",
                work_repo.to_str().unwrap(),
                canonical.to_str().unwrap(),
            ],
        );
        run_git(
            &canonical,
            &["update-ref", &format!("{WIP_PREFIX}A00001"), &c3_wip],
        );
        run_git(
            &canonical,
            &["update-ref", &format!("{WIP_PREFIX}A00005"), &c5_wip],
        );
        // Card 6: the worker's attempt has a WIP ref, the person's own fix after it is a tree.
        run_git(
            &canonical,
            &["update-ref", &format!("{WIP_PREFIX}A00006"), &c3_wip],
        );
        let own_fix = run_git(&canonical, &["rev-parse", &format!("{c5_wip}^{{tree}}")]);

        let db_path = root.join("orch.db");
        let socket = root.join("engine.sock");
        let stop_file = root.join("stop-request");
        let (handler, desk) = Desk::pair_with(stop_file, || NOW, Board::new());

        let mut conn = orch_store::open(&db_path).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', ?1, ?2, 'main', ?3)",
                (
                    work_repo.to_str().unwrap(),
                    canonical.to_str().unwrap(),
                    NOW - 500.0,
                ),
            )?;
            orch_store::work::insert_goal(
                tx,
                &orch_store::work::NewGoal {
                    id: "G1",
                    repo_id: "R1",
                    prompt: "rename and wire",
                    state: "active",
                    milestone: None,
                    allowed_effects: &[],
                    created_at: Some(NOW - 400.0),
                },
                NOW - 400.0,
            )?;
            for lid in ["L1", "L2", "L3", "L4", "L5", "L6", "L7"] {
                orch_store::work::insert_lineage(tx, lid, "R1", &[], &[], NOW - 400.0)?;
            }
            let spec = serde_json::json!({});
            // The tests of this pinned card reach main with the build that names them.
            let tests = serde_json::json!({"acceptance": {
                "card": "C00007", "paths": ["src/lib.rs"], "test_ids": [],
            }});
            let cards = [
                orch_store::work::NewCard {
                    id: "C00001",
                    goal_id: "G1",
                    repo_id: "R1",
                    lineage_id: "L1",
                    slug: "rename-file",
                    kind: "build",
                    spec: &spec,
                    depends_on: &[],
                    state: "merged",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: None,
                    hold_kind: None,
                    created_at: Some(NOW - 300.0),
                },
                orch_store::work::NewCard {
                    id: "C00002",
                    goal_id: "G1",
                    repo_id: "R1",
                    lineage_id: "L2",
                    slug: "wire-lib",
                    kind: "build",
                    spec: &tests,
                    depends_on: &[],
                    state: "merged",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: None,
                    hold_kind: None,
                    created_at: Some(NOW - 200.0),
                },
                orch_store::work::NewCard {
                    id: "C00003",
                    goal_id: "G1",
                    repo_id: "R1",
                    lineage_id: "L3",
                    slug: "wip-card",
                    kind: "build",
                    spec: &spec,
                    depends_on: &[],
                    state: "held",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: Some("stuck"),
                    hold_kind: Some("strikes"),
                    created_at: Some(NOW - 100.0),
                },
                orch_store::work::NewCard {
                    id: "C00004",
                    goal_id: "G1",
                    repo_id: "R1",
                    lineage_id: "L4",
                    slug: "committing-card",
                    kind: "build",
                    spec: &spec,
                    depends_on: &[],
                    state: "merging",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: None,
                    hold_kind: None,
                    created_at: Some(NOW - 90.0),
                },
                orch_store::work::NewCard {
                    id: "C00005",
                    goal_id: "G1",
                    repo_id: "R1",
                    lineage_id: "L5",
                    slug: "requeued-card",
                    kind: "build",
                    spec: &spec,
                    depends_on: &[],
                    state: "queued",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: None,
                    hold_kind: None,
                    created_at: Some(NOW - 80.0),
                },
                orch_store::work::NewCard {
                    id: "C00006",
                    goal_id: "G1",
                    repo_id: "R1",
                    lineage_id: "L6",
                    slug: "fixed-by-hand",
                    kind: "build",
                    spec: &spec,
                    depends_on: &[],
                    state: "queued",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: None,
                    hold_kind: None,
                    created_at: Some(NOW - 70.0),
                },
                orch_store::work::NewCard {
                    id: "C00007",
                    goal_id: "G1",
                    repo_id: "R1",
                    lineage_id: "L7",
                    slug: "lib-tests",
                    kind: "test",
                    spec: &spec,
                    depends_on: &[],
                    state: "merged",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: None,
                    hold_kind: None,
                    created_at: Some(NOW - 70.0),
                },
            ];
            orch_store::work::insert_cards(tx, &cards, NOW - 300.0)?;
            tx.execute(
                "INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, expected_old_sha, \
                 enqueued_at, updated_at, merged_at) \
                 VALUES ('M1', 'R1', 'C00001', 'merged', ?1, ?2, ?3, ?3, ?3)",
                (&c1, &c0, NOW - 250.0),
            )?;
            tx.execute(
                "INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, expected_old_sha, \
                 enqueued_at, updated_at, merged_at) \
                 VALUES ('M2', 'R1', 'C00002', 'merged', ?1, ?2, ?3, ?3, ?3)",
                (&c2, &c1, NOW - 150.0),
            )?;
            // Card 3 was merged once and undone, and has run again since.
            tx.execute(
                "INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, expected_old_sha, \
                 revert_of, enqueued_at, updated_at, merged_at) \
                 VALUES ('M6', 'R1', 'C00003', 'merged', ?1, ?2, NULL, ?3, ?3, ?3), \
                        ('M7', 'R1', 'C00003', 'merged', ?2, ?1, 'M6', ?4, ?4, ?4)",
                (&c5_stale, &c2, NOW - 80.0, NOW - 70.0),
            )?;
            tx.execute(
                "INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, expected_old_sha, \
                 enqueued_at, updated_at, merged_at) \
                 VALUES ('M4', 'R1', 'C00004', 'committing', ?1, ?2, ?3, ?3, NULL)",
                (&c4_cand, &c2, NOW - 60.0),
            )?;
            tx.execute(
                "INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, expected_old_sha, \
                 enqueued_at, updated_at, merged_at) \
                 VALUES ('M5', 'R1', 'C00005', 'queued', ?1, ?2, ?3, ?3, NULL)",
                (&c5_stale, &c2, NOW - 55.0),
            )?;
            tx.execute(
                "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, \
                 base_sha, start_tree, started_at, outcome) \
                 VALUES ('A00001', 'C00003', 'L3', 'build', 'offering-a', 'host-1', ?1, '', ?2, 'task_fail')",
                (&c2, NOW - 50.0),
            )?;
            tx.execute(
                "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, \
                 base_sha, start_tree, started_at, outcome) \
                 VALUES ('A00005', 'C00005', 'L5', 'build', 'offering-a', 'host-1', ?1, '', ?2, 'succeeded')",
                (&c2, NOW - 40.0),
            )?;
            tx.execute(
                "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, \
                 base_sha, start_tree, started_at, outcome, result_tree) \
                 VALUES ('A00006', 'C00006', 'L6', 'build', 'offering-a', 'host-1', ?1, '', ?2, 'task_fail', NULL), \
                        ('A00007', 'C00006', 'L6', 'build', 'human', 'human', ?1, '', ?3, 'succeeded', ?4)",
                (&c2, NOW - 40.0, NOW - 30.0, &own_fix),
            )?;
            Ok(())
        })
        .unwrap();

        let facts = EngineFacts::new("run-diff", NOW);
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
            while !stop_flag.load(Ordering::SeqCst) {
                if let Some(ticket) = desk.next(Duration::from_millis(10)) {
                    ticket.answer(|req| desk.board().answer(&mut conn, &facts, req, 0, NOW));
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
        if let Some(h) = self.manager.take() {
            let _ = h.join();
        }
        if let Some(h) = self.server.take() {
            let _ = h.join();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn diff_queries_for_goal_card_rename_filter_and_wip_couple_over_real_socket() {
    let engine = LiveEngine::start();
    let mut link = engine.connect();

    // 1. Full goal diff spans C0..C2 across both merged cards.
    let goal_diff = link.diff(DiffTarget::Goal("G1"), None).unwrap();
    assert_eq!(goal_diff.files.len(), 2);
    let renamed = goal_diff
        .files
        .iter()
        .find(|f| f.path == "src/renamed.rs")
        .expect("renamed file in goal diff");
    assert_eq!(renamed.status, "renamed");
    assert_eq!(renamed.added, 1);
    assert_eq!(renamed.removed, 1);
    // Each file names the cards whose merges changed it, and never one that was undone.
    let by = |path: &str| {
        let file = goal_diff.files.iter().find(|f| f.path == path).unwrap();
        (file.card_ids.clone().unwrap(), file.card_kinds.clone())
    };
    let one = |id: &str, kind| (vec![id.to_owned()], Some(vec![kind]));
    assert_eq!(by("src/renamed.rs"), one("C00001", CardKind::Build));
    assert_eq!(by("src/lib.rs"), one("C00007", CardKind::Test));

    // 2. Single-path filter preserves rename detection over the full commit pair.
    let filtered = link
        .diff(DiffTarget::Goal("G1"), Some("src/renamed.rs"))
        .unwrap();
    assert_eq!(filtered.files.len(), 1);
    assert_eq!(filtered.files[0].path, "src/renamed.rs");
    assert_eq!(filtered.files[0].status, "renamed");

    // 3. Merged card diff returns only C00001's commit range.
    let card1 = link.diff(DiffTarget::Card("C00001"), None).unwrap();
    assert_eq!(card1.files.len(), 1);
    assert_eq!(card1.files[0].path, "src/renamed.rs");
    assert_eq!(card1.files[0].status, "renamed");

    // 4. Unmerged held card falls back to its latest attempt WIP ref (refs/orch/wip/A00001),
    //    never to the merge that was undone or to the undo itself.
    let card3 = link.diff(DiffTarget::Card("C00003"), None).unwrap();
    assert_eq!(card3.files.len(), 1);
    assert_eq!(card3.files[0].path, "src/wip.rs");
    assert_eq!(card3.files[0].status, "added");

    // 5. Card with an active `committing` merge candidate and no WIP ref returns the committing diff.
    let card4 = link.diff(DiffTarget::Card("C00004"), None).unwrap();
    assert_eq!(card4.files.len(), 1);
    assert_eq!(card4.files[0].path, "src/committing.rs");
    assert_eq!(card4.files[0].status, "added");

    // 6. Requeued card (`status = 'queued'` preserving stale candidate SHAs) prefers the newer WIP ref.
    let card5 = link.diff(DiffTarget::Card("C00005"), None).unwrap();
    assert_eq!(card5.files.len(), 1);
    assert_eq!(card5.files[0].path, "src/fresh_wip.rs");
    assert_eq!(card5.files[0].status, "added");

    // 7. A person's own fix is the change that merges, not the worker's attempt before it.
    let card6 = link.diff(DiffTarget::Card("C00006"), None).unwrap();
    assert_eq!(card6.files.len(), 1);
    assert_eq!(card6.files[0].path, "src/fresh_wip.rs");

    // 8. Missing goal returns UnknownQuery without disconnecting the live link.
    assert_eq!(
        link.diff(DiffTarget::Goal("G999"), None),
        Err(LinkError::UnknownQuery)
    );
    assert!(link.snapshot().is_some());
}
