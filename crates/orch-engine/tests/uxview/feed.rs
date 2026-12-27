//! S5b 2-alpha α08b: the event feed (DESIGN.md §27.6, PORTING.md O4). After every refresh the
//! events sent take the last snapshot to the new one with the contract's own reducer ("snapshot N
//! + the events after it = the next snapshot"), `seq` rising by one per event.

use orch_contract::{
    ActivityLine, ActivityVerb, Banner, DisplayText, EngineState, GoalPhase, LeaseState,
    MessageKey, MessageRef, Milestone, ModelConfidence, Scalar, Snapshot, TextOrigin, UxEvent,
    UxEventBody, reduce, reduce_all,
};
use orch_engine::human::wire;
use orch_engine::manager::codec::spec_to_value;
use orch_engine::model::{Acceptance, CardKind, CardSpec};
use orch_engine::uxview::{self, Catchup, Count, EngineFacts, Feed, RING, Review, TodoVersions};

use super::{DAY, Db, NOW, assert_could_send, db, facts, ids};

fn kind(e: &UxEvent) -> String {
    let v = serde_json::to_value(&e.body).expect("encodes");
    v["kind"].as_str().expect("kind").to_owned()
}

fn kinds(events: &[UxEvent]) -> Vec<String> {
    events.iter().map(kind).collect()
}

fn start(db: &Db) -> Feed {
    Feed::start(&db.conn, &facts(), NOW).expect("start")
}

/// Refresh at `now` and check what was sent: numbered from the last `seq` on, from this run, no
/// resync, and reducing to the feed's new snapshot, which itself could be sent.
#[track_caller]
fn step(db: &Db, feed: &mut Feed, now: f64) -> Vec<UxEvent> {
    let before = feed.snapshot().clone();
    let sent = feed.refresh(&db.conn, &facts(), now).expect("refresh");
    let Catchup::Events(events) = feed.since(before.seq) else {
        panic!("a screen one refresh behind resyncs")
    };
    assert_eq!(events.len(), sent);
    for (n, e) in (before.seq + 1..).zip(&events) {
        assert_eq!(
            (e.seq, e.run_id.as_str(), e.at),
            (n, "run-1", now),
            "{}",
            kind(e)
        );
        assert_ne!(kind(e), "resync_required", "{:?}", e.body);
    }
    let reduced = reduce_all(&before, &events).expect("the events apply");
    assert_eq!(
        &reduced,
        feed.snapshot(),
        "snapshot N + its events = snapshot N+1"
    );
    assert_could_send(feed.snapshot());
    events
}

fn set(db: &Db, sql: &str) {
    db.conn.execute(sql, []).expect(sql);
}

/// Give a card a spec the engine can read: the reason of one it cannot is that it cannot.
fn spec(db: &Db, id: &str, spec: &CardSpec) {
    db.conn
        .execute(
            "UPDATE cards SET kind = ?, spec = ? WHERE id = ?",
            (
                orch_engine::model::kind_str(spec.kind),
                spec_to_value(spec).to_string(),
                id,
            ),
        )
        .expect("spec");
}

fn state(db: &Db, id: &str, state: &str) {
    db.conn
        .execute("UPDATE cards SET state = ? WHERE id = ?", [state, id])
        .expect("state");
}

#[test]
fn nothing_written_sends_nothing() {
    let db = db();
    db.goal("G00001", "active", "Goal");
    let mut feed = start(&db);
    assert_eq!(feed.seq(), 0);
    assert_eq!(feed.snapshot().goals.len(), 1);
    assert!(step(&db, &mut feed, NOW).is_empty());
    assert!(
        step(&db, &mut feed, NOW + 60.0).is_empty(),
        "time alone changes nothing"
    );
    assert_eq!(feed.seq(), 0);
    assert_eq!(feed.since(0), Catchup::Events(Vec::new()));
}

#[test]
fn a_run_of_writes_replays_to_the_same_snapshot() {
    let mut db = db();
    let mut feed = start(&db);
    let first = feed.snapshot().clone();
    let mut all = Vec::new();

    db.goal("G00001", "needs_cards", "Build the login page");
    let sent = step(&db, &mut feed, NOW + 1.0);
    assert_eq!(kinds(&sent), ["goal_upsert"]);
    all.extend(sent);

    db.card("C00001", "G00001", "waiting", None, NOW + 2.0);
    db.card("C00002", "G00001", "waiting", None, NOW + 2.0);
    set(
        &db,
        "UPDATE goals SET state = 'active', updated_at = 30.0 WHERE id = 'G00001'",
    );
    let sent = step(&db, &mut feed, NOW + 2.0);
    assert_eq!(
        kinds(&sent),
        ["goal_phase", "goal_upsert", "card_upsert", "card_upsert"],
        "the phase moves by goal_phase, the rest of the row by goal_upsert"
    );
    let UxEventBody::GoalPhase { phase, prev, .. } = &sent[0].body else {
        unreachable!()
    };
    assert_eq!((*prev, *phase), (GoalPhase::Planning, GoalPhase::Running));
    all.extend(sent);

    db.stop("card", Some("C00002"), NOW + 3.0);
    all.extend(step(&db, &mut feed, NOW + 3.0));
    db.pause(NOW + 4.0);
    all.extend(step(&db, &mut feed, NOW + 4.0));
    db.stop("all", None, NOW + 5.0);
    let sent = step(&db, &mut feed, NOW + 5.0);
    assert_eq!(
        ids(&feed.snapshot().todo.decide_now),
        ["resume_all:all", "resume_scope:C00002"]
    );
    all.extend(sent);
    db.clear_stops(NOW + 6.0);
    set(&db, "DELETE FROM kv WHERE key = 'paused'");
    let sent = step(&db, &mut feed, NOW + 6.0);
    assert!(feed.snapshot().todo.decide_now.is_empty());
    assert_eq!(feed.snapshot().engine.state, EngineState::Running);
    all.extend(sent);

    set(
        &db,
        "UPDATE cards SET state = 'running' WHERE id = 'C00001'",
    );
    db.attempt("A00001", "C00001", NOW + 6.0, None);
    all.extend(step(&db, &mut feed, NOW + 7.0));
    assert_eq!(feed.snapshot().counters.running, 1);

    set(
        &db,
        "UPDATE cards SET state = 'held', hold_kind = 'blocked', updated_at = 1765400008.0 \
         WHERE id = 'C00001'",
    );
    set(
        &db,
        "UPDATE attempts SET ended_at = 1765400008.0 WHERE id = 'A00001'",
    );
    all.extend(step(&db, &mut feed, NOW + 8.0));
    assert_eq!(ids(&feed.snapshot().todo.decide_now), ["unhold:C00001"]);

    set(
        &db,
        "UPDATE cards SET state = 'merged', hold_kind = NULL WHERE id = 'C00001'",
    );
    db.merge("M00001", "C00001", NOW + 9.0);
    all.extend(step(&db, &mut feed, NOW + 9.0));
    assert_eq!(feed.snapshot().counters.merged_today, 1);

    // Twenty newer merges push C00001 out of the snapshot (§27.1).
    for n in 0..20 {
        let id = format!("C{:05}", 100 + n);
        #[allow(clippy::cast_precision_loss)]
        db.card(&id, "G00001", "merged", None, NOW + 10.0 + n as f64);
    }
    let sent = step(&db, &mut feed, NOW + 30.0);
    assert!(kinds(&sent).contains(&"card_removed".to_owned()));
    assert!(feed.snapshot().cards.iter().all(|c| c.card_id != "C00001"));
    all.extend(sent);

    assert_eq!(
        reduce_all(&first, &all).expect("every event applies"),
        *feed.snapshot(),
        "the run's first snapshot and all its events"
    );
    assert_eq!(feed.seq(), i64::try_from(all.len()).unwrap());
}

