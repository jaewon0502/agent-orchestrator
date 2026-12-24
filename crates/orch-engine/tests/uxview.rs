//! S5b 2-alpha α08: the `Snapshot` a screen reads, built from a schema 1 to 3 database
//! (DESIGN.md §27.3, §27.4, §26.4). The rules checked are DESIGN.md's and the Mock scenarios'
//! (`crates/orch-mock/tests/scenarios.rs`, rules D2 and D3).

use orch_contract::{
    ActionKind, CONTRACT_VERSION, CardState, EngineState, GoalPhase, HoldKind, LeaseState, Level,
    MessageKey, Scalar, Snapshot, TextOrigin, TodoItem, TodoKind, Urgency,
};
use orch_engine::control;
use orch_engine::human::wire;
use orch_engine::manager::logins::LOGIN_MISSING;
use orch_engine::uxview::{self, EngineFacts, RECENT_MERGED, SnapshotError, TodoVersions};
use orch_store::db::MIGRATIONS;
use orch_store::notices::{self, NewNotice};
use orch_store::{Connection, write};
use std::collections::BTreeMap;

use tempfile::TempDir;

#[path = "uxview/feed.rs"]
mod feed;

const NOW: f64 = 1_765_400_000.0;
const DAY: f64 = 86_400.0;

struct Db {
    _dir: TempDir,
    conn: Connection,
}

fn db() -> Db {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut conn = orch_store::open(dir.path().join("orch.db")).expect("open");
    orch_store::migrate(&mut conn).expect("migrate");
    conn.execute(
        "INSERT INTO repos(id, source_path, canonical_path, default_branch, created_at) \
         VALUES ('R00001', '/src', '/canonical', 'main', 1.0)",
        [],
    )
    .expect("repo");
    conn.execute(
        "INSERT INTO offerings(id, harness, route, model_alias, model, model_vendor, \
         limit_owner, updated_at) VALUES ('claude-opus', 'claude', 'subscription', 'opus', \
         'claude-opus', 'anthropic', 'claude', 1.0)",
        [],
    )
    .expect("offering");
    Db { _dir: dir, conn }
}

impl Db {
    fn goal(&self, id: &str, state: &str, prompt: &str) {
        self.conn
            .execute(
                "INSERT INTO goals(id, repo_id, prompt, state, allowed_effects, created_at, \
                 updated_at) VALUES (?, 'R00001', ?, ?, '[]', 10.0, 20.0)",
                (id, prompt, state),
            )
            .expect("goal");
    }

    fn lineage(&self, id: &str, strikes: i64, held: bool) {
        self.conn
            .execute(
                "INSERT INTO lineages(id, repo_id, owns_paths, test_ids, strikes, held, \
                 created_at, updated_at) VALUES (?, 'R00001', '[]', '[]', ?, ?, 1.0, 1.0)",
                (id, strikes, i64::from(held)),
            )
            .expect("lineage");
    }

    /// A card in its own lineage unless `lineage` names one.
    fn card(&self, id: &str, goal: &str, state: &str, hold_kind: Option<&str>, updated_at: f64) {
        let lineage = format!("L{}", &id[1..]);
        if self
            .conn
            .query_row(
                "SELECT 1 FROM lineages WHERE id = ?",
                [&lineage],
                |_| Ok(()),
            )
            .is_err()
        {
            self.lineage(&lineage, 0, false);
        }
        self.card_in(id, goal, &lineage, state, hold_kind, updated_at);
    }

    fn card_in(
        &self,
        id: &str,
        goal: &str,
        lineage: &str,
        state: &str,
        hold_kind: Option<&str>,
        updated_at: f64,
    ) {
        let slug = format!("slug-{}", id.to_lowercase());
        let spec =
            serde_json::json!({"slug": slug, "kind": "build", "title": format!("Title {id}")});
        self.conn
            .execute(
                "INSERT INTO cards(id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
                 acceptance_hashes, hold_kind, created_at, updated_at) \
                 VALUES (?, ?, 'R00001', ?, ?, 'build', ?, ?, '[]', ?, 1.0, ?)",
                (
                    id,
                    goal,
                    lineage,
                    slug,
                    spec.to_string(),
                    state,
                    hold_kind,
                    updated_at,
                ),
            )
            .expect("card");
    }

    fn attempt(&self, id: &str, card: &str, started_at: f64, ended_at: Option<f64>) {
        let lineage: String = self
            .conn
            .query_row("SELECT lineage_id FROM cards WHERE id = ?", [card], |r| {
                r.get(0)
            })
            .expect("card lineage");
        self.conn
            .execute(
                "INSERT INTO attempts(id, card_id, lineage_id, role, offering_id, host_id, \
                 base_sha, start_tree, started_at, ended_at) \
                 VALUES (?, ?, ?, 'build', 'claude-opus', 'local', 'b', 't', ?, ?)",
                (id, card, lineage, started_at, ended_at),
            )
            .expect("attempt");
    }

    fn merge(&self, id: &str, card: &str, merged_at: f64) {
        self.conn
            .execute(
                "INSERT INTO merges(id, repo_id, card_id, status, enqueued_at, updated_at, \
                 merged_at) VALUES (?, 'R00001', ?, 'merged', ?, ?, ?)",
                (id, card, merged_at, merged_at, merged_at),
            )
            .expect("merge");
    }

    fn strike(&self, lineage: &str, card: &str, at: f64) {
        self.conn
            .execute(
                "INSERT INTO lineage_strikes(lineage_id, card_id, created_at) VALUES (?, ?, ?)",
                (lineage, card, at),
            )
            .expect("strike");
    }

    fn stop(&mut self, scope: &str, target: Option<&str>, at: f64) {
        let tx = self.conn.transaction().expect("begin");
        control::stop(&tx, scope, target, 0, at).expect("stop");
        tx.commit().expect("commit");
    }

    fn clear_stops(&self, at: f64) {
        self.conn
            .execute(
                "UPDATE stops SET cleared_at = ? WHERE cleared_at IS NULL",
                [at],
            )
            .expect("clear stops");
    }

    fn pause(&mut self, at: f64) {
        let tx = self.conn.transaction().expect("begin");
        control::pause(&tx, at).expect("pause");
        tx.commit().expect("commit");
    }

    fn notice(&mut self, kind: &str, level: &str, at: f64) {
        write(&mut self.conn, |tx| {
            notices::set(
                tx,
                &NewNotice {
                    key: kind,
                    kind,
                    level,
                    target_id: None,
                    text_ko: "Found 1 inherited instruction file.",
                    op: None,
                    args: None,
                },
                at,
            )
        })
        .expect("notice");
    }

    /// An event of `kind` about `card`, listing `cards` as a lineage hold or a release does.
    fn event(&self, kind: &str, card: &str, cards: &[&str], at: f64) {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .expect("events");
        self.conn
            .execute(
                "INSERT INTO events(n, id, ts, kind, level, subject_ids, payload) \
                 VALUES (?1, 'E' || ?1, ?2, ?3, 'info', ?4, ?5)",
                (
                    n + 1,
                    at,
                    kind,
                    serde_json::json!({"card": card}).to_string(),
                    serde_json::json!({"cards": cards}).to_string(),
                ),
            )
            .expect("event");
    }

    fn snap(&self, facts: &EngineFacts, versions: &mut TodoVersions) -> Snapshot {
        let st = uxview::snapshot(&self.conn, facts, NOW, versions).expect("snapshot");
        assert_could_send(&st);
        st
    }
}

