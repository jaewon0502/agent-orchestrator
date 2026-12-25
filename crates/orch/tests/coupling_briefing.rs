//! Coupling point 2 (PORTING.md S5b): the real TUI protocol driver
//! (`orch_tui::link::EngineLink<SocketClient>`) talks to the real Rust engine
//! (`HumanServer` + `EngineHandler` + `Board`) over a Unix domain socket for
//! schema 4 briefings (`Snapshot.unread_briefings`, `GoalRow.briefing_id`,
//! `todo.fyi` `briefing_unread:<id>`, `morning`/`away` banners, `ux_query("briefings")`,
//! `ux_query("briefing")`, and `briefing_mark_read`).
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

use orch_client::{SocketAccess, SocketClient};
use orch_contract::{
    ActionStatus, BriefStats, Briefing, BriefingScope, GuardKind, LessonCandidate, MessageKey,
    MessageRef, Milestone, PlaybookKind, ProofArtifact, ProofBundle, ProofKind, TodoKind, Urgency,
    VerifyShare,
};
use orch_engine::human::handler::{Board, Desk};
use orch_engine::human::server::{HumanServer, PeerContext, ServerOptions, Stopper};
use orch_engine::peercheck::{PeerLevel, PeerVerdict};
use orch_engine::uxview::EngineFacts;
use orch_store::v4::{self, BriefingRow};
use orch_tui::link::{EngineLink, LinkAccess, LinkError, Sync};

const NOW: f64 = 1_765_400_000.0;
const WAIT: Duration = Duration::from_secs(5);

type Screen = EngineLink<SocketClient>;

