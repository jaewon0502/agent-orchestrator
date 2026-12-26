//! What becomes of the sentences a person sends about a running goal (§25.5).

use super::*;
use crate::human::server::ServerOptions;
use crate::manager::local::test_python::python;

const GOAL: &str = "G2";

impl Room {
    /// The person sends `text` about the goal. Gives its receipt.
    pub(super) fn says(&mut self, text: &str) -> String {
        let params = ActionParams::FeedbackSubmit {
            goal_id: self.goal.clone(),
            text: text.into(),
        };
        let done = self.send_to(&Board::new(), text, None, params);
        assert_eq!(done.status, ActionStatus::Done);
        done.receipt.unwrap().receipt_id
    }

    pub(super) fn became(&self, receipt: &str) -> (String, Vec<String>) {
        let all = v4::list_feedbacks(&self.db, GOAL).unwrap();
        let f = all.into_iter().find(|f| f.id == receipt).unwrap();
        (f.state, f.affected_cards)
    }

    fn row(&self, slug: &str) -> read::CardRow {
        let of_goal = read::CardFilter {
            goal_id: Some(GOAL),
            ..Default::default()
        };
        let cards = read::list_cards(&self.db, of_goal).unwrap();
        cards.into_iter().find(|c| c.slug == slug).unwrap()
    }

    fn put(&self, slug: &str, state: &str) -> Test {
        let sql = "UPDATE cards SET state = ?2 WHERE slug = ?1";
        assert_eq!(self.db.execute(sql, [slug, state])?, 1);
        Ok(())
    }

    /// What the log says of feedback that was kept.
    fn kept(&self) -> Test<Vec<(String, String)>> {
        let mut q = self.db.prepare(
            "SELECT json_extract(payload, '$.why'), json_extract(payload, '$.text') FROM events
             WHERE json_extract(payload, '$.reason') = 'feedback kept for a later goal'
             ORDER BY n",
        )?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }
}

pub(super) fn answer(cards: &[serde_json::Value], taken: &[(&str, &[&str])]) -> String {
    let taken: Vec<_> = taken
        .iter()
        .map(|(id, cards)| json!({"id": id, "cards": cards}))
        .collect();
    json!({"cards": cards, "feedback": taken}).to_string()
}

/// The calls made for feedback.
pub(super) fn calls(script: &Script) -> Vec<String> {
    let mut asked = script.asked();
    asked.retain(|p| p.contains(" from=feedback>>"));
    asked
}

fn said(script: &Script, text: &str) {
    script.answers.lock().unwrap().clear();
    script.say(text);
}

fn screens() -> ServerOptions {
    let verdict = || PeerVerdict {
        level: PeerLevel::Operate,
        reasons: Vec::new(),
        agent: None,
    };
    ServerOptions::new(Arc::new(move |_| PeerContext::new(None, verdict())))
}

fn banners(resident: &Resident<'_, Nothing>) -> Vec<MessageKey> {
    let shown = resident.shown().unwrap().banners;
    let receipts = shown.into_iter().filter(|b| b.kind == "receipt");
    receipts.map(|b| b.message.key).collect()
}