fn facts() -> EngineFacts {
    let mut f = EngineFacts::new("run-1", NOW - 600.0);
    f.seq = 7;
    f.lease = LeaseState::Held;
    f
}

fn ids(items: &[TodoItem]) -> Vec<&str> {
    items.iter().map(|i| i.item_id.as_str()).collect()
}

fn item<'a>(st: &'a Snapshot, id: &str) -> &'a TodoItem {
    st.todo
        .decide_now
        .iter()
        .find(|i| i.item_id == id)
        .unwrap_or_else(|| panic!("{id} in {:?}", ids(&st.todo.decide_now)))
}

/// What every snapshot this version builds holds to: it encodes and decodes to itself; the
/// counters agree with the card rows and the board (Mock D2); every target, goal and lineage
/// named exists; every title and label sends the arguments its key takes; and the board is
/// ordered higher level first, then older (§26.4).
#[track_caller]
fn assert_could_send(st: &Snapshot) {
    let text = serde_json::to_string(st).expect("encodes");
    let back: Snapshot = serde_json::from_str(&text).expect("decodes");
    assert_eq!(&back, st, "round trip");
    let line = wire::ok_line("s", serde_json::to_value(st).expect("value"))
        .expect("snapshot fits inside wire::ok_line limit");
    assert!(line.len() <= wire::MAX_MESSAGE_BYTES);
    assert_eq!(st.contract_version, CONTRACT_VERSION);
    let count = |states: &[CardState]| {
        i64::try_from(
            st.cards
                .iter()
                .filter(|c| states.contains(&c.state))
                .count(),
        )
        .unwrap()
    };
    let c = &st.counters;
    assert_eq!(
        (c.running, c.judging, c.merge_queue, c.held, c.waiting_human),
        (
            count(&[CardState::Running]),
            count(&[CardState::Judging]),
            count(&[CardState::Queued, CardState::Merging]),
            count(&[CardState::Held]),
            i64::try_from(st.todo.decide_now.len()).unwrap()
        ),
        "counters"
    );
    for c in &st.cards {
        assert!(
            st.goals.iter().any(|g| g.goal_id == c.goal_id),
            "{}",
            c.card_id
        );
        assert!(
            c.attempt_id.is_none() || c.state == CardState::Running,
            "{}",
            c.card_id
        );
        assert_eq!(c.attempt_id.is_some(), c.route.is_some(), "{}", c.card_id);
        assert_eq!(
            c.hold.is_some(),
            c.state == CardState::Held,
            "{}",
            c.card_id
        );
        assert!(
            c.title.tainted() && c.lineage_name.tainted(),
            "{}",
            c.card_id
        );
    }
    // Only a goal with a first demo or a briefing has rows here in these tests.
    let made = |i: &TodoItem| match i.kind {
        TodoKind::M1Preview => st.goals.iter().any(|g| g.preview_ready),
        TodoKind::BriefingUnread | TodoKind::LandingPending => {
            st.goals.iter().any(|g| g.briefing_id.is_some())
        }
        TodoKind::OfferingOff => i.route_off.is_some(),
        _ => false,
    };
    assert!(st.todo.fyi.iter().all(made), "{:?}", st.todo.fyi);
    let rank = |l: Level| match l {
        Level::High => 0,
        Level::Warn => 1,
        _ => 2,
    };
    for pair in st.todo.decide_now.windows(2) {
        let key = |i: &TodoItem| (rank(i.level), i.created_at);
        assert!(
            key(&pair[0]) <= key(&pair[1]),
            "{} {}",
            pair[0].item_id,
            pair[1].item_id
        );
    }
    for i in &st.todo.fyi {
        assert_eq!(i.urgency, Urgency::Fyi, "{}", i.item_id);
    }
    for i in &st.todo.decide_now {
        assert_eq!(i.urgency, Urgency::DecideNow, "{}", i.item_id);
    }
    for i in st.todo.decide_now.iter().chain(&st.todo.fyi) {
        assert!(i.version >= 1, "{}", i.item_id);
        assert!(i.item_id.starts_with(i.kind.as_str()), "{}", i.item_id);
        assert_eq!(names(&i.title.args), i.title.key.args(), "{}", i.item_id);
        assert_eq!(
            names(&i.title.text_args),
            i.title.key.text_args(),
            "{}",
            i.item_id
        );
        for a in &i.actions {
            assert_eq!(names(&a.label.args), a.label.key.args(), "{}", i.item_id);
            assert!(!a.human_only || a.needs_confirm, "{}", i.item_id);
        }
        if let Some(t) = &i.target {
            assert!(
                st.cards.iter().any(|c| c.card_id == t.id())
                    || st.goals.iter().any(|g| {
                        g.goal_id == t.id() || g.briefing_id.as_deref() == Some(t.id())
                    }),
                "{}",
                i.item_id
            );
        }
    }
}

fn names<V>(m: &BTreeMap<String, V>) -> Vec<&str> {
    m.keys().map(String::as_str).collect()
}

#[test]
fn an_empty_database_gives_an_engine_with_nothing_to_show() {
    let db = db();
    let st = db.snap(&facts(), &mut TodoVersions::new());
    assert_eq!((st.run_id.as_str(), st.seq, st.at), ("run-1", 7, NOW));
    assert_eq!(st.engine.state, EngineState::Running);
    assert_eq!(st.engine.paused_reason, None);
    assert_eq!(st.engine.started_at, Some(NOW - 600.0));
    assert!(st.engine.stops.is_empty() && st.goals.is_empty() && st.cards.is_empty());
    assert!(st.todo.decide_now.is_empty());
    let c = &st.counters;
    assert_eq!(
        (c.merged_today, c.running, c.judging, c.merge_queue, c.held),
        (0, 0, 0, 0, 0)
    );
    assert_eq!(st.orchestration.verify_share.target, 0.7);
    assert_eq!(st.orchestration.verify_share.actual, None);
}

