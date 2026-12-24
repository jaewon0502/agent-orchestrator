//! What happens when an answer, a new connection or a stop crosses with the person going on:
//! every request still names the goal and the question that were drawn (DESIGN.md §25, §26.11).
//! The kind, the target and the number of requests that the Mock received are what is checked.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionKind, ActionParams as P, Violation};
use orch_mock::MockEngine;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::{sync::atomic::Ordering::SeqCst, thread, time::Duration};

/// Two goals at the same stage of the scenario, each waiting for the person.
fn two_goals(name: &str, seconds: f64) -> Value {
    let mut data = scenario(name);
    let mut mock = MockEngine::from_json(&data.to_string()).unwrap();
    mock.advance(seconds).unwrap();
    let mut snapshot = serde_json::to_value(mock.state()).unwrap();
    for list in ["goals", "phase0"] {
        let first = snapshot[list][0].to_string();
        let other = first.replace("\"G1\"", "\"G2\"");
        let other: Value = serde_json::from_str(&other).unwrap();
        snapshot[list].as_array_mut().unwrap().push(other);
    }
    data["snapshot"] = snapshot;
    data["script"] = json!([]);
    data
}

fn questions() -> Value {
    two_goals("s0_three_questions", 5.0)
}

/// Two blueprints, where the engine asks before it cancels one.
fn blueprints() -> Value {
    let mut data = two_goals("s1_web", 7.0);
    let arena = scenario("s3_arena");
    let mut answers = arena["responses"].as_array().unwrap().iter();
    let ask = answers.find(|r| r["response"]["status"] == "needs_confirm");
    let mut ask = ask.unwrap()["response"].clone();
    ask["challenge"]["op"] = json!("blueprint_cancel");
    ask["challenge"]["op_label"]["key"] = json!("action.blueprint_cancel.label");
    let done = json!({"request_id": "", "status": "done"});
    data["responses"] = json!([
        {"match": {"action": "blueprint_cancel"}, "response": ask},
        {"match": {"action": "confirm"}, "response": done},
        {"match": {"action": "stop"}, "response": done},
    ]);
    data
}

fn answer(data: &mut Value, action: &str, response: Value) {
    data["responses"] = json!([{"match": {"action": action}, "response": response}]);
}

/// A key whose answer waits, and the other goal shown meanwhile.
fn leave_behind(r: &mut Rig, key: impl FnOnce(&mut Rig)) {
    r.wire.hold_answer.store(true, SeqCst);
    key(r);
    r.until("the request", |r| r.wire.waiting.load(SeqCst));
    r.press(KeyCode::Tab);
    assert_eq!(r.screen.open_goal(), Some("G2"));
    r.settle();
}

fn release(r: &mut Rig) {
    r.wire.hold_answer.store(false, SeqCst);
    r.until("the answer", |r| !r.screen.busy());
}

fn goal(r: &Rig, at: usize) -> String {
    r.sent()[at].target.as_ref().unwrap().id.clone()
}

#[test]
fn the_engines_question_brings_back_the_goal_it_is_about() {
    for home in [false, true] {
        let mut r = Rig::start(&blueprints(), 0.0, OPERATE);
        assert_eq!(r.screen.open_goal(), Some("G1"));
        leave_behind(&mut r, |r| r.key('c'));
        if home {
            r.press(KeyCode::Esc);
            assert_eq!(r.screen.open_goal(), None);
        }
        r.wire.hold_answer.store(false, SeqCst);
        r.until_shown(ko(T::KeysDialog));
        // The question names no goal, so the page around it has to be the right one.
        assert_eq!(r.screen.open_goal(), Some("G1"));
        // Pressed for the other goal, before this could be read.
        r.enter();
        assert_eq!(r.sent().len(), 1);
        r.settle();
        r.enter();
        r.until("the confirmation", |r| r.sent().len() == 2);
        assert_eq!(
            r.kinds(),
            [ActionKind::BlueprintCancel, ActionKind::Confirm]
        );
        assert_eq!(goal(&r, 0), "G1");
    }
}