#[test]
fn a_row_that_moves_up_is_sent_again_from_there_with_its_version() {
    let mut db = db();
    db.goal("G00001", "active", "Goal");
    db.card("C00001", "G00001", "waiting", None, 50.0);
    db.card("C00002", "G00001", "waiting", None, 50.0);
    db.stop("card", Some("C00001"), NOW + 1.0);
    db.stop("card", Some("C00002"), NOW + 2.0);
    let mut feed = start(&db);
    // A full stop is high: it goes before the two warn rows, which the reducer cannot do in
    // place, so they leave and come back after it.
    db.stop("all", None, NOW + 3.0);
    let sent = step(&db, &mut feed, NOW + 3.0);
    assert_eq!(
        kinds(&sent),
        [
            "engine_health",
            "todo_removed",
            "todo_removed",
            "todo_upsert",
            "todo_upsert",
            "todo_upsert",
            "counters"
        ]
    );
    assert!(
        feed.snapshot()
            .todo
            .decide_now
            .iter()
            .all(|i| i.version == 1),
        "a row sent again is the same row"
    );
}

#[test]
fn the_managers_facts_and_a_new_day_are_sent_without_a_write() {
    let db = db();
    db.goal("G00001", "active", "Goal");
    db.card("C00001", "G00001", "merged", None, 50.0);
    db.merge("M00001", "C00001", NOW);
    let mut feed = start(&db);
    assert_eq!(feed.snapshot().counters.merged_today, 1);

    let mut lost = facts();
    lost.lease = LeaseState::Lost;
    let before = feed.snapshot().clone();
    assert_eq!(
        feed.refresh(&db.conn, &lost, NOW + 1.0).expect("refresh"),
        1
    );
    let Catchup::Events(sent) = feed.since(before.seq) else {
        panic!("resync")
    };
    assert_eq!(kinds(&sent), ["engine_health"]);
    assert_eq!(
        feed.snapshot().engine.paused_reason.as_deref(),
        Some("lease_lost")
    );
    assert_eq!(&reduce_all(&before, &sent).unwrap(), feed.snapshot());

    let back = step(&db, &mut feed, NOW + 2.0);
    assert_eq!(kinds(&back), ["engine_health"]);
    let sent = step(&db, &mut feed, NOW + DAY);
    assert_eq!(kinds(&sent), ["counters"]);
    assert_eq!(feed.snapshot().counters.merged_today, 0);
}

#[test]
fn a_change_no_event_carries_asks_the_screens_to_resync() {
    let db = db();
    db.goal("G00001", "active", "Goal");
    db.goal("G00002", "active", "Goal");
    let mut feed = start(&db);
    set(
        &db,
        "UPDATE goals SET state = 'someday' WHERE id = 'G00001'",
    );
    let before = feed.snapshot().clone();
    assert_eq!(
        feed.refresh(&db.conn, &facts(), NOW + 1.0)
            .expect("refresh"),
        1
    );
    let Catchup::Events(sent) = feed.since(before.seq) else {
        panic!("one refresh behind")
    };
    assert_eq!(
        sent.iter().map(|e| (e.seq, &e.body)).collect::<Vec<_>>(),
        [(
            1,
            &UxEventBody::ResyncRequired {
                reason: "goal_removed".to_owned()
            }
        )],
        "no event removes a goal"
    );
    assert!(reduce(&before, &sent[0]).is_err());
    let now: Vec<&str> = feed
        .snapshot()
        .goals
        .iter()
        .map(|g| g.goal_id.as_str())
        .collect();
    assert_eq!(now, ["G00002"], "the snapshot a resyncing screen fetches");
    assert_eq!(feed.seq(), 1);
}

#[test]
fn a_screen_further_behind_than_the_ring_resyncs() {
    let mut db = db();
    let mut feed = start(&db);
    let mut at = NOW;
    // Each pause and each resume sends a few events; RING of them is more than enough.
    for _ in 0..RING {
        if feed.seq() > i64::try_from(RING).unwrap() + 5 {
            break;
        }
        at += 1.0;
        db.pause(at);
        step(&db, &mut feed, at);
        at += 1.0;
        set(&db, "DELETE FROM kv WHERE key = 'paused'");
        step(&db, &mut feed, at);
    }
    let last = feed.seq();
    let ring = i64::try_from(RING).unwrap();
    assert!(last > ring + 5, "{last} events");
    let Catchup::Events(kept) = feed.since(last - ring) else {
        panic!("the ring keeps {RING} events")
    };
    assert_eq!(kept.len(), RING);
    assert_eq!(kept.first().map(|e| e.seq), Some(last - ring + 1));
    let resync = |seq| match feed.since(seq) {
        Catchup::Resync(e) => match e.body {
            UxEventBody::ResyncRequired { reason } => (e.seq, reason),
            other => panic!("{other:?}"),
        },
        Catchup::Events(e) => panic!("{} events", e.len()),
    };
    assert_eq!(resync(last - ring - 1), (last, "ring_overflow".to_owned()));
    assert_eq!(resync(0), (last, "ring_overflow".to_owned()));
    assert_eq!(resync(last + 1), (last, "ahead".to_owned()));
    let Catchup::Events(tail) = feed.since(last - 3) else {
        panic!("three behind")
    };
    assert_eq!(
        tail.iter().map(|e| e.seq).collect::<Vec<_>>(),
        [last - 2, last - 1, last]
    );
}