#[test]
fn one_call_turns_the_waiting_feedback_into_changed_and_new_cards() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    // A manager steps a running goal only with an interpreter that has pytest.
    let Some(python) = python() else {
        return Ok(());
    };
    room.python = python.to_path_buf();
    let before = room.row("whole-test");
    let first = room.says("Give the notes colours");
    let second = room.says("Show the colours in the whole test too");
    let mut whole = card("whole-test", "test", "M3", "whole-test", true);
    whole["instructions"] = json!("Show the coloured notes");
    let mut colour = card("colour", "build", "M2", "colour-test", false);
    colour["depends_on"] = json!(["colour-test", "add"]);
    script.say(&answer(
        &[
            whole,
            card("colour-test", "test", "M2", "colour-test", true),
            colour,
        ],
        &[
            (&first, &["colour-test", "colour"]),
            (&second, &["whole-test"]),
        ],
    ));
    let spent = |room: &Room| -> Test<i64> {
        let sql = "SELECT count(*) FROM ledger WHERE goal_id = ?1 AND role_tag = 'plan'";
        Ok(room.db.query_row(sql, [GOAL], |r| r.get(0))?)
    };
    let paid = spent(&room)?;
    {
        let mut measure = || None;
        let mut resident = open(&room, &mut measure, &script);
        resident.serve_humans(screens())?;
        // The feedback came before this manager.
        assert_eq!(banners(&resident), [MessageKey::ReceiptReceived; 2]);
        settle(&mut resident);
        assert_eq!(banners(&resident), [MessageKey::ReceiptApplied; 2]);
    }
    let asked = calls(&script);
    assert_eq!(asked.len(), 1, "one call for both");
    let feedback = asked[0].split(" from=feedback>>\n").collect::<Vec<_>>();
    assert_eq!(feedback.len(), 3);
    assert!(feedback[1].contains("Give the notes colours"));
    assert!(feedback[2].contains("the whole test too"));
    assert_eq!(spent(&room)?, paid + 1);

    let after = room.row("whole-test");
    assert_eq!(after.spec["instructions"], "Show the coloured notes");
    assert_eq!(after.spec["end_to_end"], true);
    assert_eq!(
        (&after.id, &after.lineage_id),
        (&before.id, &before.lineage_id)
    );
    let (test, build) = (room.row("colour-test"), room.row("colour"));
    assert_eq!(test.spec["end_to_end"], false, "the goal has its one");
    assert_eq!(
        read::card_dependencies(&room.db, &build.id)?,
        [test.id.clone(), room.row("add").id]
    );
    let milestone: Option<String> = room.db.query_row(
        "SELECT milestone FROM cards WHERE id = ?1",
        [&build.id],
        |r| r.get(0),
    )?;
    assert_eq!(milestone.as_deref(), Some("M2"));
    assert_eq!(
        room.became(&first),
        ("applied".into(), vec![test.id, build.id])
    );
    assert_eq!(room.became(&second), ("applied".into(), vec![after.id]));

    run_until_settled(&room, &script);
    assert_eq!(calls(&script).len(), 1, "handled once");
    Ok(())
}

/// §25.5: a started card is left alone, and the receipt names the ones that run on.
#[test]
fn feedback_leaves_started_cards_and_their_tests_alone() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    room.put("add-test", "pinned")?;
    let id = room.says("Accept notes without a text");
    // The tests of the open build are written: neither others nor fewer are taken.
    let mut weaker = card("add", "build", "M1", "add-test", false);
    weaker["tests"]["test_ids"] = json!(["tests/test_add_test.py::test_other"]);
    script.say(&answer(&[weaker], &[(&id, &["add"])]));
    // The test card itself has started.
    let again = card("add-test", "test", "M1", "add-test", false);
    script.say(&answer(&[again], &[(&id, &["add-test"])]));
    let mut build = card("add", "build", "M1", "add-test", false);
    build["instructions"] = json!("Take empty notes");
    script.say(&answer(&[build], &[(&id, &["add"])]));
    let tests = |room: &Room| {
        let spec = room.row("add").spec;
        (spec["acceptance"].clone(), spec["done_criteria"].clone())
    };
    let (before, pinned) = (tests(&room), room.row("add-test"));
    prove(&mut room, &script);
    let asked = calls(&script);
    assert_eq!(asked.len(), 3);
    assert!(asked[1].contains("add keeps its tests: they are fixed"));
    assert!(asked[2].contains("slug_taken at cards.add-test"));
    assert_eq!(room.row("add").spec["instructions"], "Take empty notes");
    assert_eq!(tests(&room), before);
    assert_eq!(room.row("add-test"), pinned);
    assert_eq!(
        room.became(&id),
        ("applied".into(), vec![room.row("add").id])
    );
    Ok(())
}

#[test]
fn feedback_no_waiting_card_can_take_is_kept_without_a_call() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    for (slug, state) in [
        ("add-test", "pinned"),
        ("add", "running"),
        ("whole-test", "held"),
    ] {
        room.put(slug, state)?;
    }
    let id = room.says("Make it blue");
    prove(&mut room, &script);
    assert!(calls(&script).is_empty());
    assert_eq!(room.became(&id), ("archived".into(), vec![]));
    let why = "no waiting card can take it in".to_owned();
    assert_eq!(room.kept()?, [(why, "Make it blue".to_owned())]);
    Ok(())
}