#[test]
fn an_answer_does_not_move_the_row_of_another_goal() {
    let mut r = Rig::start(&questions(), 0.0, OPERATE);
    leave_behind(&mut r, |r| r.key('1'));
    release(&mut r);
    r.settle();
    r.key('2');
    r.idle();
    let asked: Vec<_> = r
        .sent()
        .iter()
        .map(|q| match &q.params {
            P::Phase0Answer { question_id, .. } => question_id.clone(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!((goal(&r, 0), goal(&r, 1)), ("G1".into(), "G2".into()));
    assert_eq!(asked, ["q1", "q1"]);
}

#[test]
fn violations_of_one_goal_are_not_shown_on_another() {
    let mut data = questions();
    let refused = scenario("s1_violations")["responses"][0]["response"].clone();
    let list: Vec<Violation> =
        serde_json::from_value(refused["result"]["violations"].clone()).unwrap();
    assert!(!list.is_empty());
    answer(&mut data, "phase0_answer", refused);
    let mut r = Rig::start(&data, 0.0, OPERATE);
    leave_behind(&mut r, |r| r.key('1'));
    release(&mut r);
    assert_eq!(r.screen.notice(), Some(T::Rejected));
    assert!(!r.draw().contains(ko(T::Violations)), "{}", r.draw());
}

/// The page goes on to the next question by itself, so a key typed ahead is not its answer.
#[test]
fn a_key_typed_ahead_does_not_answer_the_next_question() {
    let mut r = Rig::load("s0_three_questions", 5.0);
    r.key('1');
    r.until("the answer", |r| !r.screen.busy());
    r.key('2');
    assert_eq!(r.screen.notice(), Some(T::Changed));
    assert_eq!(r.sent().len(), 1);
    r.settle();
    r.key('2');
    r.idle();
    assert_eq!(r.sent().len(), 2);
}

/// Many terminals report a held key as separate presses.
#[test]
fn a_held_key_answers_one_question() {
    let mut r = Rig::load("s0_three_questions", 5.0);
    for _ in 0..40 {
        r.key('1');
        r.now += Duration::from_millis(15);
        thread::sleep(Duration::from_millis(2));
        r.draw();
    }
    r.idle();
    assert_eq!(r.sent().len(), 1, "{:?}", r.sent());
}

#[test]
fn a_held_key_does_not_repeat_a_request_whose_result_is_unknown() {
    let mut r = Rig::load("s0_three_questions", 5.0);
    r.wire.fate.store(LATE, SeqCst);
    for _ in 0..40 {
        r.key('1');
        r.now += Duration::from_millis(15);
        thread::sleep(Duration::from_millis(2));
        r.draw();
    }
    assert!(!r.screen.busy());
    assert_eq!(r.sent().len(), 1, "{:?}", r.sent());
    // Read and pressed again, it is a new request about the same question.
    r.settle();
    r.key('1');
    r.idle();
    let sent = r.sent();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].params, sent[1].params);
    assert_ne!(sent[0].request_id, sent[1].request_id);
}

#[test]
fn an_enter_behind_a_stop_confirms_nothing() {
    let mut r = Rig::start(&blueprints(), 0.0, OPERATE);
    r.key('c');
    r.until_shown(ko(T::KeysDialog));
    r.settle();
    // Nothing is drawn between the two keys.
    r.key('!');
    r.enter();
    r.until("the stop", |r| r.kinds().contains(&ActionKind::Stop));
    r.until("its answer", |r| r.screen.notice() == Some(T::StopDone));
    // Nor when the page below the question has just come back.
    r.enter();
    r.settle();
    assert_eq!(r.kinds(), [ActionKind::BlueprintCancel, ActionKind::Stop]);
}

#[test]
fn a_new_engine_process_gets_no_answer_meant_for_the_old_one() {
    for run in ["run-1", "run-2"] {
        let data = questions();
        let mut r = Rig::start(&data, 0.0, OPERATE);
        // The screen's own question about giving the goal up is open.
        r.press(KeyCode::Esc);
        r.settle();
        r.press(KeyCode::Esc);
        r.until_shown(ko(T::AskDiscard));
        r.settle();
        r.wire.down.store(true, SeqCst);
        r.until("the loss", |r| !r.screen.connected());
        r.enter();
        let text = data.to_string().replace("\"run-1\"", &format!("\"{run}\""));
        *r.mock.lock().unwrap() = MockEngine::from_json(&text).unwrap();
        r.wire.down.store(false, SeqCst);
        r.until("a connection", |r| r.screen.connected());
        // At once, and again when the page has been read.
        r.enter();
        r.key('1');
        assert!(r.none_sent(), "{run}: {:?}", r.sent());
        assert!(!r.draw().contains(ko(T::AskDiscard)));
        r.settle();
        r.key('1');
        r.idle();
        assert_eq!(r.kinds(), [ActionKind::Phase0Answer], "{run}");
        assert_eq!(goal(&r, 0), "G1");
    }
}

/// Three stopped cards. The first of them, or the one in the middle, goes away later.
fn stopped(gone: &str) -> Value {
    const CARDS: [&str; 3] = ["C00022", "C00024", "C00025"];
    let mut data = scenario("home_stopped");
    let snapshot = &mut data["snapshot"];
    let row = snapshot["todo"]["decide_now"][0].to_string();
    let row = |id: &&str| serde_json::from_str::<Value>(&row.replace("C00024", id)).unwrap();
    snapshot["todo"]["decide_now"] = CARDS.iter().map(row).collect();
    snapshot["engine"]["stops"][0]["targets"] = json!(CARDS);
    for card in snapshot["cards"].as_array_mut().unwrap() {
        if CARDS.contains(&card["card_id"].as_str().unwrap()) {
            card["state"] = json!("stopped");
        }
    }
    data["responses"] = json!([]);
    let event = json!({"kind": "todo_removed", "item_id": format!("resume_scope:{gone}")});
    data["script"] = json!([{"after_s": 5.0, "event": event}]);
    data
}

fn chosen(r: &mut Rig) -> String {
    let shown = r.draw();
    let row = shown.lines().find(|l| l.contains('▸'));
    row.unwrap_or_else(|| panic!("nothing chosen:\n{shown}"))
        .trim_end()
        .to_owned()
}

#[test]
fn the_selection_stays_on_its_card_when_another_row_goes() {
    for lost in [false, true] {
        let mut r = Rig::start(&stopped("C00022"), 0.0, OPERATE);
        r.key('g');
        r.press(KeyCode::Down);
        r.settle();
        let before = chosen(&mut r);
        r.wire.down.store(lost, SeqCst);
        if lost {
            r.until("the loss", |r| !r.screen.connected());
        }
        r.advance(6.0);
        let polls = r.wire.polls.load(SeqCst);
        r.wire.down.store(false, SeqCst);
        r.until("the news", |r| {
            r.screen.connected() && r.wire.polls.load(SeqCst) > polls + 3
        });
        assert_eq!(chosen(&mut r), before);
        assert_eq!(r.screen.notice(), None);
        r.settle();
        r.enter();
        r.idle();
        let sent = r.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].item_id.as_deref(), Some("resume_scope:C00024"));
    }
}