#[test]
fn a_snapshot_could_also_be_built_again_from_the_database() {
    let mut db = db();
    db.goal("G00001", "active", "Goal");
    db.card("C00001", "G00001", "waiting", None, 50.0);
    let mut feed = start(&db);
    db.stop("card", Some("C00001"), NOW + 1.0);
    step(&db, &mut feed, NOW + 1.0);
    let mut again = facts();
    again.seq = feed.seq();
    let built: Snapshot =
        uxview::explained(&db.conn, &again, NOW, &mut TodoVersions::new()).expect("snapshot");
    assert_could_send(&built);
    let mut held = feed.snapshot().clone();
    held.at = built.at;
    assert_eq!(held, built, "the feed's snapshot is the database's");
}

#[test]
fn a_running_card_carries_the_model_its_cli_reports() {
    let db = db();
    db.goal("G00001", "active", "Goal");
    db.card("C00001", "G00001", "running", None, 50.0);
    db.attempt("A00001", "C00001", 60.0, None);
    let mut feed = start(&db);
    let model = feed.snapshot().cards[0].model.clone().expect("model");
    assert_eq!(model.vendor, "anthropic");
    assert_eq!(model.confidence, ModelConfidence::Requested);
    set(
        &db,
        "UPDATE attempts SET reported_model = 'model-a' WHERE id = 'A00001'",
    );
    let events = step(&db, &mut feed, NOW + 1.0);
    assert_eq!(kinds(&events), ["orchestration", "card_upsert"]);
    let model = feed.snapshot().cards[0].model.clone().expect("model");
    assert_eq!(model.reported.as_deref(), Some("model-a"));
    assert_eq!(model.confidence, ModelConfidence::CliReported);
    // A card with no attempt running shows none.
    set(
        &db,
        "UPDATE attempts SET ended_at = 100.0 WHERE id = 'A00001'",
    );
    set(
        &db,
        "UPDATE cards SET state = 'checking' WHERE id = 'C00001'",
    );
    step(&db, &mut feed, NOW + 2.0);
    assert_eq!(feed.snapshot().cards[0].model, None);
}

#[test]
fn a_premise_review_is_told_once_after_the_row_of_its_card() {
    let db = db();
    db.goal("G00001", "active", "Goal");
    db.card("C00001", "G00001", "ready", None, 50.0);
    let mut feed = start(&db);
    db.attempt("A00001", "C00001", 60.0, None);
    set(&db, "UPDATE attempts SET mode = 'premise_review'");
    set(
        &db,
        "INSERT INTO kv (key, value, updated_at) VALUES ('attempt:A00001:builder', \
         '{\"review\":\"cross_vendor\"}', 60)",
    );
    state(&db, "C00001", "running");
    let events = step(&db, &mut feed, NOW + 1.0);
    let told = kinds(&events);
    let at = |kind: &str| told.iter().position(|k| k == kind).expect("told");
    assert!(at("card_upsert") < at("premise_review_started"), "{told:?}");
    let line = feed.snapshot().cards[0].activity.clone().expect("a line");
    assert_eq!(line.verb, ActivityVerb::PremiseReview);
    let stage = line.stage.expect("a stage").key;
    assert_eq!(stage, MessageKey::PremiseReviewingOtherVendor);

    set(&db, "UPDATE attempts SET reported_model = 'model-a'");
    let told = kinds(&step(&db, &mut feed, NOW + 2.0));
    assert!(told.iter().all(|k| k != "premise_review_started"));
}

#[test]
fn a_write_on_another_connection_is_seen() {
    let db = db();
    db.goal("G00001", "active", "Goal");
    db.card("C00001", "G00001", "waiting", None, 50.0);
    let mut feed = start(&db);
    // The socket thread or an `orch` command commits on its own connection (decision 29).
    let other = orch_store::open(db._dir.path().join("orch.db")).expect("open");
    other
        .execute(
            "INSERT INTO stops(scope, target, created_at) VALUES ('card', 'C00001', ?)",
            [NOW + 1.0],
        )
        .expect("stop");
    let sent = step(&db, &mut feed, NOW + 1.0);
    assert!(
        kinds(&sent).contains(&"todo_upsert".to_owned()),
        "{:?}",
        kinds(&sent)
    );
    assert_eq!(
        ids(&feed.snapshot().todo.decide_now),
        ["resume_scope:C00001"]
    );
}

#[test]
fn feed_snapshot_stays_sendable_and_matches_direct_snapshot_when_seq_grows_digits() {
    let db = db();
    let f = EngineFacts::new("run-1", NOW - 600.0);
    let mut feed = Feed::start(&db.conn, &f, NOW).expect("start");
    assert_eq!(feed.seq(), 0);

    // Seed 120 done goals with short titles, measure the seq=0 JSON size, then pad titles up to
    // the exact 262,144-byte wire::ok_line boundary for a 64-byte request id.
    for i in 1..=120 {
        db.goal(&format!("G{i:05}"), "done", "x");
    }
    let baseline = uxview::snapshot(&db.conn, &f, NOW + 1.0, &mut TodoVersions::new())
        .expect("baseline snapshot");
    let baseline_bytes = serde_json::to_vec(&baseline).expect("json").len();
    let max_id = "a".repeat(64);
    let envelope = wire::ok_line(&max_id, serde_json::Value::Null)
        .expect("envelope")
        .len()
        - "null".len();
    let mut remaining = (wire::MAX_MESSAGE_BYTES - envelope).saturating_sub(baseline_bytes);
    for i in 1..=120 {
        if remaining == 0 {
            break;
        }
        let add = remaining.min(1_999);
        remaining -= add;
        let prompt = format!("x{}", "a".repeat(add));
        db.conn
            .execute(
                "UPDATE goals SET prompt = ? WHERE id = ?",
                (&prompt, format!("G{i:05}")),
            )
            .expect("pad goal");
    }

    // One refresh emits 120 goal_upsert events, moving seq from 0 (1 digit) to 120 (3 digits).
    let sent = feed.refresh(&db.conn, &f, NOW + 1.0).expect("refresh");
    assert_eq!(sent, 120);
    assert_eq!(feed.seq(), 120);

    let line = wire::ok_line(
        &max_id,
        serde_json::to_value(feed.snapshot()).expect("value"),
    )
    .expect("feed snapshot with multi-digit seq still fits inside wire::ok_line");
    assert!(line.len() <= wire::MAX_MESSAGE_BYTES);

    let mut direct_facts = f.clone();
    direct_facts.seq = feed.seq();
    let direct = uxview::explained(&db.conn, &direct_facts, NOW + 1.0, &mut TodoVersions::new())
        .expect("direct snapshot");
    assert_eq!(
        feed.snapshot(),
        &direct,
        "feed snapshot after seq digit growth must match direct snapshot byte-for-byte"
    );
}