#[test]
fn every_stop_and_the_pause_have_their_resume_row_and_only_the_full_stops_is_human_only() {
    let mut db = db();
    db.goal("G00001", "active", "Build the login page\nwith a form");
    db.card("C00001", "G00001", "running", None, 50.0);
    db.card("C00002", "G00001", "waiting", None, 50.0);
    db.stop("card", Some("C00002"), NOW - 300.0);
    db.stop("offering", Some("claude-opus"), NOW - 200.0);
    let mut versions = TodoVersions::new();

    let st = db.snap(&facts(), &mut versions);
    assert_eq!(
        st.engine.state,
        EngineState::Running,
        "a scoped stop pauses nothing"
    );
    assert_eq!(st.engine.paused_reason, None);
    assert_eq!(
        ids(&st.todo.decide_now),
        ["resume_scope:C00002", "resume_scope:claude-opus"]
    );
    let card = item(&st, "resume_scope:C00002");
    assert_eq!(card.target.as_ref().map(|t| t.id()), Some("C00002"));
    assert_eq!((card.level, card.created_at), (Level::Warn, NOW - 300.0));
    let [resume] = card.actions.as_slice() else {
        panic!("{:?}", card.actions)
    };
    assert_eq!(resume.action, Some(ActionKind::Resume));
    assert_eq!(
        (resume.key.as_str(), resume.human_only, resume.needs_confirm),
        ("enter", false, false)
    );
    assert_eq!(resume.label.key, MessageKey::ActionResumeLabel);
    assert_eq!(item(&st, "resume_scope:claude-opus").target, None);
    let stops: Vec<(&str, Vec<String>)> = st
        .engine
        .stops
        .iter()
        .map(|s| (s.scope.as_str(), s.targets.clone()))
        .collect();
    assert_eq!(
        stops,
        [
            ("card", vec!["C00002".to_owned()]),
            ("offering", vec!["claude-opus".to_owned()])
        ]
    );

    db.pause(NOW - 100.0);
    let st = db.snap(&facts(), &mut versions);
    assert_eq!(st.engine.state, EngineState::Paused);
    assert_eq!(st.engine.paused_reason.as_deref(), Some("human"));
    let pause = item(&st, "resume_pause:all");
    assert_eq!(
        (
            pause.kind,
            pause.level,
            pause.target.is_none(),
            pause.created_at
        ),
        (TodoKind::ResumePause, Level::Warn, true, NOW - 100.0)
    );
    assert!(!pause.actions[0].needs_confirm);

    db.stop("all", None, NOW - 50.0);
    let st = db.snap(&facts(), &mut versions);
    assert_eq!(
        ids(&st.todo.decide_now),
        [
            "resume_all:all",
            "resume_scope:C00002",
            "resume_scope:claude-opus"
        ],
        "a full stop and a pause are one row"
    );
    let full = item(&st, "resume_all:all");
    assert_eq!(
        (full.level, full.title.key),
        (Level::High, MessageKey::TodoResumeAllTitle)
    );
    assert!(full.actions[0].human_only && full.actions[0].needs_confirm);
    assert_eq!(st.engine.paused_reason.as_deref(), Some("human"));
}

#[test]
fn a_full_stop_alone_pauses_for_the_person_and_a_lost_lease_for_itself() {
    let mut db = db();
    db.stop("all", None, NOW - 50.0);
    let st = db.snap(&facts(), &mut TodoVersions::new());
    assert_eq!(
        (st.engine.state, st.engine.paused_reason.as_deref()),
        (EngineState::Paused, Some("human"))
    );
    assert_eq!(ids(&st.todo.decide_now), ["resume_all:all"]);

    let db = self::db();
    let mut lost = facts();
    lost.lease = LeaseState::Lost;
    let st = db.snap(&lost, &mut TodoVersions::new());
    assert_eq!(
        (
            st.engine.state,
            st.engine.paused_reason.as_deref(),
            st.engine.lease
        ),
        (EngineState::Paused, Some("lease_lost"), LeaseState::Lost)
    );
    assert!(
        st.todo.decide_now.is_empty(),
        "the recovery banner answers a lost lease"
    );

    let mut db = db;
    db.stop("all", None, NOW - 50.0);
    let mut starting = facts();
    starting.state = EngineState::Starting;
    let st = db.snap(&starting, &mut TodoVersions::new());
    assert_eq!(ids(&st.todo.decide_now), ["resume_all:all"]);
    assert_eq!(
        (st.engine.state, st.engine.paused_reason),
        (EngineState::Starting, None)
    );
}

#[test]
fn a_lineage_held_after_three_failures_has_one_row_on_the_card_that_failed_third() {
    let db = db();
    db.goal("G00001", "active", "Map markers");
    db.lineage("L00001", 3, true);
    db.card_in("C00001", "G00001", "L00001", "held", Some("strikes"), 90.0);
    db.card_in("C00002", "G00001", "L00001", "held", Some("strikes"), 90.0);
    db.card_in("C00003", "G00001", "L00001", "held", Some("strikes"), 90.0);
    // The first two failures were other cards'; the third, C00002's, held the lineage.
    for (card, at) in [("C00001", 70.0), ("C00003", 80.0), ("C00002", 90.0)] {
        db.strike("L00001", card, at);
    }
    db.card("C00004", "G00001", "held", Some("blocked"), 95.0);
    db.card("C00005", "G00001", "held", Some("card_problem"), 96.0);
    db.lineage("L00006", 3, true);
    db.card_in("C00006", "G00001", "L00006", "held", None, 97.0);

    let st = db.snap(&facts(), &mut TodoVersions::new());
    assert_eq!(
        ids(&st.todo.decide_now),
        ["unhold:C00002", "unhold:C00004", "unhold:C00006"],
        "one row per three-strike lineage and per blocked card; none for a card problem"
    );
    let strikes = item(&st, "unhold:C00002");
    assert_eq!(strikes.title.key, MessageKey::TodoUnholdTitle);
    assert_eq!(
        strikes.title.args.get("strikes"),
        Some(&Scalar::Int(3)),
        "{:?}",
        strikes.title
    );
    assert_eq!(
        strikes.title.args.get("lineage_id"),
        Some(&Scalar::Str("L00001".to_owned()))
    );
    let lineage = &strikes.title.text_args["lineage"];
    assert_eq!(
        (lineage.text(), lineage.origin()),
        ("slug-c00002", TextOrigin::Model)
    );
    assert_eq!((strikes.level, strikes.created_at), (Level::High, 90.0));
    let [diagnosis] = strikes.actions.as_slice() else {
        panic!("{:?}", strikes.actions)
    };
    assert_eq!(
        (
            diagnosis.query.as_deref(),
            diagnosis.key.as_str(),
            diagnosis.needs_confirm
        ),
        (Some("diagnosis"), "enter", false)
    );
    assert_eq!(diagnosis.label.key, MessageKey::ViewDiagnosis);

    let blocked = item(&st, "unhold:C00004");
    assert_eq!(blocked.title.key, MessageKey::TodoUnholdBlockedTitle);
    assert!(!blocked.title.args.contains_key("strikes"));

    let holds: Vec<(&str, HoldKind, i64)> = st
        .cards
        .iter()
        .map(|c| {
            let h = c.hold.as_ref().expect("held");
            (c.card_id.as_str(), h.hold_kind, h.strikes)
        })
        .collect();
    assert_eq!(
        holds,
        [
            ("C00001", HoldKind::Strikes, 3),
            ("C00002", HoldKind::Strikes, 3),
            ("C00003", HoldKind::Strikes, 3),
            ("C00004", HoldKind::Blocked, 0),
            ("C00005", HoldKind::CardProblem, 0),
            ("C00006", HoldKind::Strikes, 3),
        ],
        "a hold from before schema 3 named its kind is a strike hold in a held lineage"
    );
    assert_eq!(st.counters.held, 6);
}