/// Its cards are merged, but a failed proof holds its briefing back: the person sees it running and
/// can write about it.
#[test]
fn feedback_on_a_goal_that_waits_for_its_briefing_is_kept() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    room.python_prints("nothing")?;
    room.merge(None, 20.0)?;
    prove(&mut room, &script);
    assert_eq!(room.rows(), [TodoKind::ProofFailed]);
    let id = room.says("This proof is wrong");
    prove(&mut room, &script);
    assert!(calls(&script).is_empty());
    assert_eq!(room.became(&id), ("archived".into(), vec![]));
    assert_eq!(room.rows(), [TodoKind::ProofFailed]);

    room.db
        .execute("UPDATE goals SET phase = 'briefing' WHERE id = 'G2'", [])?;
    let late = crate::feedback::submit_feedback(&mut room.db, GOAL, "And blue", 30.0)?;
    assert_eq!(late, crate::feedback::SubmitOutcome::GoalNotActive);
    Ok(())
}

/// A held card belongs to the person: its test card stays too, and the rest can still change.
#[test]
fn feedback_goes_past_a_held_card_and_its_tests() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    room.put("add", "held")?;
    let id = room.says("Make it blue");
    let mut whole = card("whole-test", "test", "M3", "whole-test", true);
    whole["instructions"] = json!("Look for blue");
    script.say(&answer(&[whole], &[(&id, &["whole-test", "whole-test"])]));
    let before = (room.row("add"), room.row("add-test"));
    prove(&mut room, &script);
    assert_eq!(calls(&script).len(), 1);
    let whole = room.row("whole-test").id;
    assert_eq!(room.became(&id), ("applied".into(), vec![whole]));
    assert_eq!((room.row("add"), room.row("add-test")), before);
    Ok(())
}

/// An answer the engine cannot use costs a few calls, and never the person's words.
#[test]
fn feedback_the_planner_makes_nothing_of_is_kept_for_a_later_goal() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    let id = room.says("Make it blue");
    script.say("I would rather talk about this.");
    script.say(&answer(&[], &[]));
    let same = card("whole-test", "test", "M3", "whole-test", true);
    script.say(&answer(&[same], &[(&id, &["whole-test"])]));
    let before = room.row("whole-test");
    prove(&mut room, &script);
    let asked = calls(&script);
    assert_eq!(asked.len(), 3);
    assert!(asked[2].contains(&format!("{id} needs exactly one entry")));
    assert_eq!(room.row("whole-test"), before);
    assert_eq!(room.became(&id), ("archived".into(), vec![]));
    let why = "no usable answer of the planner".to_owned();
    assert_eq!(room.kept()?, [(why, "Make it blue".to_owned())]);

    // One the planner has no use for is kept at once, beside one it takes in.
    let (moon, blue) = (room.says("Fly to the moon"), room.says("Use blue"));
    let mut whole = card("whole-test", "test", "M3", "whole-test", true);
    whole["instructions"] = json!("Look for blue");
    said(
        &script,
        &answer(&[whole], &[(&moon, &[]), (&blue, &["whole-test"])]),
    );
    prove(&mut room, &script);
    assert_eq!(calls(&script).len(), 4);
    assert_eq!(room.became(&moon).0, "archived");
    assert_eq!(room.became(&blue).0, "applied");
    Ok(())
}

#[test]
fn feedback_waits_while_the_queue_is_paused_and_before_the_launch() -> Test {
    let script = Script::new(&[NO_QUESTIONS, &design("Notes")]);
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let id = room.says("Use blue");
    run_until_settled(&room, &script);
    room.confirm();
    script.say(&cards());
    run_until_settled(&room, &script);
    session::launch_goal(&mut room.db, &room.goal, LaunchMode::Now, 10.0)
        .map_err(|e| format!("{e:?}"))?;
    orch_store::write(&mut room.db, |tx| {
        crate::control::pause(tx, 11.0).map_err(|_| orch_store::StoreError::Invalid("pause"))
    })?;
    run_until_settled(&room, &script);
    assert!(calls(&script).is_empty());
    assert_eq!(room.became(&id).0, "received");
    // A manager steps a running goal only with an interpreter that has pytest.
    let Some(python) = python() else {
        return Ok(());
    };
    room.python = python.to_path_buf();

    orch_store::write(&mut room.db, |tx| {
        crate::control::resume(tx, "all", None, 12.0)
            .map_err(|_| orch_store::StoreError::Invalid("resume"))
    })?;
    script.say(&answer(&[], &[(&id, &[])]));
    run_until_settled(&room, &script);
    assert_eq!(calls(&script).len(), 1);
    Ok(())
}