#[test]
fn a_feed_trimmed_to_the_limit_has_room_for_live_lines_and_banners() {
    let db = db();
    let title = "가".repeat(2_000);
    for i in 1..=44 {
        db.goal(&format!("G{i:05}"), "done", &title);
    }
    db.goal("G00045", "active", "Goal");
    let running = [
        ("C00001", "A00001"),
        ("C00002", "A00002"),
        ("C00003", "A00003"),
    ];
    for (card, attempt) in running {
        db.card(card, "G00045", "running", None, 50.0);
        db.attempt(attempt, card, NOW - 60.0, None);
    }
    let mut feed = start(&db);
    let sendable = |feed: &Feed| {
        let shown = serde_json::to_value(feed.snapshot()).expect("value");
        assert!(wire::ok_line(&"a".repeat(64), shown).is_ok());
    };
    sendable(&feed);

    let mut told: Vec<UxEventBody> = running
        .into_iter()
        .map(|(card, attempt)| UxEventBody::Activity {
            card_id: card.to_owned(),
            attempt_id: attempt.to_owned(),
            line: ActivityLine {
                at: NOW,
                verb: ActivityVerb::Reading,
                object: Some(DisplayText::new("a".repeat(160), TextOrigin::Worker)),
                stage: None,
                idle_s: 0,
                tool_calls: 1,
            },
        })
        .collect();
    told.push(UxEventBody::Banner {
        banner: Banner {
            banner_id: "landing:G00045".to_owned(),
            kind: "landing".to_owned(),
            message: MessageRef {
                key: MessageKey::BriefBannerGoalDone,
                args: [("goal_id".to_owned(), Scalar::Str("G00045".to_owned()))].into(),
                text_args: Default::default(),
            },
            expires_at: Some(NOW + 60.0),
        },
    });
    assert_eq!(feed.emit(told, NOW), 4);
    sendable(&feed);

    db.goal("G00046", "done", &title);
    feed.refresh(&db.conn, &facts(), NOW + 1.0)
        .expect("refresh");
    let shown = feed.snapshot();
    assert_eq!(shown.banners.len(), 1);
    assert!(shown.cards.iter().all(|c| c.activity.is_some()));
    sendable(&feed);
}

#[test]
fn the_same_finished_goals_stay_while_attempts_start_and_end() {
    let db = db();
    for i in 1..=650 {
        db.goal(&format!("G{i:05}"), "done", "Finished goal");
    }
    db.goal("G00651", "active", "Goal");
    let cards = ["C00001", "C00002", "C00003", "C00004"];
    for card in cards {
        db.card(card, "G00651", "ready", None, 50.0);
    }
    let mut feed = start(&db);
    let goals = |feed: &Feed| -> Vec<String> {
        let goals = feed.snapshot().goals.iter();
        goals.map(|g| g.goal_id.clone()).collect()
    };
    let kept = goals(&feed);
    assert!(kept.len() < 651, "{}", kept.len());

    for (card, now) in cards.into_iter().zip([1.0, 2.0, 3.0, 4.0]) {
        state(&db, card, "running");
        db.attempt(&card.replace('C', "A"), card, NOW, None);
        assert!(!step(&db, &mut feed, NOW + now).is_empty());
        assert_eq!(goals(&feed), kept, "{card} started");
    }
    for card in cards {
        state(&db, card, "ready");
    }
    step(&db, &mut feed, NOW + 5.0);
    assert_eq!(goals(&feed), kept, "all ended");
}

#[test]
fn a_retry_that_came_due_is_sent_without_a_write() {
    let db = db();
    db.goal("G00001", "active", "Goal");
    db.card("C00001", "G00001", "ready", None, 50.0);
    let chore = CardSpec::new("C00001", CardKind::Chore, "t", "g");
    spec(&db, "C00001", &chore);
    set(
        &db,
        &format!(
            "INSERT INTO card_retry (card_id, not_before, updated_at) VALUES ('C00001', {}, 0)",
            NOW + 30.0
        ),
    );
    let mut feed = start(&db);
    let verb = |feed: &Feed| feed.snapshot().cards[0].activity.as_ref().map(|a| a.verb);
    assert_eq!(verb(&feed), Some(ActivityVerb::Retrying));
    assert!(step(&db, &mut feed, NOW + 29.0).is_empty());
    assert!(!step(&db, &mut feed, NOW + 30.0).is_empty());
    assert_eq!(verb(&feed), None);
}

#[test]
fn a_goal_carries_the_progress_of_its_milestones() {
    let db = db();
    db.goal("G00001", "active", "Goal");
    db.goal("G00002", "active", "Other");
    for (n, milestone, state) in [
        (1, "M2", "waiting"),
        (2, "M1", "merged"),
        (3, "M1", "judging"),
        (4, "M1", "held"),
    ] {
        let id = format!("C0000{n}");
        db.card(&id, "G00001", state, None, 50.0);
        set(
            &db,
            &format!("UPDATE cards SET milestone = '{milestone}' WHERE id = '{id}'"),
        );
    }
    let mut feed = start(&db);
    let rows = |feed: &Feed| -> Vec<_> {
        let goal = &feed.snapshot().goals[0];
        let rows = goal.milestones.iter();
        rows.map(|r| (r.milestone, r.total, r.merged, r.running, r.held))
            .collect()
    };
    assert_eq!(
        rows(&feed),
        [(Milestone::M1, 3, 1, 1, 1), (Milestone::M2, 1, 0, 0, 0)]
    );
    assert_eq!(feed.snapshot().goals[1].milestones, []);

    state(&db, "C00003", "merged");
    let events = step(&db, &mut feed, NOW + 1.0);
    assert!(kinds(&events).contains(&"goal_upsert".to_owned()));
    assert_eq!(rows(&feed)[0], (Milestone::M1, 3, 2, 0, 1));
    // Queued instead of judged: the same progress.
    state(&db, "C00001", "judging");
    step(&db, &mut feed, NOW + 2.0);
    state(&db, "C00001", "queued");
    let events = step(&db, &mut feed, NOW + 3.0);
    assert!(!kinds(&events).contains(&"goal_upsert".to_owned()));
}

