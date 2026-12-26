//! The new plan after a premise review (§25.5 U54), from the end of the review on.

use orch_contract::{ActivityVerb, Counterexample, DisplayText, PremiseBroken};

use super::feedback::{answer, calls};
use super::*;
use crate::hold_actions::{accept_replan, premise_report, retry_with_hint};
use crate::manager::codec::card_from_row;
use crate::manager::premise;
use crate::model::Card;

const ADD: &str = "C00003";
const ADD_TEST: &str = "tests/test_add_test.py::test_it";

fn words(text: &str) -> DisplayText {
    DisplayText::new(text, TextOrigin::Worker)
}

fn said(argv: &[&str], observed: &str) -> PremiseBroken {
    PremiseBroken {
        premise: words("The note is kept in a cookie"),
        evidence: words("tests/test_add_test.py reads a header"),
        proposal: words("Keep it in a header"),
        counterexample: (!argv.is_empty()).then(|| Counterexample {
            argv: argv.iter().map(|a| (*a).to_owned()).collect(),
            observed: words(observed),
            required: words("a header"),
            reproduced: None,
        }),
        weakens_acceptance: false,
    }
}

/// The build `add` once more, under another name, with the tests it had.
fn again(slug: &str) -> serde_json::Value {
    let mut card = card(slug, "build", "M2", "add-test", false);
    card["instructions"] = json!("Keep the note in a header");
    card
}

/// A new test of its own, so the one there is goes.
fn other_tests() -> serde_json::Value {
    json!({"cards": [
        card("header-test", "test", "M1", "header-test", false),
        card("header", "build", "M1", "header-test", false),
    ]})
}

/// New cards for both, with the ids of the tests as they were: nothing is asked for less.
fn with_the_old_tests() -> serde_json::Value {
    let mut new = other_tests();
    for card in new["cards"].as_array_mut().unwrap() {
        card["tests"]["paths"] = json!(["tests/test_add_test.py"]);
        card["tests"]["test_ids"] = json!([ADD_TEST]);
    }
    new["cards"][0]["owns_paths"] = json!(["tests/test_add_test.py"]);
    new
}

fn plan(cards: &[serde_json::Value]) -> String {
    json!({ "cards": cards }).to_string()
}

impl Room {
    fn cards(&self) -> Vec<read::CardRow> {
        read::list_cards(&self.db, read::CardFilter::default()).unwrap()
    }

    fn named(&self, slug: &str) -> read::CardRow {
        let mut cards = self.cards().into_iter();
        cards.find(|c| c.slug == slug).unwrap()
    }

    fn model(&self) -> Vec<Card> {
        self.cards()
            .iter()
            .map(|c| card_from_row(c).unwrap())
            .collect()
    }

    /// The tests of `add` are pinned and its third attempt, a review, says that a premise is
    /// broken.
    fn reviewed(script: &Script, mode: &str, said: &PremiseBroken) -> Test<Self> {
        let mut room = Self::launched(script)?;
        room.db
            .execute("UPDATE goals SET approval_mode = ?1", [mode])?;
        room.db.execute(
            "UPDATE cards SET state = 'pinned', acceptance_ref = 'refs/x' WHERE slug = 'add-test'",
            [],
        )?;
        room.db.execute(
            "UPDATE lineages SET strikes = 2 WHERE id = ?1",
            [&room.named("add").lineage_id],
        )?;
        room.breaks(ADD, "A00003", said)?;
        script.asked.lock().unwrap().clear();
        Ok(room)
    }