#[test]
fn an_enter_for_a_row_that_is_gone_goes_to_no_other() {
    let mut r = Rig::start(&stopped("C00024"), 0.0, OPERATE);
    r.key('g');
    r.press(KeyCode::Down);
    r.settle();
    r.advance(6.0);
    r.until("the news", |r| r.screen.notice() == Some(T::RowGone));
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::Changed));
    assert!(r.none_sent());
}

/// The same digit for two questions is no held key: it is answered, or refused in words.
#[test]
fn the_same_digit_answers_the_question_that_the_person_went_to() {
    let mut r = Rig::load("s0_three_questions", 5.0);
    r.key('1');
    r.until("the answer", |r| !r.screen.busy());
    r.key('1');
    assert_eq!(r.screen.notice(), Some(T::Changed));
    r.settle();
    r.key('1');
    r.until("the second answer", |r| {
        r.sent().len() == 2 && !r.screen.busy()
    });
    r.settle();
    // From the third question back to the first one, without a pause.
    r.key('1');
    r.until("the third answer", |r| {
        r.sent().len() == 3 && !r.screen.busy()
    });
    r.press(KeyCode::Up);
    r.key('1');
    r.idle();
    let sent = r.sent();
    assert_eq!(sent.len(), 4);
    assert_ne!(sent[2].params, sent[3].params);
}