#[test]
fn a_card_with_no_worker_on_it_says_the_step_it_is_in() {
    let db = db();
    db.goal("G00001", "active", "Goal");
    db.card("C00001", "G00001", "checking", None, 50.0);
    db.card("C00002", "G00001", "waiting", None, 50.0);
    let test = CardSpec::new("tests", CardKind::Test, "t", "g");
    spec(&db, "C00001", &test);
    let mut build = CardSpec::new("build", CardKind::Build, "t", "g");
    build.acceptance = Some(Acceptance {
        card: "C00001".to_owned(),
        paths: vec!["tests/test_a.py".to_owned()],
        test_ids: vec![
            "tests/test_a.py::a".to_owned(),
            "tests/test_a.py::b".to_owned(),
        ],
    });
    spec(&db, "C00002", &build);
    let mut feed = start(&db);
    let mut at = NOW;
    let mut shown = |to: &str| {
        at += 1.0;
        state(&db, "C00001", to);
        step(&db, &mut feed, at);
        let line = feed.snapshot().cards[0].activity.clone();
        line.map(|l| (l.verb, l.stage.map(|s| (s.key, s.args))))
    };
    let plain = |key| Some((key, std::collections::BTreeMap::new()));
    for (to, verb, stage) in [
        (
            "judging",
            ActivityVerb::Judging,
            plain(MessageKey::StageJudging),
        ),
        (
            "checking",
            ActivityVerb::Checking,
            plain(MessageKey::StageChecking),
        ),
        (
            "queued",
            ActivityVerb::Merging,
            plain(MessageKey::StageQueued),
        ),
        (
            "merging",
            ActivityVerb::Merging,
            plain(MessageKey::StageMerging),
        ),
        (
            "waiting_env",
            ActivityVerb::WaitingEnv,
            plain(MessageKey::StageWaitingEnv),
        ),
        (
            "red_check",
            ActivityVerb::Checking,
            Some((
                MessageKey::StageRedCheck,
                [("tests".to_owned(), Scalar::Int(2))].into(),
            )),
        ),
    ] {
        assert_eq!(shown(to), Some((verb, stage)), "{to}");
    }
    assert_eq!(shown("merged"), None);
}

/// The first card on a new main waits for a run of its full test, which can take minutes.
#[test]
fn a_ready_card_says_so_while_the_full_test_of_a_new_main_runs() {
    let db = db();
    db.goal("G00001", "active", "Goal");
    db.card("C00001", "G00001", "ready", None, 50.0);
    db.card("C00002", "G00001", "waiting", None, 50.0);
    for id in ["C00001", "C00002"] {
        spec(&db, id, &CardSpec::new("chore", CardKind::Chore, "t", "g"));
    }
    for runs in [true, false] {
        let mut facts = facts();
        facts.underway.full_test = runs;
        let feed = Feed::start(&db.conn, &facts, NOW).unwrap();
        let said = |n: usize| {
            let line = feed.snapshot().cards[n].activity.as_ref();
            line.and_then(|l| Some((l.verb, l.stage.as_ref()?.key)))
        };
        let waits = (ActivityVerb::WaitingEnv, MessageKey::StageWaitingEnv);
        assert_eq!(said(0), runs.then_some(waits));
        assert_eq!(said(1), None);
    }
}

/// §26.2: the result of a check stays on the card until the next event, so that a person sees
/// why it is worked on again.
#[test]
fn a_card_that_goes_again_says_what_its_last_check_failed() {
    let db = db();
    db.goal("G00001", "active", "Goal");
    db.card("C00001", "G00001", "running", None, 50.0);
    let chore = CardSpec::new("chore", CardKind::Chore, "t", "g");
    spec(&db, "C00001", &chore);
    db.attempt("A00001", "C00001", 60.0, None);
    let mut feed = start(&db);
    assert_eq!(feed.snapshot().cards[0].activity, None);
    let result = |feed: &Feed| {
        let line = feed.snapshot().cards[0].activity.clone().expect("a line");
        let stage = line.stage.expect("the last result");
        (line.verb, stage.key, stage.args["check_id"].clone())
    };

    set(
        &db,
        "UPDATE attempts SET ended_at = 90.0, outcome = 'succeeded' WHERE id = 'A00001'",
    );
    set(
        &db,
        "INSERT INTO check_results (repo_id, purpose, tree, config_key, outcome, report, \
         card_id, attempt_id, checked_at) VALUES ('R00001', 'attempt', 't1', 'k', 'fail', \
         '{\"stage\": \"acceptance\", \"failures\": 1}', 'C00001', 'A00001', 91.0)",
    );
    set(
        &db,
        "INSERT INTO lineage_strikes (lineage_id, card_id, test_ids, attempt_id, reason, \
         created_at) VALUES ('L00001', 'C00001', '[]', 'A00001', 'acceptance criteria failed', \
         92.0)",
    );
    state(&db, "C00001", "ready");
    step(&db, &mut feed, NOW + 1.0);
    let failed = MessageKey::PrepareDetailCheckFailed;
    let gate = Scalar::Str("acceptance".to_owned());
    assert_eq!(result(&feed).1, failed);
    assert_eq!(result(&feed).2, gate);

    // The next attempt has not reported anything yet.
    db.attempt("A00002", "C00001", 100.0, None);
    state(&db, "C00001", "running");
    step(&db, &mut feed, NOW + 2.0);
    assert_eq!(result(&feed), (ActivityVerb::Thinking, failed, gate));

    // What the worker says takes its place, and stays when something else changes.
    let mut line = feed.snapshot().cards[0].activity.clone().unwrap();
    line.verb = ActivityVerb::Reading;
    line.stage = None;
    let told = UxEventBody::Activity {
        card_id: "C00001".to_owned(),
        attempt_id: "A00002".to_owned(),
        line: line.clone(),
    };
    assert_eq!(feed.emit(vec![told], NOW + 3.0), 1);
    db.goal("G00002", "active", "Other");
    step(&db, &mut feed, NOW + 4.0);
    assert_eq!(feed.snapshot().cards[0].activity, Some(line));
}