    /// The review `attempt` of `card` ends with `said`.
    fn breaks(&mut self, card: &str, attempt: &str, said: &PremiseBroken) -> Test {
        let git = crate::manager::runtime::registered(&self.paths, &self.db, "R1")
            .map_err(|_| "no repository")?;
        let tree = main_tree(&git).ok_or("no main")?;
        let (cards, now) = (self.model(), self.clock.now());
        let card = cards.iter().find(|c| c.id == card).ok_or("no card")?;
        orch_store::write(&mut self.db, |tx| {
            tx.execute(
                "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, \
                     base_sha, start_tree, started_at, ended_at, outcome, mode) \
                 SELECT ?1, ?2, ?3, 'build', id, 'local', 'b', ?4, ?5, ?5, 'task_fail', \
                     'premise_review' FROM offerings LIMIT 1",
                (attempt, &card.id, &card.lineage_id, &tree, now),
            )?;
            let why = "premise broken: The note is kept in a cookie";
            premise::broken(tx, card, &cards, attempt, said, why, now)
        })?;
        Ok(())
    }

    fn line(&self, card: &str) -> Option<(ActivityVerb, Option<MessageKey>)> {
        let facts = EngineFacts::new("run", 1.0);
        let snap =
            crate::uxview::explained(&self.db, &facts, self.clock.now(), &mut Default::default())
                .unwrap();
        let card = snap.cards.into_iter().find(|c| c.card_id == card)?;
        let line = card.activity?;
        Some((line.verb, line.stage.map(|s| s.key)))
    }

    /// Who decided about each change of the request, and whether it asks for less.
    fn changes(&self) -> Vec<(String, String)> {
        let sql = "SELECT json_extract(payload, '$.change.by'), \
                   json_extract(payload, '$.change.kind') FROM events WHERE kind = 'unheld'";
        let mut stmt = self.db.prepare(sql).unwrap();
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        rows.collect::<std::result::Result<_, _>>().unwrap()
    }
}

#[test]
fn a_broken_premise_brings_a_plan_that_the_person_takes_on_the_row_of_the_card() -> Test {
    let script = Script::default();
    let mut room = Room::reviewed(&script, "review_important", &said(&[], ""))?;
    let (held, now) = (room.named("add"), room.clock.now());
    assert_eq!(
        (held.id.as_str(), held.state.as_str(), held.hold_kind),
        (ADD, "held", Some("strikes".to_owned()))
    );
    // The person sees at once why it is held, and that a plan is on its way.
    let row = &room.decide_now()[0];
    assert_eq!(row.title.key, MessageKey::TodoUnholdPremiseTitle);
    let report = row.premise_report.clone().ok_or("no report")?;
    assert_eq!(report.premise.text(), "The note is kept in a cookie");
    assert_eq!(report.premise.origin(), TextOrigin::Worker);
    assert!(report.reviewer.is_some() && report.replan.is_none());
    let replanning = Some(MessageKey::PremiseBrokenReplanning);
    assert_eq!(
        room.line(ADD),
        Some((ActivityVerb::PremiseReview, replanning))
    );
    assert!(accept_replan(&mut room.db, ADD, now).is_err());

    // The first answer drops the test, and nothing shows that the test is wrong.
    script.say(&other_tests().to_string());
    script.say(&plan(&[again("add-header")]));
    prove(&mut room, &script);
    let asked = script.asked();
    assert_eq!(asked.len(), 2);
    let report_at = at(&asked[0], "from=report>>");
    assert!(at(&asked[0], "The note is kept in a cookie") > report_at);
    assert!(asked[0].contains("The acceptance tests stay") && asked[0].contains("card add-test"));
    assert!(asked[1].contains("no counterexample shows that it is wrong"));

    let row = &room.decide_now()[0];
    let report = row.premise_report.clone().ok_or("no report")?;
    assert!(!report.weakens_acceptance);
    let cards = report.replan.ok_or("no plan")?.cards;
    assert_eq!(cards.len(), 1);
    assert_eq!(
        (cards[0].slug.as_str(), cards[0].milestone),
        ("add-header", Milestone::M1),
        "the new card stays in the milestone of the old one"
    );
    let keys: Vec<_> = row.actions.iter().map(|a| (&*a.key, a.action)).collect();
    assert_eq!(
        keys,
        [("enter", Some(ActionKind::HoldAcceptReplan)), ("d", None)]
    );
    assert_eq!(room.named("add").state, "held", "nothing is taken alone");
    assert!(room.cards().iter().all(|c| c.slug != "add-header"));

    accept_replan(&mut room.db, ADD, now).map_err(|e| format!("{e:?}"))?;
    let new = room.named("add-header");
    assert_eq!(room.named("add").state, "cancelled");
    assert_eq!(
        (new.state.as_str(), &new.lineage_id),
        ("waiting", &held.lineage_id)
    );
    assert_eq!(new.spec["instructions"], "Keep the note in a header");
    assert_eq!(
        new.spec["acceptance"]["card"],
        room.named("add-test").id.as_str()
    );
    assert_eq!(new.spec["acceptance"]["test_ids"], json!([ADD_TEST]));
    let lineage = read::get_lineage(&room.db, &held.lineage_id)?.ok_or("no lineage")?;
    assert_eq!((lineage.held, lineage.strikes), (false, 3));
    assert_eq!(room.changes(), [("human".to_owned(), "neutral".to_owned())]);

    // The failures go on counting: one more and the person is asked again.
    let cards = room.model();
    let card = cards.iter().find(|c| c.id == new.id).ok_or("no card")?;
    orch_store::write(&mut room.db, |tx| {
        crate::manager::holds::strike(tx, card, &cards, "failed", None, None, now)
    })?;
    assert_eq!(room.named("add-header").state, "held");
    Ok(())
}