#[test]
fn a_lost_question_does_not_call_the_person_back() {
    for run in ["run-1", "run-2"] {
        let data = blueprints();
        let mut r = Rig::start(&data, 0.0, OPERATE);
        leave_behind(&mut r, |r| r.key('c'));
        // The engine has asked, but the connection goes with its answer.
        r.wire.lose_answer.store(true, SeqCst);
        r.wire.hold_answer.store(false, SeqCst);
        r.until("the loss", |r| !r.screen.connected());
        let text = data.to_string().replace("\"run-1\"", &format!("\"{run}\""));
        *r.mock.lock().unwrap() = MockEngine::from_json(&text).unwrap();
        r.wire.down.store(false, SeqCst);
        r.until("a connection", |r| r.screen.connected());
        r.settle();
        assert_eq!(r.screen.open_goal(), Some("G2"), "{run}");
        assert!(!r.draw().contains(ko(T::KeysDialog)));
        // What is asked for now is about the goal on the page.
        r.key('c');
        r.until_shown(ko(T::KeysDialog));
        assert_eq!(r.screen.open_goal(), Some("G2"));
        assert_eq!(goal(&r, 0), "G2");
    }
}

#[test]
fn closing_an_item_selects_the_row_it_was_opened_from() {
    // The scenario has a diagnosis only for the card in the middle.
    const HELD: &str = "C00012";
    const CARDS: [&str; 3] = ["C00091", HELD, "C00092"];
    let mut data = scenario("hold_blocked");
    let mut mock = MockEngine::from_json(&data.to_string()).unwrap();
    mock.advance(16.0).unwrap();
    let mut snapshot = serde_json::to_value(mock.state()).unwrap();
    let as_card = |row: &Value, id: &str| -> Value {
        serde_json::from_str(&row.to_string().replace(HELD, id)).unwrap()
    };
    let row = snapshot["todo"]["decide_now"][0].clone();
    let mut cards = snapshot["cards"].as_array().unwrap().iter();
    let card = cards.find(|c| c["card_id"] == HELD).unwrap().clone();
    snapshot["todo"]["decide_now"] = CARDS.iter().map(|id| as_card(&row, id)).collect();
    for id in [CARDS[0], CARDS[2]] {
        snapshot["cards"]
            .as_array_mut()
            .unwrap()
            .push(as_card(&card, id));
    }
    data["snapshot"] = snapshot;
    let event = json!({"kind": "todo_removed", "item_id": as_card(&row, CARDS[0])["item_id"]});
    data["script"] = json!([{"after_s": 5.0, "event": event}]);

    let mut r = Rig::start(&data, 0.0, OPERATE);
    assert_eq!(r.screen.open_goal(), Some("G1"));
    r.press(KeyCode::Down);
    r.settle();
    let before = chosen(&mut r);
    assert!(before.contains(HELD), "{before}");
    r.enter();
    r.settle();
    assert!(!r.draw().contains(&before), "nothing was opened");
    r.advance(6.0);
    let polls = r.wire.polls.load(SeqCst);
    r.until("the news", |r| r.wire.polls.load(SeqCst) > polls + 3);
    r.press(KeyCode::Esc);
    assert_eq!(chosen(&mut r), before);
    assert!(r.none_sent());
}

#[test]
fn a_next_feature_does_not_take_the_screen_from_a_person_who_left() {
    let mut r = Rig::start(&scenario("s5_web"), 35.0, OPERATE);
    r.key('g');
    r.until_shown(ko(T::Proofs));
    r.settle();
    // The engine made the goal, but the feed does not have it yet.
    r.wire.hold_events.store(true, SeqCst);
    r.key('3');
    r.until_shown("G4");
    r.press(KeyCode::Esc);
    assert_eq!(r.screen.open_goal(), None);
    r.wire.hold_events.store(false, SeqCst);
    let polls = r.wire.polls.load(SeqCst);
    r.until("the new goal", |r| r.wire.polls.load(SeqCst) > polls + 3);
    assert!(!r.draw().contains(ko(T::KeysGoal)), "{}", r.draw());
}