/// §27.12: a card in review says how far its checks, its proofs, its judge and its merge are.
#[test]
fn a_card_in_review_says_how_far_it_is() {
    let db = db();
    db.goal("G00001", "active", "Goal");
    db.card("C00001", "G00001", "checking", None, 50.0);
    spec(
        &db,
        "C00001",
        &CardSpec::new("chore", CardKind::Chore, "t", "g"),
    );
    db.attempt("A00001", "C00001", 60.0, Some(90.0));
    set(&db, "UPDATE attempts SET result_tree = 'r'");
    let line = |state_now: &str, review: Option<Review>| {
        state(&db, "C00001", state_now);
        let mut facts = facts();
        facts.underway.review = review.map(|review| ("C00001".to_owned(), review));
        let mut versions = TodoVersions::new();
        let snap = uxview::explained(&db.conn, &facts, NOW, &mut versions).expect("snapshot");
        let line = snap.cards[0].activity.clone().expect("a line");
        let stage = line.stage.expect("a stage");
        let args = stage.args.into_values().collect::<Vec<_>>();
        (line.verb, stage.key, args)
    };
    let count = |done, total| vec![Scalar::Int(done), Scalar::Int(total)];
    use ActivityVerb::{Checking, Judging, Merging, Proving};
    let some = Count { done: 1, total: 3 };
    for (at, review, shown) in [
        (
            "checking",
            Some(Review::Check(some)),
            (Checking, MessageKey::StageCheckProgress, count(1, 3)),
        ),
        // Another card has its turn.
        (
            "checking",
            None,
            (Checking, MessageKey::StageChecking, vec![]),
        ),
        (
            "checking",
            Some(Review::Prove(some)),
            (Proving, MessageKey::ProofProgress, count(1, 3)),
        ),
        (
            "judging",
            Some(Review::Judge),
            (Judging, MessageKey::StageJudging, vec![]),
        ),
        (
            "merging",
            Some(Review::Recheck),
            (Merging, MessageKey::StageMergeRecheck, vec![]),
        ),
        ("merging", None, (Merging, MessageKey::StageMerging, vec![])),
    ] {
        assert_eq!(line(at, review), shown, "{at} {review:?}");
    }

    // Until a judge takes it, the last result stays (§26.2).
    set(
        &db,
        "INSERT INTO check_results (repo_id, purpose, from_tree, tree, config_key, outcome, \
         report, card_id, attempt_id, checked_at) VALUES ('R00001', 'attempt', 't', 'r', 'k', \
         'pass', '{\"ran\": [\"nonexec\", \"full_test\"]}', 'C00001', 'A00001', 91.0)",
    );
    let passed = MessageKey::StageChecksPassed;
    assert_eq!(
        line("judging", None),
        (Judging, passed, vec![Scalar::Int(2)])
    );
    set(
        &db,
        "INSERT INTO verdicts (id, card_id, attempt_id, head_sha, patch_id, diff_sha256, \
         verifier_offering, diversity, rubric_version, verdict, findings, repro_tests, \
         created_at) VALUES ('V1', 'C00001', 'A00001', 'h', 'p', 'd', 'v', 'cross_vendor', \
         'r', 'ERROR', '[]', '[]', 92.0)",
    );
    let error = MessageKey::StageJudgeError;
    assert_eq!(line("judging", None), (Judging, error, vec![]));

    // A conflict sends it back to a worker, until that one ends.
    db.merge("M1", "C00001", 95.0);
    set(
        &db,
        "UPDATE merges SET status = 'conflict', merged_at = NULL",
    );
    assert_eq!(line("ready", None).1, MessageKey::StageMergeConflict);
    db.attempt("A00002", "C00001", 96.0, None);
    assert_eq!(line("running", None).1, MessageKey::StageMergeConflict);
}

/// §27.3: a card says why it stands and when it goes on in the contract's own words, and a held
/// one what the manager wrote down.
#[test]
fn a_card_that_stands_says_why_in_the_words_of_the_contract() {
    let db = db();
    db.goal("G00001", "active", "Goal");
    for (id, state, hold) in [
        ("C00001", "ready", None),
        ("C00002", "waiting", None),
        ("C00003", "held", Some("strikes")),
        ("C00004", "held", Some("human_undo")),
    ] {
        db.card(id, "G00001", state, hold, 50.0);
        let mut chore = CardSpec::new(id, CardKind::Chore, "t", "g");
        if id == "C00002" {
            chore.depends_on = vec!["C00001".to_owned()];
        }
        spec(&db, id, &chore);
    }
    let until = NOW + 40.0;
    db.conn
        .execute(
            "INSERT INTO card_retry (card_id, not_before, judge_excluded, blocked_vendors, \
             updated_at) VALUES ('C00001', ?, '{}', '[]', 50.0)",
            [until],
        )
        .expect("retry");
    let long = format!("three failures: {}", "x".repeat(400));
    db.conn
        .execute(
            "UPDATE cards SET hold_reason = ? WHERE id = 'C00003'",
            [&long],
        )
        .expect("reason");
    set(
        &db,
        "UPDATE cards SET hold_reason = 'human_undo' WHERE id = 'C00004'",
    );
    let feed = start(&db);
    let cards = &feed.snapshot().cards;
    let why = |n: usize| {
        let stall = cards[n].stall.clone().expect("a reason");
        (stall.reason, stall.class, stall.blocked_by)
    };
    use orch_contract::{StallClass, StallCode};
    assert_eq!(why(0), (StallCode::RetryAt, StallClass::Environment, None));
    assert_eq!(cards[0].retry_at, Some(until));
    let first = Some("C00001".to_owned());
    assert_eq!(why(1), (StallCode::Dependency, StallClass::Order, first));
    assert_eq!(
        why(2),
        (StallCode::HeldStrikes, StallClass::Implementation, None)
    );
    let told = cards[2].hold_reason.clone().expect("the reason");
    assert_eq!((told.text.as_str(), told.truncated), (&long[..300], true));
    assert_eq!(told.origin, TextOrigin::Worker);
    assert_eq!(why(3).0, StallCode::HeldHumanUndo);
    assert_eq!(cards[3].hold_reason, None, "its kind says all there is");
    assert_eq!(cards[1].retry_at, None);
}