#[test]
fn auto_takes_one_plan_of_a_lineage_by_itself_and_asks_about_the_next() -> Test {
    let script = Script::default();
    let mut room = Room::reviewed(&script, "auto", &said(&[], ""))?;
    // The card is no question for the person while its plan is made, and does not start.
    assert_eq!(room.named("add").state, "ready");
    assert!(room.decide_now().is_empty());
    let replanning = Some(MessageKey::PremiseBrokenReplanning);
    assert_eq!(
        room.line(ADD),
        Some((ActivityVerb::PremiseReview, replanning))
    );
    // A decision that came to `main` since the reviewed attempt started counts for the new cards.
    let git = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
    let main = git.rev_parse(crate::mergeq::MAIN_REF)?;
    let file = room.paths.root.join("record.md");
    fs::write(&file, "+++\nscope = [\"src/**\"]\n+++\n# Keep it flat\n")?;
    let added = git.run(
        &["hash-object", "-w", file.to_str().ok_or("path")?],
        crate::gitops::Run::default(),
    )?;
    let entry = crate::gitops::TreeEntry {
        mode: crate::gitops::FILE_MODE.into(),
        kind: "blob".into(),
        oid: String::from_utf8(added.stdout)?.trim().into(),
    };
    let mut entries = git.ls_tree(&main)?;
    entries.insert("docs/decisions/0001-flat.md".into(), entry);
    let decided = git.commit_for_tree(&git.write_tree(&entries)?, Some(&main))?;
    git.set_ref(crate::mergeq::MAIN_REF, &decided)?;
    orch_store::write(&mut room.db, |tx| {
        seed::remember_main(tx, "R1", &[Some(decided)], 10.0)
    })?;
    script.say(&plan(&[again("add-header")]));
    prove(&mut room, &script);
    assert_eq!(script.asked().len(), 1);
    assert!(script.asked()[0].contains("0001 Keep it flat"));
    assert!(room.decide_now().is_empty());
    assert_eq!(room.named("add").state, "cancelled");
    let new = room.named("add-header");
    assert_eq!(new.state, "waiting");
    assert_eq!(room.changes(), [("auto".to_owned(), "neutral".to_owned())]);

    room.clock.0.set(20.0);
    room.breaks(&new.id, "A00004", &said(&[], ""))?;
    assert_eq!(room.named("add-header").state, "held");
    script.say(&plan(&[again("add-third")]));
    prove(&mut room, &script);
    assert_eq!(room.named("add-header").state, "held");
    let row = &room.decide_now()[0];
    let report = row.premise_report.as_ref().ok_or("no report")?;
    assert!(report.replan.is_some());
    assert_eq!(room.changes().len(), 1);
    Ok(())
}