/// The manager ends during the call. The next one asks about the same feedback again, and what
/// came in meanwhile waits for a call of its own.
#[test]
fn feedback_is_handled_once_by_the_manager_that_comes_after_a_stop() -> Test {
    let mut script = Script::default();
    let mut room = Room::launched(&script)?;
    // A manager steps a running goal only with an interpreter that has pytest.
    let Some(python) = python() else {
        return Ok(());
    };
    room.python = python.to_path_buf();
    script.waits = true;
    let first = room.says("Use blue");
    {
        let mut db = orch_store::open(room.paths.db())?;
        let mut measure = || None;
        let mut resident = open(&room, &mut measure, &script);
        while calls(&script).is_empty() {
            resident.step(&mut Nothing::default())?;
            std::thread::sleep(Duration::from_millis(1));
        }
        let later = crate::feedback::submit_feedback(&mut db, GOAL, "Use red", 11.0)?;
        assert!(matches!(later, crate::feedback::SubmitOutcome::Accepted(_)));
        resident.request_stop();
        while resident.step(&mut Nothing::default())? != Tick::Stopped {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    assert_eq!(room.became(&first).0, "received");
    let whole = |text: &str| {
        let mut whole = card("whole-test", "test", "M3", "whole-test", true);
        whole["instructions"] = json!(text);
        whole
    };
    script.say(&answer(&[whole("Blue")], &[("F1", &["whole-test"])]));
    script.say(&answer(&[whole("Red")], &[("F2", &["whole-test"])]));
    run_until_settled(&room, &script);
    let asked = calls(&script);
    assert_eq!(asked.len(), 3);
    assert!(asked[1].contains("Use blue") && !asked[1].contains("Use red"));
    let of_third = asked[2].split(" from=feedback>>").nth(1).unwrap();
    assert!(of_third.contains("Use red") && !of_third.contains("Use blue"));
    assert_eq!(room.row("whole-test").spec["instructions"], "Red");
    assert_eq!(room.became("F2").0, "applied");
    Ok(())
}

/// Feedback asks for more tests or for other things to be shown, never for less: only the person
/// lowers what shows a card done (§27.8 rule 5). The finish briefing lists what was added.
#[test]
fn feedback_adds_tests_and_takes_none_away() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    room.db.execute(
        "UPDATE cards SET spec = \
             json_set(spec, '$.done_criteria[1]', json('{\"proof\": \"m1-cli-1\"}')) \
         WHERE slug = 'add'",
        [],
    )?;
    let id = room.says("Leave the second check out");
    let whole = |ids: &[&str]| {
        let mut whole = card("whole-test", "test", "M3", "whole-test", true);
        whole["tests"]["test_ids"] = json!(ids);
        whole
    };
    let (old, new) = (
        "tests/test_whole_test.py::test_it",
        "tests/test_whole_test.py::test_other",
    );
    script.say(&answer(&[whole(&[new])], &[(&id, &["whole-test"])]));
    // The test card of `add` has not started, and its proof is still not for the planner to drop.
    let mut unproved = card("add", "build", "M1", "add-test", false);
    unproved["instructions"] = json!("Do it faster");
    script.say(&answer(&[unproved], &[(&id, &["add"])]));
    script.say(&answer(&[whole(&[old, new])], &[(&id, &["whole-test"])]));
    let add = room.row("add");
    prove(&mut room, &script);
    let asked = calls(&script);
    assert_eq!(asked.len(), 3);
    assert!(asked[1].contains("whole-test keeps every test id and proof"));
    assert!(asked[2].contains("add keeps every test id and proof"));
    assert_eq!(room.became(&id).0, "applied");
    assert_eq!(room.row("add"), add);
    let criteria = &room.row("whole-test").spec["done_criteria"];
    assert_eq!(criteria.as_array().map(Vec::len), Some(1), "{criteria}");
    assert_eq!(criteria[0]["expect"]["tests_min"], 2);
    let made =
        crate::uxview::briefing::generate_goal_done_briefing(&mut room.db, None, GOAL, 0.7, 30.0)?;
    let changed = made.ok_or("no briefing")?.amendments;
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].card_id, room.row("whole-test").id);
    let how = (changed[0].kind.as_str(), changed[0].decided_by.as_str());
    assert_eq!(how, ("strengthen", "auto"));
    Ok(())
}