#[test]
fn counters_goals_and_cards_follow_the_database() {
    let db = db();
    db.goal("G00001", "active", "Running goal");
    db.goal("G00002", "needs_cards", "Waiting for a card file");
    db.goal("G00003", "done", "Done goal, merged lately");
    db.goal("G00004", "done", "Done goal, merged long ago");
    db.goal("G00005", "cancelled", "Cancelled goal");
    db.card("C00001", "G00001", "running", None, 100.0);
    db.attempt("A00001", "C00001", NOW - 125.5, None);
    db.card("C00002", "G00001", "checking", None, 100.0);
    db.attempt("A00002", "C00002", NOW - 900.0, Some(NOW - 60.0));
    db.card("C00003", "G00001", "judging", None, 100.0);
    db.card("C00004", "G00001", "queued", None, 100.0);
    db.card("C00005", "G00001", "merging", None, 100.0);
    db.card("C00006", "G00001", "cancelled", None, 100.0);
    // Stopped while its worker is still being ended: the card shows no attempt.
    db.card("C00007", "G00001", "stopped", None, 100.0);
    db.attempt("A00003", "C00007", NOW - 30.0, None);
    // Old merges first (G00004), then the newer ones of G00003.
    let total = RECENT_MERGED + 2;
    for n in 0..total {
        let id = format!("C{:05}", 100 + n);
        let goal = if n < 2 { "G00004" } else { "G00003" };
        #[allow(clippy::cast_precision_loss)]
        db.card(&id, goal, "merged", None, 1_000.0 + n as f64);
    }
    db.merge("M00001", "C00121", NOW);
    db.merge("M00002", "C00120", NOW - 3.0 * DAY);

    let st = db.snap(&facts(), &mut TodoVersions::new());
    let c = &st.counters;
    assert_eq!(
        (c.running, c.judging, c.merge_queue, c.held, c.merged_today),
        (1, 1, 2, 0, 1)
    );
    let goals: Vec<(&str, GoalPhase, i64, i64)> = st
        .goals
        .iter()
        .map(|g| (g.goal_id.as_str(), g.phase, g.cards_total, g.cards_merged))
        .collect();
    assert_eq!(
        goals,
        [
            ("G00001", GoalPhase::Running, 7, 0),
            ("G00002", GoalPhase::Planning, 0, 0),
            ("G00003", GoalPhase::Done, 20, 20),
            ("G00004", GoalPhase::Done, 2, 2),
            ("G00005", GoalPhase::Cancelled, 0, 0),
        ],
        "every goal, also one whose cards all left the snapshot"
    );
    assert_eq!(st.goals[0].title.text(), "Running goal");
    assert_eq!(st.goals[0].title.origin(), TextOrigin::Human);

    let shown: Vec<&str> = st.cards.iter().map(|c| c.card_id.as_str()).collect();
    assert_eq!(
        shown.len(),
        6 + RECENT_MERGED,
        "no cancelled card, the last merged ones"
    );
    assert!(!shown.contains(&"C00006") && !shown.contains(&"C00100") && !shown.contains(&"C00101"));
    assert!(shown.contains(&"C00102") && shown.contains(&"C00121"));
    let running = &st.cards[0];
    assert_eq!(
        (
            running.attempt_id.as_deref(),
            running.route.as_deref(),
            running.place.as_deref(),
            running.elapsed_s
        ),
        (
            Some("A00001"),
            Some("claude-opus"),
            Some("local"),
            Some(125)
        )
    );
    assert_eq!(running.title.text(), "Title C00001");
    assert_eq!(running.lineage_name.text(), "slug-c00001");
    let checking = &st.cards[1];
    assert_eq!(
        (checking.state, checking.attempt_id.as_ref()),
        (CardState::Checking, None)
    );
    let stopped = st
        .cards
        .iter()
        .find(|c| c.card_id == "C00007")
        .expect("stopped card");
    assert_eq!(
        (
            stopped.state,
            stopped.attempt_id.as_ref(),
            stopped.elapsed_s
        ),
        (CardState::Stopped, None, None)
    );
}

#[test]
fn a_row_keeps_its_version_until_what_it_says_changes() {
    let mut db = db();
    db.goal("G00001", "active", "Goal");
    db.card("C00001", "G00001", "waiting", None, 50.0);
    db.stop("card", Some("C00001"), NOW - 300.0);
    db.notice("state_root_instructions", "warn", NOW - 400.0);
    let mut versions = TodoVersions::new();
    let version = |st: &Snapshot, id: &str| item(st, id).version;

    let first = db.snap(&facts(), &mut versions);
    let again = db.snap(&facts(), &mut versions);
    assert_eq!(first.todo, again.todo);
    assert_eq!(version(&again, "resume_scope:C00001"), 1);

    db.clear_stops(NOW - 200.0);
    let gone = db.snap(&facts(), &mut versions);
    assert!(
        gone.todo
            .decide_now
            .iter()
            .all(|i| i.kind != TodoKind::ResumeScope)
    );
    db.stop("card", Some("C00001"), NOW - 100.0);
    let back = db.snap(&facts(), &mut versions);
    assert_eq!(
        version(&back, "resume_scope:C00001"),
        2,
        "a new stop is new content"
    );
    assert_eq!(version(&back, "state_root_instructions"), 1);

    let mut fresh = TodoVersions::new();
    assert_eq!(
        version(&db.snap(&facts(), &mut fresh), "resume_scope:C00001"),
        1
    );

    db.clear_stops(NOW - 90.0);
    db.snap(&facts(), &mut versions);
    db.conn
        .execute(
            "UPDATE stops SET cleared_at = NULL WHERE created_at = ?",
            [NOW - 100.0],
        )
        .expect("restore");
    let same = db.snap(&facts(), &mut versions);
    assert_eq!(
        version(&same, "resume_scope:C00001"),
        2,
        "a row that comes back unchanged keeps its version"
    );
}