#[test]
fn a_plan_that_drops_a_test_needs_a_counterexample_and_the_person_even_in_auto() -> Test {
    let shows = said(&["python3", "-m", "pytest", "tests"], "a cookie\nis asked");
    // What the manager sees is not what the worker says it saw.
    let script = Script::default();
    let mut room = Room::reviewed(&script, "auto", &shows)?;
    room.python_prints("a header")?;
    for _ in 0..PLAN_ROUNDS {
        script.say(&other_tests().to_string());
    }
    prove(&mut room, &script);
    assert_eq!(script.asked().len(), PLAN_ROUNDS as usize);
    assert!(script.asked()[0].contains("The acceptance tests stay"));
    // No plan came of it, so the person is asked after all, with the report alone.
    assert_eq!(room.named("add").state, "held");
    let report = premise_report(&room.db, ADD)?.ok_or("no report")?;
    assert!(report.replan.is_none());

    let script = Script::default();
    let mut room = Room::reviewed(&script, "auto", &shows)?;
    room.python(r#"printf 'today a cookie \nis asked\n'; exit 1"#)?;
    script.say(&other_tests().to_string());
    prove(&mut room, &script);
    assert!(script.asked()[0].contains("ran the counterexample of the report again"));
    assert_eq!(room.named("add").state, "held", "never taken alone");
    let row = &room.decide_now()[0];
    let report = row.premise_report.clone().ok_or("no report")?;
    assert!(report.weakens_acceptance && report.replan.is_some());
    let weakens = Some(MessageKey::PremiseBrokenWeakens);
    assert_eq!(room.line(ADD), Some((ActivityVerb::Idle, weakens)));
    accept_replan(&mut room.db, ADD, 30.0).map_err(|e| format!("{e:?}"))?;
    assert_eq!(room.changes(), [("human".to_owned(), "weaken".to_owned())]);
    let new = room.named("header");
    let test = room.named("header-test");
    assert_eq!(new.spec["acceptance"]["card"], test.id.as_str());
    Ok(())
}

#[test]
fn a_manager_that_restarts_makes_the_plan_and_one_without_a_planner_asks_the_person() -> Test {
    let script = Script {
        waits: true,
        ..Script::default()
    };
    let mut room = Room::reviewed(&script, "auto", &said(&[], ""))?;
    let asked = || !script.asked().is_empty();
    step_planning(&mut room, Some(&script), asked);
    // It ended in the middle of the call.
    assert_eq!(room.named("add").state, "ready");
    script.say(&plan(&[again("add-header")]));
    prove(&mut room, &script);
    assert_eq!(room.named("add-header").state, "waiting");

    let mut room = Room::reviewed(&Script::default(), "auto", &said(&[], ""))?;
    let mut steps = 0;
    step_planning(&mut room, None, || {
        steps += 1;
        steps > 1
    });
    assert_eq!(room.named("add").state, "held");
    Ok(())
}

/// The planning of one manager, step by step until `done`, which then ends.
fn step_planning(room: &mut Room, script: Option<&Script>, mut done: impl FnMut() -> bool) {
    let mut planning = Planning::default();
    if let Some(script) = script {
        planning.connect(Box::new(script.clone()));
    }
    while !done() {
        step(&mut planning, room);
    }
}

/// Step until no call runs and nothing is left to do.
fn settle(planning: &mut Planning, room: &mut Room) {
    let (mut idle, started) = (0, Instant::now());
    while idle < 5 {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "a call goes on"
        );
        let changed = step(planning, room);
        idle = if changed || planning.busy() {
            0
        } else {
            idle + 1
        };
    }
}

fn step(planning: &mut Planning, room: &mut Room) -> bool {
    let git = Arc::new(crate::manager::runtime::registered(&room.paths, &room.db, "R1").unwrap());
    let cx = Context {
        git: &git,
        paths: &room.paths,
        repo: "R1",
        python: &room.python,
        tools: &crate::stacks::Tools::from_env(),
        guard: &FolderGuard::default(),
        clock: &room.clock,
        watched: false,
        undoing: false,
        facts: None,
    };
    let collected = planning.collect(&mut room.db, &cx).unwrap();
    let advanced = planning.advance(&mut room.db, &cx).unwrap();
    std::thread::sleep(Duration::from_millis(1));
    collected || advanced
}