#[test]
fn feedback_that_waits_for_an_account_says_so() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    let id = room.says("Give the notes colours");
    room.exhaust(500.0)?;
    prove(&mut room, &script);
    assert_eq!(room.became(&id).0, "received");
    let rows = room.decide_now();
    let titles: Vec<_> = rows.iter().map(|i| i.title.key).collect();
    assert_eq!(titles, [MessageKey::TodoPhase0WaitingNoRouteTitle]);
    Ok(())
}

/// The changed cards run on `main`. Without it the planner would get an empty folder, and nothing
/// would hold its paths against the files there.
#[test]
fn feedback_is_not_planned_while_main_cannot_be_read() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    let id = room.says("Give the notes colours");
    let mut whole = card("whole-test", "test", "M3", "whole-test", true);
    whole["instructions"] = json!("Show the coloured notes");
    script.say(&answer(&[whole], &[(&id, &["whole-test"])]));
    let (git, main) = room.lose_main()?;
    let before = room.row("whole-test");
    let mut planning = Planning::default();
    planning.connect(Box::new(script.clone()));
    let mut at = |room: &mut Room, now| {
        room.clock.0.set(now);
        go_on(room, &mut Proofs::default(), &mut planning);
    };
    for now in [21.0, 82.0, 143.0] {
        assert!(!crate::control::repository_changed(&room.db)?);
        at(&mut room, now);
        assert!(calls(&script).is_empty(), "at {now}");
        assert_eq!(room.became(&id).0, "received");
        assert_eq!(room.row("whole-test"), before);
    }
    assert!(crate::control::repository_changed(&room.db)?);

    git.set_ref(crate::mergeq::MAIN_REF, &main)?;
    at(&mut room, 204.0);
    assert_eq!(calls(&script).len(), 1);
    let tree = script.trees.lock().unwrap().last().cloned().flatten();
    assert_eq!(tree, Some(git.tree_of(&main)?));
    assert_eq!(room.became(&id), ("applied".into(), vec![before.id]));
    Ok(())
}

/// A criterion of the person's own card file outlives a change of the tests.
#[test]
fn feedback_keeps_a_criterion_its_new_tests_do_not_cover() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    room.db.execute(
        "UPDATE cards SET spec = json_set(spec, '$.done_criteria[0].expect.tests_min', 7) \
         WHERE slug = 'whole-test'",
        [],
    )?;
    let own = room.row("whole-test").spec["done_criteria"][0].clone();
    let id = room.says("Show the colours too");
    let mut whole = card("whole-test", "test", "M3", "whole-test", true);
    let ids = ["test_it", "test_blue"].map(|t| format!("tests/test_whole_test.py::{t}"));
    whole["tests"]["test_ids"] = json!(ids);
    script.say(&answer(&[whole], &[(&id, &["whole-test"])]));
    prove(&mut room, &script);
    let criteria = &room.row("whole-test").spec["done_criteria"];
    assert!(criteria.as_array().unwrap().contains(&own), "{criteria}");
    Ok(())
}

/// The worker and the judge of a card read the feedback as they read the design it changes. A
/// card that was under way when it came is still judged by what it was given.
#[test]
fn the_brief_puts_feedback_ahead_of_the_design_for_the_cards_it_reaches() -> Test {
    let script = Script::default();
    let mut room = Room::launched_with_an_answer(&script)?;
    room.put("add-test", "pinned")?;
    room.put("add", "running")?;
    for text in ["Make the notes blue", "No, make them green"] {
        let id = room.says(text);
        let mut whole = card("whole-test", "test", "M3", "whole-test", true);
        whole["instructions"] = json!(text);
        script.say(&answer(&[whole], &[(&id, &["whole-test"])]));
        prove(&mut room, &script);
        assert_eq!(room.became(&id).0, "applied");
    }
    let later = room.says("Fly to the moon");
    script.say(&answer(&[], &[(&later, &[])]));
    prove(&mut room, &script);

    let of = |slug: &str| room.brief_for(&room.row(slug).id);
    let brief = of("whole-test");
    let green = at(&brief, "Feedback: No, make them green");
    let blue = at(&brief, "Feedback: Make the notes blue");
    assert!(green < blue && blue < at(&brief, KEPT) && blue < at(&brief, "Result: Notes"));
    assert!(!brief.contains("moon"), "it was not taken in");
    assert!(!of("add").contains("Feedback"), "{}", of("add"));
    // A card made later is told, and so is the next planning call.
    assert!(room.brief_for("C99999").contains("No, make them green"));
    let asked = calls(&script);
    assert!(!asked[0].contains(" from=taken-feedback>>"));
    assert!(asked[2].contains(" from=taken-feedback>>"));
    Ok(())
}