fn private_dir(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn plain_msg(key: MessageKey) -> MessageRef {
    MessageRef {
        key,
        args: BTreeMap::new(),
        text_args: BTreeMap::new(),
    }
}

fn goal_done_briefing() -> Briefing {
    Briefing {
        briefing_id: "B1".into(),
        scope: BriefingScope::GoalDone,
        goal_id: Some("G1".into()),
        period_from: NOW - 3_600.0,
        period_to: NOW - 600.0,
        stats: BriefStats {
            cards_done: 3,
            cards_total: 3,
            checks_passed: 3,
            merges: 3,
            holds_new: 0,
            duration_s: 3_000,
            limits: Vec::new(),
            api_usd_est: None,
            models: Vec::new(),
            check_counts: None,
            change_size: None,
            pairs: None,
        },
        outputs: Vec::new(),
        landing: None,
        undo_merge_id: None,
        items: Vec::new(),
        actions: Vec::new(),
        proof: Some(ProofBundle {
            bundle_id: "pb-1".into(),
            goal_id: "G1".into(),
            card_id: None,
            milestone: Milestone::M3,
            sha: "abcdef1234567890".into(),
            playbook: PlaybookKind::Feature,
            artifacts: vec![ProofArtifact {
                artifact_id: "pa-1".into(),
                proof_id: Some("p-1".into()),
                kind: ProofKind::CliTranscript,
                title: plain_msg(MessageKey::ViewProof),
                path: None,
                how: plain_msg(MessageKey::ViewProof),
                command: None,
                required: true,
                status: "pass".into(),
                flaky: false,
                sha: "abcdef1234567890".into(),
                file: None,
                excerpt: None,
                metric: None,
            }],
            unexercised_transitions: Vec::new(),
            created_at: NOW - 600.0,
        }),
        trusted_base: None,
        amendments: Vec::new(),
        one_way: Vec::new(),
        one_way_left_out: None,
        suites_left_out: None,
        lessons: vec![LessonCandidate {
            lesson_id: "N1".into(),
            source: "recurrence".into(),
            signature: "auth:clock-skew".into(),
            occurrences: 2,
            evidence: Vec::new(),
            guard_kind: GuardKind::Test,
            summary: plain_msg(MessageKey::ViewLesson),
            draft_card_ref: "draft:N1".into(),
            state: "suggested".into(),
        }],
        idle_rules: Vec::new(),
        verify_share: VerifyShare {
            target: 0.7,
            actual: Some(0.75),
        },
        requirements: None,
        judge_notes: None,
    }
}

fn morning_briefing() -> Briefing {
    Briefing {
        briefing_id: "B2".into(),
        scope: BriefingScope::Morning,
        goal_id: None,
        period_from: NOW - 28_800.0,
        period_to: NOW - 100.0,
        stats: BriefStats {
            cards_done: 5,
            cards_total: 5,
            checks_passed: 5,
            merges: 5,
            holds_new: 0,
            duration_s: 28_700,
            limits: Vec::new(),
            api_usd_est: None,
            models: Vec::new(),
            check_counts: None,
            change_size: None,
            pairs: None,
        },
        outputs: Vec::new(),
        landing: None,
        undo_merge_id: None,
        items: Vec::new(),
        actions: Vec::new(),
        proof: None,
        trusted_base: None,
        amendments: Vec::new(),
        one_way: Vec::new(),
        one_way_left_out: None,
        suites_left_out: None,
        lessons: Vec::new(),
        idle_rules: Vec::new(),
        verify_share: VerifyShare {
            target: 0.7,
            actual: None,
        },
        requirements: None,
        judge_notes: None,
    }
}

fn read_away_briefing() -> Briefing {
    Briefing {
        briefing_id: "B3".into(),
        scope: BriefingScope::Away,
        goal_id: None,
        period_from: NOW - 72_000.0,
        period_to: NOW - 40_000.0,
        stats: BriefStats {
            cards_done: 1,
            cards_total: 1,
            checks_passed: 1,
            merges: 1,
            holds_new: 0,
            duration_s: 32_000,
            limits: Vec::new(),
            api_usd_est: None,
            models: Vec::new(),
            check_counts: None,
            change_size: None,
            pairs: None,
        },
        outputs: Vec::new(),
        landing: None,
        undo_merge_id: None,
        items: Vec::new(),
        actions: Vec::new(),
        proof: None,
        trusted_base: None,
        amendments: Vec::new(),
        one_way: Vec::new(),
        one_way_left_out: None,
        suites_left_out: None,
        lessons: Vec::new(),
        idle_rules: Vec::new(),
        verify_share: VerifyShare {
            target: 0.7,
            actual: None,
        },
        requirements: None,
        judge_notes: None,
    }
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
        let id = RandomState::new().hash_one(());
        let root = Path::new("/tmp").join(format!("orch-cbrief-{id:016x}"));
        private_dir(&root);
        let root = root.canonicalize().unwrap();

        let socket = root.join("human.sock");
        let stop_file = root.join("stop-request");
        let (handler, desk) = Desk::pair_with(stop_file, || NOW, Board::new());

        let mut conn = orch_store::open(root.join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        let b1 = goal_done_briefing();
        let b2 = morning_briefing();
        let b3 = read_away_briefing();
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', '/tmp/demo', '/tmp/demo', 'main', ?)",
                [NOW - 10_000.0],
            )?;
            orch_store::work::insert_goal(
                tx,
                &orch_store::work::NewGoal {
                    id: "G1",
                    repo_id: "R1",
                    prompt: "add auth flow",
                    state: "done",
                    milestone: None,
                    allowed_effects: &[],
                    created_at: Some(NOW - 4_000.0),
                },
                NOW - 4_000.0,
            )?;
            // Insert oldest first, newest last: B3 (read) < B1 (unread goal_done) < B2 (unread morning).
            v4::insert_briefing(
                tx,
                &BriefingRow {
                    id: b3.briefing_id.clone(),
                    scope: b3.scope.as_str().to_owned(),
                    goal_id: b3.goal_id.clone(),
                    period_from: b3.period_from,
                    period_to: b3.period_to,
                    payload: serde_json::to_value(&b3).unwrap(),
                    read_at: Some(NOW - 39_000.0),
                    created_at: NOW - 40_000.0,
                },
            )?;
            v4::insert_briefing(
                tx,
                &BriefingRow {
                    id: b1.briefing_id.clone(),
                    scope: b1.scope.as_str().to_owned(),
                    goal_id: b1.goal_id.clone(),
                    period_from: b1.period_from,
                    period_to: b1.period_to,
                    payload: serde_json::to_value(&b1).unwrap(),
                    read_at: None,
                    created_at: NOW - 600.0,
                },
            )?;
            v4::insert_briefing(
                tx,
                &BriefingRow {
                    id: b2.briefing_id.clone(),
                    scope: b2.scope.as_str().to_owned(),
                    goal_id: b2.goal_id.clone(),
                    period_from: b2.period_from,
                    period_to: b2.period_to,
                    payload: serde_json::to_value(&b2).unwrap(),
                    read_at: None,
                    created_at: NOW - 100.0,
                },
            )?;
            Ok(())
        })
        .unwrap();

        let facts = EngineFacts::new("run-briefing", NOW);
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
            let mut step = 0.0_f64;
            while !stop_flag.load(Ordering::SeqCst) {
                if let Some(ticket) = desk.next(Duration::from_millis(10)) {
                    step += 0.1;
                    let t = NOW + step;
                    ticket.answer(|req| desk.board().answer(&mut conn, &facts, req, 0, t));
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

fn poll_until(link: &mut Screen, mut pred: impl FnMut(&Screen) -> bool) {
    let deadline = Instant::now() + WAIT;
    loop {
        if pred(link) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for snapshot update: {:?}",
            link.snapshot()
        );
        match link.poll() {
            Ok(Sync::Events(0)) => thread::sleep(Duration::from_millis(10)),
            Ok(_) => {}
            Err(e) => panic!("poll failed: {e:?}"),
        }
    }
}

#[test]
fn briefing_queries_and_mark_read_flow_between_tui_and_engine() {
    let engine = LiveEngine::start();
    let mut link = engine.connect();

    // Initial snapshot reflects both unread briefings: B1 in todo.fyi + goal row, both as
    // banners.
    let snap = link.snapshot().unwrap();
    assert_eq!(snap.unread_briefings, 2);
    assert_eq!(snap.goals.len(), 1);
    assert_eq!(snap.goals[0].goal_id, "G1");
    assert_eq!(snap.goals[0].briefing_id.as_deref(), Some("B1"));
    assert_eq!(snap.todo.fyi.len(), 1);
    let fyi = &snap.todo.fyi[0];
    assert_eq!(fyi.item_id, "briefing_unread:B1");
    assert_eq!(fyi.kind, TodoKind::BriefingUnread);
    assert_eq!(fyi.urgency, Urgency::Fyi);
    assert_eq!(fyi.actions[0].query.as_deref(), Some("briefing"));
    let banners = snap.banners.iter();
    let banners: Vec<_> = banners
        .map(|b| (b.banner_id.as_str(), b.kind.as_str()))
        .collect();
    let both = [("morning:B2", "morning"), ("briefing:B1", "briefing_ready")];
    assert_eq!(banners, both);

    // `briefings` returns newest-first and honors `limit`.
    let top2 = link.briefings(2).unwrap();
    let ids2: Vec<&str> = top2.iter().map(|b| b.briefing_id.as_str()).collect();
    assert_eq!(ids2, vec!["B2", "B1"]);

    let all = link.briefings(10).unwrap();
    let all_ids: Vec<&str> = all.iter().map(|b| b.briefing_id.as_str()).collect();
    assert_eq!(all_ids, vec!["B2", "B1", "B3"]);

    // `briefing` returns the full briefing including proof bundle and lessons.
    let b1 = link.briefing("B1").unwrap();
    assert_eq!(b1, goal_done_briefing());

    // Missing briefing returns UnknownQuery without disconnecting or losing the lease.
    assert_eq!(link.briefing("B999"), Err(LinkError::UnknownQuery));
    assert!(link.client_mut().has_lease());

    // Marking B1 read completes immediately (no modal), removes fyi item, keeps goal.briefing_id.
    let done = link.mark_briefing_read("read-b1".into(), &b1).unwrap();
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    assert!(link.challenge().is_none());
    poll_until(&mut link, |l| l.snapshot().unwrap().unread_briefings == 1);
    let snap = link.snapshot().unwrap();
    assert!(snap.todo.fyi.is_empty());
    assert_eq!(snap.goals[0].briefing_id.as_deref(), Some("B1"));
    assert_eq!(snap.banners.len(), 1);
    assert_eq!(snap.banners[0].banner_id, "morning:B2");

    // Second mark_read with a new request_id is idempotent.
    let again = link
        .mark_briefing_read("read-b1-again".into(), &b1)
        .unwrap();
    assert_eq!(again.status, ActionStatus::Done, "{again:?}");
    assert_eq!(link.snapshot().unwrap().unread_briefings, 1);

    // Marking B2 read clears the morning banner and drops unread_briefings to 0.
    let b2 = link.briefing("B2").unwrap();
    let done = link.mark_briefing_read("read-b2".into(), &b2).unwrap();
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    poll_until(&mut link, |l| l.snapshot().unwrap().unread_briefings == 0);
    let snap = link.snapshot().unwrap();
    assert!(snap.banners.is_empty());
    assert!(snap.todo.fyi.is_empty());
    assert_eq!(snap.goals[0].briefing_id.as_deref(), Some("B1"));
}