#[test]
fn no_plan_is_made_for_a_card_the_person_stopped_or_answered() -> Test {
    let script = Script::default();
    let mut room = Room::reviewed(&script, "review_important", &said(&[], ""))?;
    room.db.execute(
        "INSERT INTO stops (scope, target, created_at) VALUES ('card', ?1, 1)",
        [ADD],
    )?;
    prove(&mut room, &script);
    assert!(script.asked().is_empty(), "stopped");
    room.db.execute("UPDATE stops SET cleared_at = 2", [])?;
    retry_with_hint(&mut room.db, ADD, "Use a header", 7.0).map_err(|e| format!("{e:?}"))?;
    prove(&mut room, &script);
    assert!(script.asked().is_empty(), "answered");
    assert!(premise::wanted(&room.db)?.is_empty());
    Ok(())
}

#[test]
fn a_card_stopped_while_its_plan_is_made_keeps_the_plan_waiting() -> Test {
    // The stop comes in the middle of the call, or when its answer is there already.
    for waits in [true, false] {
        let script = Script {
            waits,
            ..Script::default()
        };
        let mut room = Room::reviewed(&script, "auto", &said(&[], ""))?;
        if !waits {
            script.say(&plan(&[again("add-header")]));
        }
        let mut planning = Planning::default();
        planning.connect(Box::new(script.clone()));
        step(&mut planning, &mut room);
        while script.asked().is_empty() {
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(50));
        room.db.execute(
            "INSERT INTO stops (scope, target, created_at) VALUES ('card', ?1, 1)",
            [ADD],
        )?;
        settle(&mut planning, &mut room);
        assert_eq!(script.asked().len(), 1, "none is asked for meanwhile");
        assert_eq!(room.named("add").state, "ready");
        assert!(room.cards().iter().all(|c| c.slug != "add-header"));
        assert_eq!(room.line(ADD), Some((ActivityVerb::Idle, None)));
        assert!(!planning.goes_on(&room.db, "R1")?);

        script.say(&plan(&[again("add-header")]));
        room.db.execute("UPDATE stops SET cleared_at = 2", [])?;
        assert!(planning.goes_on(&room.db, "R1")?);
        assert!(!planning.goes_on(&room.db, "R2")?, "of another repository");
        settle(&mut planning, &mut room);
        assert_eq!(script.asked().len(), 2);
        assert_eq!(room.named("add").state, "cancelled");
        assert_eq!(room.named("add-header").state, "waiting");
    }
    Ok(())
}

#[test]
fn a_plan_waits_for_a_stopped_build_that_it_takes_the_place_of() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    let test = room.named("add-test");
    room.db.execute(
        "UPDATE lineages SET strikes = 2 WHERE id = ?1",
        [&test.lineage_id],
    )?;
    room.breaks(&test.id, "A00003", &said(&[], ""))?;
    script.asked.lock().unwrap().clear();
    room.db.execute(
        "INSERT INTO stops (scope, target, created_at) VALUES ('card', ?1, 1)",
        [ADD],
    )?;
    prove(&mut room, &script);
    assert!(script.asked().is_empty());
    assert_eq!(premise::wanted(&room.db)?.len(), 1);
    Ok(())
}