/// The planner sees every word it answers for, and every card it may replace.
#[test]
fn feedback_and_the_open_cards_reach_the_planner_uncut() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    // Three bytes a character, as Korean has.
    let long = "\u{3042}".repeat(19_000);
    for slug in ["add-test", "add", "whole-test"] {
        let sql = "UPDATE cards SET spec = json_set(spec, '$.instructions', ?2) WHERE slug = ?1";
        room.db
            .execute(sql, [slug, &format!("{long} end of {slug}")])?;
    }
    let first = room.says(&format!("{long}{long} and a search"));
    let second = room.says("Use blue");
    script.say(&answer(&[], &[(&first, &[])]));
    script.say(&answer(&[], &[(&second, &[])]));
    prove(&mut room, &script);
    let asked = calls(&script);
    assert_eq!(asked.len(), 2);
    for part in [
        "and a search",
        "end of add-test",
        "end of add\"",
        "end of whole-test",
    ] {
        assert!(asked[0].contains(part), "{part}");
    }
    assert!(!asked[0].contains("Use blue"), "it has a call of its own");
    Ok(())
}

/// One of two builds with the same test card is held. The test card stays as that build knows
/// it, and everything else can change.
#[test]
fn feedback_goes_past_a_test_card_that_a_held_build_shares() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    let id = room.says("Accept long notes");
    let mut tests = card("add-test", "test", "M1", "add-test", false);
    let files = ["tests/test_add_test.py", "tests/test_long.py"];
    let ids = files.map(|f| format!("{f}::test_it"));
    tests["owns_paths"] = json!(files);
    tests["tests"] = json!({"card": "add-test", "paths": files, "test_ids": ids});
    let mut long = card("long", "build", "M1", "add-test", false);
    long["tests"] = json!({"card": "add-test", "paths": [files[1]], "test_ids": [ids[1]]});
    script.say(&answer(&[tests, long], &[(&id, &["add-test", "long"])]));
    prove(&mut room, &script);
    assert_eq!(room.became(&id).0, "applied");

    room.put("long", "held")?;
    let id = room.says("Use blue");
    let mut add = card("add", "build", "M1", "add-test", false);
    add["instructions"] = json!("Blue notes");
    script.say(&answer(&[add], &[(&id, &["add"])]));
    let shared = room.row("add-test");
    prove(&mut room, &script);
    assert_eq!(calls(&script).len(), 2);
    assert_eq!(room.became(&id).0, "applied");
    assert_eq!(room.row("add").spec["instructions"], "Blue notes");
    assert_eq!(room.row("add-test"), shared);
    Ok(())
}

/// A held card can wait for an open one: a new card between the two may not close the circle.
#[test]
fn feedback_makes_no_circle_through_a_held_card() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    let whole = room.row("whole-test").id;
    room.db.execute(
        "UPDATE cards SET spec = json_set(spec, '$.depends_on', json_array(?1)) WHERE slug = 'add'",
        [&whole],
    )?;
    room.put("add", "held")?;
    let id = room.says("Use blue");
    let plan = |whole_waits_for: &[&str]| {
        let mut whole = card("whole-test", "test", "M3", "whole-test", true);
        whole["instructions"] = json!("Look for blue");
        whole["depends_on"] = json!(whole_waits_for);
        let mut colour = card("colour", "build", "M2", "colour-test", false);
        colour["depends_on"] = json!(["colour-test", "add"]);
        let test = card("colour-test", "test", "M2", "colour-test", false);
        let all: &[&str] = &["whole-test", "colour-test", "colour"];
        answer(&[whole, test, colour], &[(&id, all)])
    };
    script.say(&plan(&["colour"]));
    script.say(&plan(&[]));
    prove(&mut room, &script);
    let asked = calls(&script);
    assert_eq!(asked.len(), 2);
    let started = asked[0].split(" from=started-cards>>").nth(1).unwrap();
    let started = started.split("<<end-untrusted").next().unwrap();
    assert!(started.contains("\"depends_on\"") && started.contains("\"whole-test\""));
    assert!(asked[1].contains("cycle at cards"), "{}", asked[1]);
    assert_eq!(room.became(&id).0, "applied");
    Ok(())
}