#[test]
fn the_state_root_notice_is_a_row_and_the_source_notices_wait_for_landing() {
    let mut db = db();
    db.notice("state_root_instructions", "warn", NOW - 400.0);
    db.notice("result_fetch", "info", NOW - 300.0);
    let st = db.snap(&facts(), &mut TodoVersions::new());
    assert_eq!(ids(&st.todo.decide_now), ["state_root_instructions"]);
    let row = &st.todo.decide_now[0];
    assert_eq!(
        (row.kind, row.level, row.created_at, row.detail.is_none()),
        (
            TodoKind::StateRootInstructions,
            Level::Warn,
            NOW - 400.0,
            true
        )
    );
    assert_eq!(row.title.key, MessageKey::TodoStateRootInstructionsTitle);
    // A notice of an older manager does not say which files it found.
    assert!(row.actions.is_empty());

    let args = serde_json::json!({"files": ["/home/a b/CLAUDE.md", "/home/AGENTS.md"]});
    db.conn
        .execute(
            "UPDATE notices SET args = ? WHERE key = 'state_root_instructions'",
            [args.to_string()],
        )
        .expect("args");
    let st = db.snap(&facts(), &mut TodoVersions::new());
    let [show] = &st.todo.decide_now[0].actions[..] else {
        panic!("{:?}", st.todo.decide_now[0].actions)
    };
    assert_eq!(show.key, "enter");
    assert_eq!(
        show.copy().map(|c| c.display.as_str()),
        Some("ls -ld '/home/a b/CLAUDE.md' /home/AGENTS.md")
    );
}

/// §26.4: `Enter` on missing background jobs registers them, after a person confirms.
#[test]
fn missing_background_jobs_are_a_row_that_registers_them() {
    let mut db = db();
    db.notice("daemon_missing", "high", NOW - 400.0);
    let st = db.snap(&facts(), &mut TodoVersions::new());
    let row = &st.todo.decide_now[0];
    assert_eq!(
        (row.kind, row.level),
        (TodoKind::DaemonMissing, Level::High)
    );
    let [enter] = row.actions.as_slice() else {
        panic!("{:?}", row.actions);
    };
    assert_eq!(enter.action, Some(ActionKind::SettingsPromote));
    assert!(enter.human_only && enter.key == "enter");
    assert_eq!(enter.params[0].name, "step");
    assert_eq!(enter.params[0].choices[0].value, "daemon");
}

/// §26.4: what became of a CLI and of the model it serves is for information, but a CLI without
/// a copy that runs is not. Each names the versions or models and opens its page.
#[test]
fn news_of_a_cli_and_its_model_opens_the_page_it_is_about() {
    let mut db = db();
    for (kind, level) in [
        ("cli_followed", "info"),
        ("cli_refused", "warn"),
        ("model_plan_changed", "warn"),
        ("cli_stopped", "high"),
    ] {
        db.notice(kind, level, NOW - 400.0);
    }
    let st = uxview::snapshot(&db.conn, &facts(), NOW, &mut TodoVersions::new()).unwrap();
    let opens = |rows: &[TodoItem]| -> Vec<(TodoKind, Option<String>)> {
        for row in rows {
            assert!(row.detail.is_some(), "{:?}", row.kind);
        }
        rows.iter()
            .map(|r| (r.kind, r.actions[0].query.clone()))
            .collect()
    };
    let detect = Some("detect".to_owned());
    assert_eq!(
        opens(&st.todo.decide_now),
        [(TodoKind::CliStopped, detect.clone())]
    );
    assert_eq!(
        opens(&st.todo.fyi),
        [
            (TodoKind::CliRefused, detect.clone()),
            (TodoKind::ModelPlanChanged, Some("orchestration".to_owned())),
            (TodoKind::CliFollowed, detect),
        ]
    );
}

#[test]
fn a_card_or_goal_this_program_cannot_read_is_left_out_of_rows_and_counts() {
    let mut db = db();
    db.goal("G00001", "active", "Goal");
    db.goal("G00002", "someday", "A newer program's goal");
    db.card("C00001", "G00001", "running", None, 50.0);
    db.card("C00002", "G00001", "teleporting", None, 50.0);
    db.card("C00003", "G00002", "running", None, 50.0);
    db.card("C00004", "G00002", "held", Some("blocked"), 50.0);
    db.card("C00005", "G00001", "cancelled", None, 50.0);
    db.stop("card", Some("C00003"), NOW - 30.0);
    db.stop("card", Some("C00005"), NOW - 20.0);
    let st = db.snap(&facts(), &mut TodoVersions::new());
    let shown: Vec<&str> = st.cards.iter().map(|c| c.card_id.as_str()).collect();
    assert_eq!(shown, ["C00001"]);
    assert_eq!(
        st.goals.len(),
        1,
        "not the goal in a state this program does not know"
    );
    assert_eq!(
        st.goals[0].cards_total, 2,
        "the cancelled card is the goal's too"
    );
    assert_eq!((st.counters.running, st.counters.held), (1, 0));
    assert_eq!(
        ids(&st.todo.decide_now),
        ["resume_scope:C00003", "resume_scope:C00005"],
        "no row for a hold the snapshot does not show"
    );
    assert!(
        st.todo.decide_now.iter().all(|i| i.target.is_none()),
        "a stop on a card not shown is named by engine.stops alone"
    );
}

#[test]
fn a_stop_stored_twice_is_one_row_from_its_first_time() {
    let db = db();
    db.goal("G00001", "active", "Goal");
    db.card("C00001", "G00001", "waiting", None, 50.0);
    // `control::stop` reuses an open stop; an older program may have written a second.
    for at in [NOW - 300.0, NOW - 100.0] {
        db.conn
            .execute(
                "INSERT INTO stops(scope, target, created_at) VALUES ('card', 'C00001', ?)",
                [at],
            )
            .expect("stop row");
    }
    let st = db.snap(&facts(), &mut TodoVersions::new());
    assert_eq!(ids(&st.todo.decide_now), ["resume_scope:C00001"]);
    assert_eq!(st.todo.decide_now[0].created_at, NOW - 300.0);
    assert_eq!(st.engine.stops.len(), 2, "the engine lists what is stored");
}