/// §26.13: what is left of a goal and of its cards comes from what they took before, and moves
/// on once a minute, not with every write.
#[test]
fn what_is_left_is_told_from_the_records_and_moves_once_a_minute() {
    let mut db = db();
    db.goal("G00001", "active", "Goal");
    set(&db, "UPDATE goals SET phase = 'running'");
    let chore = CardSpec::new("chore", CardKind::Chore, "t", "g");
    for (id, card) in [("C00001", "running"), ("C00002", "waiting")] {
        db.card(id, "G00001", card, None, 50.0);
        spec(&db, id, &chore);
    }
    db.conn
        .execute("UPDATE cards SET created_at = ?", [NOW - 90.0])
        .expect("launched");
    db.attempt("A00001", "C00001", NOW - 70.0, None);
    let left = |feed: &Feed| {
        let snap = feed.snapshot();
        let of = |eta: Option<orch_contract::EtaEstimate>| {
            let eta = eta?;
            assert!(eta.from_history && !eta.provisional);
            Some((eta.elapsed_s, eta.min_s?, eta.max_s?))
        };
        (of(snap.goals[0].eta.clone()), of(snap.cards[0].eta.clone()))
    };
    let mut feed = start(&db);
    assert_eq!(left(&feed), (None, None), "nothing was measured");

    let records = |db: &mut Db, stage: &str, size: Option<&str>, n: usize| {
        orch_store::write(&mut db.conn, |tx| {
            let model = (stage == "chore_to_end").then_some("claude-opus");
            for took in [100.0, 300.0, 400.0, 500.0, 9000.0].into_iter().take(n) {
                orch_store::v4::record_duration_stat(tx, stage, model, size, took, 1.0)?;
            }
            Ok(())
        })
        .expect("records");
    };
    records(&mut db, "goal_card", None, 4);
    step(&db, &mut feed, NOW);
    assert_eq!(left(&feed).0, None, "four are too few");
    set(&db, "DELETE FROM duration_stats");
    records(&mut db, "goal_card", None, 5);
    records(&mut db, "chore_to_end", Some("small"), 5);
    step(&db, &mut feed, NOW);
    // Two cards, of which the manager saw no work yet; the attempt began before it did.
    let goal = Some((60, 600, 1000));
    assert_eq!(left(&feed), (goal, Some((60, 240, 440))));
    assert_eq!(feed.snapshot().cards[1].eta, None, "it did not begin");

    // A write in between tells nothing new of the goal.
    db.goal("G00002", "active", "Other");
    let sent = step(&db, &mut feed, NOW + 5.0);
    let of_goal = |e: &&UxEvent| matches!(&e.body, UxEventBody::GoalUpsert { goal } if goal.goal_id == "G00001");
    assert_eq!(sent.iter().filter(of_goal).count(), 0);
    // With nothing written it goes on all the same.
    assert!(step(&db, &mut feed, NOW + 40.0).is_empty());
    step(&db, &mut feed, NOW + 70.0);
    assert_eq!(left(&feed), (Some((120, 570, 970)), Some((120, 180, 380))));

    // In review the time since the end of the attempt counts.
    records(&mut db, "chore_review", Some("small"), 5);
    db.conn
        .execute("UPDATE attempts SET ended_at = ?", [NOW + 70.0])
        .expect("ended");
    state(&db, "C00001", "checking");
    step(&db, &mut feed, NOW + 71.0);
    let eta = feed.snapshot().cards[0].eta.clone().expect("an estimate");
    assert_eq!(
        (eta.stage.as_str(), eta.elapsed_s, eta.min_s, eta.max_s),
        ("review", 0, Some(300), Some(500))
    );

    // Past the range only a reason is left, when there is one.
    step(&db, &mut feed, NOW + 2000.0);
    assert_eq!(feed.snapshot().goals[0].eta, None);
    db.attempt("A00000", "C00001", 10.0, Some(20.0));
    step(&db, &mut feed, NOW + 2001.0);
    assert_eq!(feed.snapshot().goals[0].eta, None, "tried before all that");
    state(&db, "C00001", "running");
    db.attempt("A00002", "C00001", NOW + 80.0, None);
    step(&db, &mut feed, NOW + 2002.0);
    assert_eq!(
        feed.snapshot().cards[0].eta,
        None,
        "an attempt is not late because of the ones before it"
    );
    let late = feed.snapshot().goals[0].eta.clone().expect("a reason");
    assert_eq!((late.min_s, late.max_s), (None, None));
    let why = late.overrun_reason.expect("why");
    assert_eq!(why.key, MessageKey::EtaOverrunRetrying);
    assert_eq!(why.args["retries"], Scalar::Int(1));

    // A person decides: how long that takes is nothing the records know.
    set(
        &db,
        "UPDATE cards SET state = 'held', hold_kind = 'card_problem'",
    );
    step(&db, &mut feed, NOW + 2003.0);
    assert_eq!(feed.snapshot().goals[0].eta, None);
}