#[test]
fn a_check_the_person_added_goes_on_to_the_last_new_card() -> Test {
    let script = Script::default();
    let mut room = Room::reviewed(&script, "auto", &said(&[], ""))?;
    let extra = json!({
        "runner": "pytest",
        "argv": ["python", "-m", "pytest", "tests/slow"],
        "expect": {"tests_min": 4, "failed": 0, "skipped": 0},
    });
    room.db.execute(
        "UPDATE cards SET spec = json_insert(spec, '$.done_criteria[#]', json(?2)) WHERE id = ?1",
        [ADD, &extra.to_string()],
    )?;
    // The last card is not the last one of the answer.
    let mut last = card("screen", "build", "M1", "screen-test", false);
    last["depends_on"] = json!(["screen-test", "add-header"]);
    let test = card("screen-test", "test", "M1", "screen-test", false);
    script.say(&plan(&[test, last, again("add-header")]));
    prove(&mut room, &script);
    assert_eq!(script.asked().len(), 1);
    let checks = |slug: &str| room.named(slug).spec["done_criteria"].clone();
    let count = |slug: &str| checks(slug).as_array().map(Vec::len);
    assert_eq!(
        (count("screen-test"), count("add-header")),
        (Some(1), Some(1))
    );
    assert_eq!(count("screen"), Some(2));
    assert_eq!(checks("screen")[1], extra);
    assert_eq!(room.changes(), [("auto".to_owned(), "neutral".to_owned())]);
    Ok(())
}

#[test]
fn a_test_card_is_planned_again_with_the_builds_that_wait_for_it() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    let test = room.named("add-test");
    room.db.execute(
        "UPDATE lineages SET strikes = 2 WHERE id = ?1",
        [&test.lineage_id],
    )?;
    room.breaks(&test.id, "A00003", &said(&[], ""))?;
    room.db.execute(
        "UPDATE cards SET pinned_offering = (SELECT id FROM offerings LIMIT 1) WHERE slug = 'add'",
        [],
    )?;
    script.asked.lock().unwrap().clear();
    script.say(&with_the_old_tests().to_string());
    prove(&mut room, &script);
    assert_eq!(script.asked().len(), 1);
    accept_replan(&mut room.db, &test.id, 20.0).map_err(|e| format!("{e:?}"))?;
    let state = |slug: &str| room.named(slug).state;
    assert_eq!(state("add-test"), "cancelled");
    assert_eq!(state("add"), "cancelled");
    assert_eq!(state("header"), "waiting");
    let pin = |slug: &str| -> Option<String> {
        let sql = "SELECT pinned_offering FROM cards WHERE slug = ?1";
        room.db.query_row(sql, [slug], |r| r.get(0)).unwrap()
    };
    assert!(pin("header").is_some() && pin("header") == pin("add"));
    assert_eq!(pin("header-test"), None, "the pick was for a build");
    Ok(())
}

#[test]
fn feedback_waits_for_the_new_plan_and_the_next_plan_knows_it() -> Test {
    let script = Script::default();
    let mut room = Room::reviewed(&script, "auto", &said(&[], ""))?;
    let receipt = room.says("Make the notes blue");
    // The card whose place the plan takes looks as if it could still change.
    assert_eq!(room.named("add").state, "ready");
    script.say(&plan(&[again("add-header")]));
    let mut blue = again("add-header");
    blue["instructions"] = json!("Keep a blue note in a header");
    script.say(&answer(&[blue], &[(&receipt, &["add-header"])]));
    prove(&mut room, &script);
    let asked = script.asked();
    assert_eq!((asked.len(), calls(&script).len()), (2, 1));
    assert!(
        !asked[0].contains(" from=feedback>>"),
        "the plan came first"
    );
    let new = room.named("add-header");
    assert_eq!(new.spec["instructions"], "Keep a blue note in a header");
    assert_eq!(
        room.became(&receipt),
        ("applied".to_owned(), vec![new.id.clone()])
    );

    room.clock.0.set(20.0);
    room.breaks(&new.id, "A00004", &said(&[], ""))?;
    script.say(&plan(&[again("add-third")]));
    prove(&mut room, &script);
    let last = script.asked().pop().ok_or("no call")?;
    assert!(last.contains(" from=replaced-card>>") && last.contains("Make the notes blue"));
    Ok(())
}