#[test]
fn many_done_goals_with_long_titles_fit_inside_ok_line_wire_limit() {
    let db = db();
    let long_title = "가".repeat(2_000);
    for i in 1..=44 {
        db.goal(&format!("G{i:05}"), "done", &long_title);
    }
    db.goal("G00045", "done", "Short title");

    let st = db.snap(
        &EngineFacts::new("run-1", NOW - 600.0),
        &mut TodoVersions::new(),
    );
    assert_eq!(st.goals.len(), 45, "every goal id is kept");
    for i in 1..=44 {
        let g = &st.goals[i - 1];
        assert_eq!(g.goal_id, format!("G{i:05}"));
        assert!(g.title.truncated(), "long goal title marks truncated");
        assert!(
            !g.title.text().is_empty() && g.title.text().len() < long_title.len(),
            "long goal title is shortened while keeping prefix"
        );
        assert!(long_title.starts_with(g.title.text()));
    }
    let short = &st.goals[44];
    assert_eq!(short.goal_id, "G00045");
    assert_eq!(short.title.text(), "Short title");
    assert!(!short.title.truncated(), "short goal title stays intact");

    let max_id = "a".repeat(64);
    let line = wire::ok_line(&max_id, serde_json::to_value(&st).expect("value"))
        .expect("fits inside ok_line even with a max-length request id");
    assert!(line.len() <= wire::MAX_MESSAGE_BYTES);
}

#[test]
fn pre_v3_databases_with_held_cards_read_without_lineage_strikes() {
    for version in [1usize, 2usize] {
        let dir = tempfile::tempdir().expect("tempdir");
        let conn = orch_store::open(dir.path().join("orch.db")).expect("open");
        for (idx, sql) in MIGRATIONS.iter().take(version).enumerate() {
            conn.execute_batch(sql).expect("apply migration");
            conn.pragma_update(None, "user_version", (idx + 1) as u32)
                .expect("user_version");
        }
        conn.execute(
            "INSERT INTO repos(id, source_path, canonical_path, default_branch, created_at) \
             VALUES ('R00001', '/src', '/canonical', 'main', 1.0)",
            [],
        )
        .expect("repo");
        conn.execute(
            "INSERT INTO goals(id, repo_id, prompt, state, allowed_effects, created_at, \
             updated_at) VALUES ('G00001', 'R00001', 'Legacy goal', 'active', '[]', 10.0, 20.0)",
            [],
        )
        .expect("goal");
        conn.execute(
            "INSERT INTO lineages(id, repo_id, owns_paths, test_ids, strikes, held, \
             created_at, updated_at) VALUES ('L00001', 'R00001', '[]', '[]', 3, 1, 1.0, 1.0)",
            [],
        )
        .expect("lineage");
        let spec = serde_json::json!({"slug": "slug-c1", "kind": "build", "title": "Held card"});
        conn.execute(
            "INSERT INTO cards(id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
             acceptance_hashes, created_at, updated_at) \
             VALUES ('C00001', 'G00001', 'R00001', 'L00001', 'slug-c1', 'build', ?, 'held', \
             '[]', 1.0, 50.0)",
            [spec.to_string()],
        )
        .expect("card");

        let st = uxview::snapshot(&conn, &facts(), NOW, &mut TodoVersions::new())
            .unwrap_or_else(|e| panic!("V{version} snapshot failed: {e}"));
        assert_could_send(&st);
        assert_eq!(st.cards.len(), 1);
        let hold = st.cards[0].hold.as_ref().expect("hold brief");
        assert_eq!(hold.hold_kind, HoldKind::Strikes);
        assert_eq!(hold.strikes, 3);
        assert_eq!(ids(&st.todo.decide_now), ["unhold:C00001"]);
    }
}

#[test]
fn unreadable_goal_merged_card_does_not_displace_recent_merged_window() {
    let db = db();
    db.goal("G00001", "done", "Readable goal");
    db.goal("G00002", "someday", "Newer program goal");
    for i in 0..RECENT_MERGED {
        db.card(
            &format!("C{:05}", i + 1),
            "G00001",
            "merged",
            None,
            100.0 + i as f64,
        );
    }
    db.card("C00099", "G00002", "merged", None, 500.0);

    let st = db.snap(&facts(), &mut TodoVersions::new());
    let shown: Vec<&str> = st.cards.iter().map(|c| c.card_id.as_str()).collect();
    assert_eq!(shown.len(), RECENT_MERGED);
    assert!(shown.contains(&"C00001"));
    assert!(shown.contains(&"C00020"));
    assert!(!shown.contains(&"C00099"));
}

#[test]
fn todo_version_bumps_when_wire_limit_truncates_item_text_and_stays_stable_on_reread() {
    let db = db();
    db.goal("G00001", "active", "Active goal");
    db.lineage("L00001", 3, true);
    db.card_in("C00001", "G00001", "L00001", "held", Some("strikes"), 50.0);
    let mut versions = TodoVersions::new();
    let f = EngineFacts::new("run-1", NOW - 600.0);

    let first = db.snap(&f, &mut versions);
    let before_row = item(&first, "unhold:C00001");
    assert_eq!(before_row.version, 1);
    assert_eq!(before_row.title.text_args["lineage"].text(), "slug-c00001");
    assert!(!before_row.title.text_args["lineage"].truncated());

    // Adding 599 done goals with 100-byte titles pushes the snapshot over the wire limit,
    // forcing `unhold:C00001`'s lineage text to shrink while keeping the snapshot sendable.
    let pad = "x".repeat(100);
    for i in 2..=600 {
        db.goal(&format!("G{i:05}"), "done", &pad);
    }
    let second = db.snap(&f, &mut versions);
    let after_row = item(&second, "unhold:C00001");
    assert!(
        after_row.title.text_args["lineage"].truncated(),
        "lineage text was trimmed to fit the wire limit"
    );
    assert!(after_row.title.text_args["lineage"].text().len() < "slug-c00001".len());
    assert_eq!(
        after_row.version, 2,
        "version advances when final wire-ready row content changes"
    );

    // Re-reading the exact same database keeps the version at 2.
    let third = db.snap(&f, &mut versions);
    assert_eq!(item(&third, "unhold:C00001").version, 2);
    assert_eq!(second.todo, third.todo);
}