/// §26.13: the time a goal waited is no work of it, and what is done is not left.
#[test]
fn a_wait_and_the_cards_that_are_done_are_not_in_what_is_left_of_a_goal() {
    let mut db = db();
    db.goal("G00001", "active", "Goal");
    set(&db, "UPDATE goals SET phase = 'running'");
    let chore = CardSpec::new("chore", CardKind::Chore, "t", "g");
    for (id, at) in [
        ("C00001", "ready"),
        ("C00002", "ready"),
        ("C00003", "waiting"),
    ] {
        db.card(id, "G00001", at, None, NOW);
        spec(&db, id, &chore);
    }
    db.conn
        .execute("UPDATE cards SET created_at = ?", [NOW])
        .expect("launched");
    orch_store::write(&mut db.conn, |tx| {
        for took in [600.0; 5] {
            orch_store::v4::record_duration_stat(tx, "goal_card", None, None, took, 1.0)?;
            let small = Some("small");
            orch_store::v4::record_duration_stat(tx, "chore_review", None, small, took, 1.0)?;
        }
        Ok(())
    })
    .expect("records");
    let left = |feed: &Feed| {
        let eta = feed.snapshot().goals[0].eta.clone()?;
        Some((eta.elapsed_s, eta.max_s))
    };
    let mut feed = start(&db);
    step(&db, &mut feed, NOW + 300.0);
    assert_eq!(left(&feed), Some((300, Some(1500))));

    // The person pauses for a night, with the first card in review.
    db.attempt("A00001", "C00001", NOW, Some(NOW + 300.0));
    state(&db, "C00001", "judging");
    let pause = |value: &str| {
        let sql = format!("INSERT OR REPLACE INTO kv VALUES ('paused', '{value}', 1.0)");
        set(&db, &sql);
    };
    pause(r#"{"since": 1.0}"#);
    step(&db, &mut feed, NOW + 360.0);
    assert_eq!(left(&feed), None);
    pause("false");
    step(&db, &mut feed, NOW + 36_000.0);
    assert_eq!(left(&feed), Some((36_000, Some(1800))));
    let card = feed.snapshot().cards[0].eta.clone().expect("in review");
    assert_eq!((card.elapsed_s, card.max_s), (0, Some(600)));

    // One card is done four minutes later.
    db.conn
        .execute(
            "UPDATE cards SET state = 'merged', updated_at = ? WHERE id = 'C00001'",
            [NOW + 36_240.0],
        )
        .expect("merged");
    step(&db, &mut feed, NOW + 36_300.0);
    assert_eq!(left(&feed), Some((36_300, Some(1140))));

    // With no card left there is nothing the records of a card could tell.
    set(&db, "UPDATE cards SET state = 'merged'");
    step(&db, &mut feed, NOW + 36_360.0);
    assert_eq!(left(&feed), None);
}

/// §27.6: what finished is told once, by the refresh that first sees it.
#[test]
fn a_merge_a_proof_a_preview_and_a_briefing_are_each_told_once() {
    let mut db = db();
    db.goal("G1", "active", "Goal");
    db.card("C00001", "G1", "merging", None, 50.0);
    set(&db, "UPDATE cards SET milestone = 'M1' WHERE id = 'C00001'");
    set(&db, "UPDATE goals SET phase = 'running' WHERE id = 'G1'");
    let mut feed = start(&db);
    let told = |events: &[UxEvent]| -> Vec<String> {
        let signal = |k: &String| {
            [
                "merged",
                "proof_ready",
                "m1_preview_ready",
                "briefing_ready",
                "banner",
            ]
            .contains(&k.as_str())
        };
        kinds(events).into_iter().filter(signal).collect()
    };

    db.merge("M1", "C00001", 60.0);
    set(&db, "UPDATE merges SET candidate_sha = '3f2a1c9e4b7d'");
    state(&db, "C00001", "merged");
    let events = step(&db, &mut feed, NOW + 1.0);
    assert_eq!(told(&events), ["merged"]);
    let merged = UxEventBody::Merged {
        merge_id: "M1".to_owned(),
        card_id: "C00001".to_owned(),
        goal_id: "G1".to_owned(),
        repo_id: "R00001".to_owned(),
        short_sha: "3f2a1c9".to_owned(),
    };
    assert_eq!(events[0].body, merged);

    set(
        &db,
        "INSERT INTO proof_bundles (id, goal_id, milestone, sha, playbook, created_at) \
         VALUES ('G1-M1-1', 'G1', 'M1', '3f2a1c9e4b7d', 'feature', 70.0)",
    );
    let message = r#"{"key":"brief.item.m1_preview","args":{},"text_args":{}}"#;
    db.conn
        .execute(
            "INSERT INTO proof_artifacts (bundle_id, proof_id, kind, title_json, how_json, \
             required, status, flaky, sha, created_at) VALUES ('G1-M1-1', 'p1', \
             'cli_transcript', ?1, ?1, 1, 'pass', 0, '3f2a1c9e4b7d', 70.0)",
            [message],
        )
        .expect("artifact");
    let events = step(&db, &mut feed, NOW + 2.0);
    assert_eq!(told(&events), ["proof_ready"]);

    let folder = tempfile::tempdir().expect("tempdir");
    let preview = serde_json::json!({
        "bundle_id": "G1-M1-1", "created_at": 80.0, "folder": folder.path(), "made": "",
        "run": {"argv": ["python", "-m", "notes"], "cwd": ".", "env": [], "timeout_s": 60,
            "display": "python -m notes"},
    });
    db.conn
        .execute(
            "INSERT INTO kv (key, value, updated_at) VALUES ('goal:G1:m1_preview', ?, 80.0)",
            [preview.to_string()],
        )
        .expect("preview");
    let events = step(&db, &mut feed, NOW + 3.0);
    assert_eq!(told(&events), ["m1_preview_ready"]);
    let UxEventBody::M1PreviewReady { preview, .. } = &events[0].body else {
        panic!("{:?}", events[0].body)
    };
    assert_eq!(preview.path_display, folder.path().to_str().unwrap());
    let proof = preview.proof.as_ref().expect("its proof");
    assert_eq!(proof.bundle_id, "G1-M1-1");

    uxview::briefing::generate_goal_done_briefing(&mut db.conn, None, "G1", 0.7, NOW + 4.0)
        .expect("briefing")
        .expect("a briefing");
    let events = step(&db, &mut feed, NOW + 4.0);
    assert_eq!(told(&events), ["briefing_ready", "banner"]);
    assert_eq!(feed.snapshot().unread_briefings, 1);
    assert_eq!(feed.snapshot().banners[0].banner_id, "briefing:B1");

    // Nothing is told again, by this feed or by the one of the next manager.
    db.goal("G00002", "active", "Other");
    assert_eq!(told(&step(&db, &mut feed, NOW + 5.0)), [""; 0]);
    let mut feed = start(&db);
    db.goal("G00003", "active", "Other");
    assert_eq!(told(&step(&db, &mut feed, NOW + 6.0)), [""; 0]);
}

/// What no event carries asks for a new snapshot, after what finished was told.
#[test]
fn a_merge_beside_a_change_no_event_carries_is_still_told() {
    let db = db();
    for (id, card) in [("G1", "C00001"), ("G2", "C00002")] {
        db.goal(id, "active", "Goal");
        db.card(card, id, "merging", None, 50.0);
    }
    let mut feed = start(&db);
    db.merge("M1", "C00001", 60.0);
    set(&db, "UPDATE merges SET candidate_sha = '3f2a1c9e4b7d'");
    state(&db, "C00001", "merged");
    set(&db, "UPDATE goals SET state = 'someday' WHERE id = 'G2'");
    feed.refresh(&db.conn, &facts(), NOW + 1.0)
        .expect("refresh");
    let Catchup::Events(events) = feed.since(0) else {
        panic!("one refresh behind")
    };
    assert_eq!(kinds(&events), ["merged", "resync_required"]);
    assert_eq!(feed.seq(), 2);
}

/// A new banner goes last on the screens, so the feed keeps the ones they have in their places,
/// and one that is gone leaves without a new snapshot.
#[test]
fn banners_come_and_go_as_events() {
    let mut db = db();
    db.goal("G1", "active", "Goal");
    db.card("C00001", "G1", "merged", None, 50.0);
    set(&db, "UPDATE goals SET phase = 'running' WHERE id = 'G1'");
    let mut feed = start(&db);
    let ids = |feed: &Feed| -> Vec<String> {
        let banners = feed.snapshot().banners.iter();
        banners.map(|b| b.banner_id.clone()).collect()
    };
    let receipt = orch_contract::Banner {
        banner_id: "receipt:1".to_owned(),
        kind: "receipt".to_owned(),
        message: orch_contract::MessageRef {
            key: MessageKey::BriefBannerAway,
            args: Default::default(),
            text_args: Default::default(),
        },
        expires_at: Some(NOW + 10.0),
    };
    feed.emit(vec![UxEventBody::Banner { banner: receipt }], NOW + 1.0);
    uxview::briefing::generate_goal_done_briefing(&mut db.conn, None, "G1", 0.7, NOW + 2.0)
        .expect("briefing")
        .expect("a briefing");
    step(&db, &mut feed, NOW + 2.0);
    assert_eq!(ids(&feed), ["receipt:1", "briefing:B1"]);

    // The receipt ends at its time, beside a change of something else.
    db.goal("G00002", "active", "Other");
    step(&db, &mut feed, NOW + 11.0);
    assert_eq!(ids(&feed), ["briefing:B1"]);
}