/// The accounts are back, and what the feedback waits for now is the one planner.
#[test]
fn feedback_that_waits_for_another_call_does_not_say_that_no_account_is_free() -> Test {
    let script = Script {
        waits: true,
        ..Script::default()
    };
    let no_route = |room: &Room| {
        let mut rows = room.decide_now().into_iter();
        rows.any(|i| i.title.key == MessageKey::TodoPhase0WaitingNoRouteTitle)
    };

    // A repair is planned first.
    let mut room = Room::launched(&script)?;
    room.python_prints("nothing")?;
    room.merge(Some("M1"), 20.0)?;
    prove(&mut room, &script);
    let failed = room.proof(Milestone::M1).ok_or("no proof")?;
    room.says("Make the notes blue");
    room.exhaust(500.0)?;
    prove(&mut room, &script);
    let fix = ActionParams::ProofFixCard {
        bundle_id: failed.bundle_id,
    };
    assert_eq!(room.decide("r-1", fix).status, ActionStatus::Accepted);
    prove(&mut room, &script);
    for step in [Step::Fix, Step::Feedback] {
        assert!(drive::load(&room.db, &room.goal, step)?.wait.is_some());
    }
    assert!(no_route(&room));
    script.asked.lock().unwrap().clear();
    room.clock.0.set(500.0);
    step_planning(&mut room, Some(&script), || !script.asked().is_empty());
    assert!(calls(&script).is_empty(), "the repair is planned");
    assert!(!no_route(&room));
    assert_eq!(room.stage(), Some(MessageKey::StageRepairPlanning));

    // So is a new plan for a card, once the person lets the card go on.
    let mut room = Room::reviewed(&script, "auto", &said(&[], ""))?;
    room.db.execute(
        "INSERT INTO stops (scope, target, created_at) VALUES ('card', ?1, 1)",
        [ADD],
    )?;
    room.says("Make the notes blue");
    room.exhaust(500.0)?;
    prove(&mut room, &script);
    assert!(no_route(&room));
    room.db.execute("UPDATE stops SET cleared_at = 2", [])?;
    prove(&mut room, &script);
    assert!(no_route(&room), "the new plan has no account either");
    room.clock.0.set(500.0);
    step_planning(&mut room, Some(&script), || !script.asked().is_empty());
    assert!(calls(&script).is_empty(), "the card is planned again");
    assert!(!no_route(&room));
    Ok(())
}

#[test]
fn feedback_leaves_alone_what_a_plan_takes_the_place_of() -> Test {
    // The person stopped the card, so its plan waits. The feedback does not.
    let script = Script::default();
    let mut room = Room::reviewed(&script, "auto", &said(&[], ""))?;
    let old = room.named("add").spec;
    room.db.execute(
        "INSERT INTO stops (scope, target, created_at) VALUES ('card', ?1, 1)",
        [ADD],
    )?;
    let receipt = room.says("Make the notes blue");
    let mut blue = again("add");
    blue["instructions"] = json!("Blue notes");
    for _ in 0..PLAN_ROUNDS {
        script.say(&answer(&[blue.clone()], &[(&receipt, &["add"])]));
    }
    prove(&mut room, &script);
    assert_eq!(calls(&script).len(), PLAN_ROUNDS as usize);
    assert_eq!(room.named("add").spec, old);
    assert_ne!(room.became(&receipt).0, "applied");

    // A plan for a test card that waits for the person takes the place of its builds too.
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    let test = room.named("add-test");
    room.db.execute(
        "UPDATE lineages SET strikes = 2 WHERE id = ?1",
        [&test.lineage_id],
    )?;
    room.breaks(&test.id, "A00003", &said(&[], ""))?;
    let both = |room: &Room| -> Test<bool> {
        let gone = premise::replaced(&room.db, &room.goal)?;
        Ok(gone.contains(&test.id) && gone.contains(ADD))
    };
    assert!(both(&room)?);
    script.say(&with_the_old_tests().to_string());
    prove(&mut room, &script);
    let report = premise_report(&room.db, &test.id)?.ok_or("no report")?;
    assert!(report.replan.is_some());
    assert!(premise::wanted(&room.db)?.is_empty());
    assert!(both(&room)?);
    Ok(())
}