#[test]
fn snapshot_returns_too_large_without_advancing_todo_versions_when_even_empty_texts_exceed_limit() {
    // 607 unfinished goals alone cannot fit in 256 KiB even with every DisplayText emptied.
    let db_bare = db();
    for i in 1..=607 {
        db_bare.goal(&format!("G{i:05}"), "active", "ok");
    }
    let mut bare_versions = TodoVersions::new();
    let f = EngineFacts::new("run-1", NOW - 600.0);
    let err = uxview::snapshot(&db_bare.conn, &f, NOW, &mut bare_versions)
        .expect_err("607 goals exceed MAX_MESSAGE_BYTES even with empty titles");
    assert!(matches!(err, SnapshotError::TooLarge { .. }), "{err:?}");
    assert_eq!(bare_versions, TodoVersions::new());

    // A failed build also leaves existing TodoVersions completely untouched.
    let db = db();
    db.goal("G00001", "active", "Active goal");
    db.lineage("L00001", 3, true);
    db.card_in("C00001", "G00001", "L00001", "held", Some("strikes"), 50.0);
    let mut versions = TodoVersions::new();
    let initial = db.snap(&f, &mut versions);
    assert_eq!(item(&initial, "unhold:C00001").version, 1);
    let saved_versions = versions.clone();

    for i in 2..=608 {
        db.goal(&format!("G{i:05}"), "active", "ok");
    }
    let err = uxview::snapshot(&db.conn, &f, NOW, &mut versions)
        .expect_err("oversized snapshot must fail explicitly");
    assert!(matches!(err, SnapshotError::TooLarge { .. }), "{err:?}");
    assert_eq!(
        versions, saved_versions,
        "failed snapshot must not advance TodoVersions"
    );

    // Once the extra goals are gone, the original row still has version 1.
    db.conn
        .execute("DELETE FROM goals WHERE id != 'G00001'", [])
        .expect("cleanup");
    let recovered = db.snap(&f, &mut versions);
    assert_eq!(item(&recovered, "unhold:C00001").version, 1);
}

#[test]
fn more_goals_than_the_wire_takes_leave_out_the_oldest_finished_ones() {
    let db = db();
    for i in 1..=650 {
        db.goal(&format!("G{i:05}"), "done", "Finished goal");
        db.conn
            .execute(
                "UPDATE goals SET updated_at = ? WHERE id = ?",
                (f64::from(i), format!("G{i:05}")),
            )
            .expect("date");
    }
    // An old finished goal with a card a person decides on, and an unfinished one.
    db.card("C00001", "G00002", "held", Some("blocked"), 50.0);
    db.goal("G00651", "active", "Unfinished goal");

    let st = db.snap(&facts(), &mut TodoVersions::new());
    let explained = uxview::explained(&db.conn, &facts(), NOW, &mut TodoVersions::new());
    for st in [st, explained.expect("explained")] {
        assert_could_send(&st);
        let goals: Vec<&str> = st.goals.iter().map(|g| g.goal_id.as_str()).collect();
        assert_eq!(goals[0], "G00002");
        assert!(goals.len() > 200, "{}", goals.len());
        // The rest are the newest ones, in their order and with their titles.
        let first = 651 - (goals.len() - 2);
        let newest: Vec<String> = (first..=651).map(|i| format!("G{i:05}")).collect();
        assert_eq!(goals[1..], newest);
        assert!(st.goals.iter().all(|g| !g.title.truncated()));
    }
}

#[test]
fn a_hold_is_dated_from_the_event_that_began_it() {
    let db = db();
    db.goal("G00001", "active", "Goal");
    // Held, released, held again, then held again by a recheck while still held. The card row
    // was written last of all.
    db.card("C00001", "G00001", "held", Some("blocked"), 900.0);
    db.event("held", "C00001", &[], 100.0);
    db.event("unheld", "C00001", &["C00001"], 200.0);
    db.event("held", "C00001", &[], 300.0);
    db.event("held", "C00001", &[], 400.0);
    // A lineage hold names the card that struck and lists every card it held.
    db.card("C00002", "G00001", "held", Some("blocked"), 900.0);
    db.event("held", "C00003", &["C00002"], 500.0);
    // Some holds record no event: the card row is then the only record.
    db.card("C00004", "G00001", "held", Some("blocked"), 700.0);

    let st = db.snap(&facts(), &mut TodoVersions::new());

    let since: Vec<(&str, f64)> = st
        .cards
        .iter()
        .map(|c| (c.card_id.as_str(), c.hold.as_ref().expect("held").since))
        .collect();
    assert_eq!(
        since,
        [("C00001", 300.0), ("C00002", 500.0), ("C00004", 700.0)]
    );
}

impl Db {
    /// A configured route of `harness` that went off at `at` for `reason`.
    fn route_off(&self, id: &str, harness: &str, reason: &str, at: f64) {
        self.conn
            .execute(
                "INSERT INTO offerings(id, harness, route, model_alias, model, model_vendor, \
                 limit_owner, disabled, disabled_reason, updated_at) \
                 VALUES (?1, ?2, 'subscription', ?1, ?1, ?2, ?2, 1, ?3, ?4)",
                (id, harness, reason, at),
            )
            .expect("offering");
    }
}

/// The values that the one parameter of `action` offers. Each key of the row names one action.
fn choices(row: &TodoItem, action: ActionKind) -> Vec<&str> {
    let keys: std::collections::BTreeSet<_> = row.actions.iter().map(|a| &a.key).collect();
    assert_eq!(keys.len(), row.actions.len(), "{}: its keys", row.item_id);
    let mut specs = row.actions.iter().filter(|a| a.action == Some(action));
    let (Some(spec), None) = (specs.next(), specs.next()) else {
        panic!("{}: one such action", row.item_id);
    };
    let [param] = spec.params.as_slice() else {
        panic!("{}: one parameter", row.item_id);
    };
    param.choices.iter().map(|c| c.value.as_str()).collect()
}

#[test]
fn a_lost_login_is_one_row_for_each_cli() {
    let db = db();
    db.route_off("agy.a", "agy", LOGIN_MISSING, 30.0);
    db.route_off("agy.b", "agy", LOGIN_MISSING, 20.0);
    db.route_off("codex.a", "codex", LOGIN_MISSING, 40.0);
    db.route_off("codex.b", "codex", "turned off by a person", 10.0);
    let st = db.snap(&facts(), &mut TodoVersions::new());
    assert_eq!(
        ids(&st.todo.decide_now),
        ["agy_login:agy", "credential_missing:codex"]
    );
    let agy = item(&st, "agy_login:agy");
    assert_eq!((agy.level, agy.created_at), (Level::High, 20.0));
    assert_eq!(choices(agy, ActionKind::CredConnect), ["agy"]);
    assert_eq!(choices(agy, ActionKind::CliRecheck), ["agy"]);
    let codex = &item(&st, "credential_missing:codex").title;
    assert_eq!(codex.key, MessageKey::TodoCredentialMissingCliTitle);
    assert_eq!(codex.args["harness"], Scalar::Str("codex".into()));
}

/// §4.7: a version its vendor does not serve any more is one row that names the update. No key
/// runs that version again.
#[test]
fn a_cli_its_vendor_calls_too_old_asks_for_an_update() {
    let mut db = db();
    const OLD: &str = "the CLI needs an update (cli 1.0.0)";
    db.route_off("codex.a", "codex", OLD, 30.0);
    db.route_off("codex.b", "codex", OLD, 20.0);
    write(&mut db.conn, |tx| {
        let told = NewNotice {
            key: "cli_stopped:codex",
            kind: "cli_stopped",
            level: "high",
            target_id: Some("codex"),
            text_ko: "codex 1.0.0",
            op: None,
            args: None,
        };
        notices::set(tx, &told, 60.0)
    })
    .expect("notice");
    let st = db.snap(&facts(), &mut TodoVersions::new());
    assert_eq!(ids(&st.todo.decide_now), ["cli_stopped:codex"]);
    assert!(st.todo.fyi.is_empty(), "{:?}", st.todo.fyi);
    let row = item(&st, "cli_stopped:codex");
    assert_eq!(row.title.key, MessageKey::TodoCliStoppedCliTitle);
    assert_eq!(row.created_at, 20.0);
    assert_eq!(row.detail.as_ref().map(|d| d.text.as_str()), Some(OLD));
    let queries: Vec<_> = row.actions.iter().map(|a| a.query.as_deref()).collect();
    assert_eq!(queries, [Some("detect")]);
}

/// A route the manager switched off by itself has a row with the reason; one the person switched
/// off, or whose CLI has a row already, has none.
#[test]
fn a_route_switched_off_by_itself_says_why() {
    let mut db = db();
    db.route_off(
        "a.refused",
        "claude",
        "the provider refused the content of several cards",
        10.0,
    );
    db.route_off("b.gone", "claude", "requested model unavailable", 20.0);
    db.route_off(
        "c.old",
        "codex",
        "the CLI needs an update (cli 1.0.0)",
        30.0,
    );
    db.route_off("d.leaked", "claude", "worker output held a secret", 40.0);
    db.route_off("e.person", "claude", "turned off by a person", 50.0);
    db.route_off("f.login", "codex", LOGIN_MISSING, 60.0);
    db.route_off("g.drift", "codex", "unexpected CLI behavior", 70.0);
    write(&mut db.conn, |tx| {
        let leak = serde_json::json!({"registered": true});
        let subjects = std::collections::BTreeMap::from([("offering".into(), "d.leaked".into())]);
        let event = orch_store::write::NewEvent {
            kind: "leak_detected",
            level: "high",
            subject_ids: &subjects,
            payload: &leak,
            ts: 40.0,
        };
        orch_store::write::insert_event(tx, &event)
    })
    .expect("event");
    let st = db.snap(&facts(), &mut TodoVersions::new());
    let rows: Vec<_> = st
        .todo
        .fyi
        .iter()
        .map(|i| {
            assert_eq!(i.kind, TodoKind::OfferingOff);
            let off = i.route_off.as_ref().expect("a reason");
            let can = i.actions.first().and_then(|a| a.action);
            (off.offering_id.as_str(), off.reason.key, can, i.created_at)
        })
        .collect();
    let on = Some(ActionKind::OfferingEnable);
    assert_eq!(
        rows,
        [
            ("a.refused", MessageKey::RouteOffContentRefused, on, 10.0),
            ("b.gone", MessageKey::RouteOffModelGone, on, 20.0),
            ("d.leaked", MessageKey::RouteOffSecretLeaked, None, 40.0),
        ]
    );
    let refused = &st.todo.fyi[0];
    assert_eq!(refused.item_id, "offering_off:a.refused");
    assert_eq!(choices(refused, ActionKind::OfferingEnable), ["a.refused"]);
}

#[test]
fn a_stopped_cli_and_a_broken_baseline_are_one_row_each() {
    let mut db = db();
    db.route_off("codex.a", "codex", "unexpected CLI behavior", 30.0);
    db.route_off(
        "codex.b",
        "codex",
        "unexpected CLI behavior (cli 1.0.0)",
        20.0,
    );
    db.conn
        .execute(
            "INSERT INTO repos(id, source_path, canonical_path, default_branch, created_at) \
             VALUES ('R1', '/other', '/other.git', 'main', 1.0)",
            [],
        )
        .expect("repo");
    db.goal("G00001", "active", "x");
    db.card("C00001", "G00001", "ready", None, 5.0);
    db.conn
        .execute_batch("UPDATE goals SET repo_id = 'R1'; UPDATE cards SET repo_id = 'R1';")
        .expect("repo of the card");
    db.conn
        .execute(
            "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, 40.0)",
            (
                orch_engine::manager::stall::dispatch_block_key("R1"),
                serde_json::json!("baseline_unusable").to_string(),
            ),
        )
        .expect("block");
    db.conn
        .execute(
            "INSERT INTO kv(key, value, updated_at) VALUES ('repo:R1:full_test', ?1, 1.0)",
            [r#"{"runner":"pytest","argv":["pytest","-q"],"expect":{}}"#],
        )
        .expect("full test");
    // The manager tells of the stopped version too, in a notice of the same name.
    write(&mut db.conn, |tx| {
        let told = NewNotice {
            key: "cli_stopped:codex",
            kind: "cli_stopped",
            level: "high",
            target_id: None,
            text_ko: "codex 1.0.0",
            op: None,
            args: None,
        };
        notices::set(tx, &told, 60.0)
    })
    .expect("notice");
    let st = uxview::snapshot(&db.conn, &facts(), NOW, &mut TodoVersions::new()).expect("snapshot");
    assert_eq!(
        ids(&st.todo.decide_now),
        ["cli_stopped:codex", "baseline_blocked:R1"]
    );
    let stopped = item(&st, "cli_stopped:codex");
    assert_eq!(stopped.created_at, 20.0);
    let detail = stopped.detail.as_ref().map(|d| d.text.as_str());
    assert_eq!(detail, Some("codex 1.0.0"));
    assert_eq!(
        choices(stopped, ActionKind::OfferingEnable),
        ["codex.a", "codex.b"]
    );
    let baseline = item(&st, "baseline_blocked:R1");
    assert_eq!(
        baseline.target.as_ref().map(orch_contract::TargetRef::id),
        Some("R1")
    );
    let [run] = baseline.actions.as_slice() else {
        panic!("one action: {:?}", baseline.actions);
    };
    let run = run.copy.as_ref().expect("a command");
    assert_eq!(run.display, "cd /other && pytest -q");
    assert_eq!(stopped.title.key, MessageKey::TodoCliStoppedCliTitle);
    // Nothing looks at the baseline again once no card waits for it.
    db.conn
        .execute("UPDATE cards SET state = 'cancelled'", [])
        .expect("card");
    let st = uxview::snapshot(&db.conn, &facts(), NOW, &mut TodoVersions::new()).expect("snapshot");
    assert_eq!(ids(&st.todo.decide_now), ["cli_stopped:codex"]);
}
