//! Screen 5 after the undo of the last merge, the first choice of its menu, that the engine
//! refuses at once or after its checks (DESIGN.md §11.2, §25.6): no success is claimed, and each
//! yes of the person sends exactly one request, for the merge that was drawn.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionParams as P, ids::Kind};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::{
    sync::atomic::Ordering::SeqCst,
    thread,
    time::{Duration, Instant},
};

/// The script ends with the briefing before this time.
const FINISHED: f64 = 35.0;
/// The checks end this long after the start of the script.
const SETTLED: f64 = 60.0;
const CHECK: &str = "acceptance:places";
const LAST: &str = "last G3 M9";
const GOAL: &str = "goal G3";

fn banner(expires_at: Value) -> Value {
    json!({"kind": "banner", "banner": {"banner_id": "landing:G3", "kind": "undo",
        "message": {"key": "prepare.detail.check_failed",
            "args": {"check_id": CHECK}, "text_args": {}},
        "expires_at": expires_at}})
}

fn undo(state: &str) -> Value {
    json!({"kind": "undo", "goal_id": "G3", "merge_id": "M9", "state": state})
}

/// What the engine tells once the checks of an accepted undo have failed.
fn refusal() -> [Value; 2] {
    [banner(Value::Null), undo("failed")]
}

fn at(data: &mut Value, after: f64, events: impl IntoIterator<Item = Value>) {
    let script = data["script"].as_array_mut().unwrap();
    script.extend(
        events
            .into_iter()
            .map(|event| json!({"after_s": after, "event": event})),
    );
}

/// The engine's question for `action` and its answer to the yes. As the engine does, the
/// question takes back what the last refusal told.
fn round(data: &Value, action: &str, id: &str, answer: Value) -> [Value; 2] {
    let mut asks = data["responses"][0].clone();
    asks["match"]["action"] = json!(action);
    asks["response"]["challenge"]["challenge_id"] = json!(id);
    asks["response"]["challenge"]["op"] = json!(action);
    // Every wait of a test ends before the question does.
    asks["response"]["challenge"]["expires_at"] = json!(1_765_500_000.0);
    if action == "undo_goal" {
        asks["response"]["challenge"]["op_label"] = json!({"key": "confirm.undo_goal",
            "args": {"goal_id": "G3", "count": 9}, "text_args": {}});
    }
    let yes = json!({"match": {"action": "confirm", "params": {"challenge_id": id}},
        "response": answer});
    [asks, yes]
}

fn accepted() -> Value {
    json!({"request_id": "", "status": "accepted"})
}

fn rejected() -> Value {
    json!({"request_id": "", "status": "rejected", "error": {"code": "conflict",
        "message": {"key": "undo.refused.main_moved", "args": {}, "text_args": {}}}})
}

/// The finished goal, whose undos are asked about and answered in this order.
fn finished(rounds: &[(&str, Value)]) -> Value {
    let mut data = scenario("s5_undo");
    let all: Vec<_> = rounds
        .iter()
        .enumerate()
        .flat_map(|(n, (action, answer))| {
            let mut round = round(&data, action, &format!("ch-{n}"), answer.clone());
            if n > 0 {
                round[0]["events"] = json!([banner(data["snapshot"]["at"].clone())]);
            }
            round
        })
        .collect();
    data["responses"] = json!(all);
    data
}

fn last_refused_late() -> Value {
    let mut data = finished(&[("undo_last_merge", accepted())]);
    at(&mut data, SETTLED, refusal());
    data
}

/// The menu of the undos, open and read.
fn menu(data: &Value) -> Rig {
    let mut r = Rig::start(data, FINISHED, OPERATE);
    r.size = (110, 100);
    r.key('g');
    r.until_shown(ko(T::Results));
    r.settle();
    reopen(&mut r);
    r
}

fn reopen(r: &mut Rig) {
    r.key('4');
    r.until_shown(ko(T::PickUndo));
    r.settle();
}

/// The person picks `choice` and reads the engine's question.
fn ask(r: &mut Rig, choice: char) {
    let sent = r.sent().len();
    r.key(choice);
    r.until("the request", |r| r.sent().len() == sent + 1);
    r.until("the question", |r| !r.screen.busy());
    r.until_shown(ko(T::KeysDialog));
    r.settle();
}

fn choose(r: &mut Rig, choice: char) {
    ask(r, choice);
    let sent = r.sent().len();
    r.enter();
    r.until("the answer", |r| r.sent().len() == sent + 1);
}

/// The undo is accepted and its checks run.
fn wait_for_checks(r: &mut Rig, choice: char) {
    choose(r, choice);
    r.until_shown(ko(T::Settling));
    r.settle();
    claims_nothing(&r.draw());
}

fn end_of_checks(r: &mut Rig, seconds: f64) -> String {
    r.advance(seconds);
    r.until("the end of the wait", |r| !r.screen.busy());
    r.settle();
    r.draw()
}

/// Everything that reached the engine, by its kind and by what it is about.
fn sent(r: &Rig) -> Vec<String> {
    let name = |request: &orch_contract::ActionRequest| {
        let about = request.target.as_ref().map(|t| (t.kind, t.id.as_str()));
        match &request.params {
            P::UndoLastMerge { goal_id, repo_id } => {
                assert_eq!(about, Some((Kind::Goal, "G3")));
                assert_eq!(*repo_id, None);
                let merge = request.expect.merge_id.as_deref();
                format!("last {} {}", goal_id.as_deref().unwrap(), merge.unwrap())
            }
            P::UndoGoal { goal_id } => {
                assert_eq!(about, Some((Kind::Goal, "G3")));
                assert_eq!(request.expect.merge_id, None);
                format!("goal {goal_id}")
            }
            P::Confirm { challenge_id } => format!("yes {challenge_id}"),
            other => panic!("{other:?}"),
        }
    };
    r.sent().iter().map(name).collect()
}

/// No outcome, good or bad.
fn claims_nothing(shown: &str) {
    assert!(!shown.contains(ko(T::Rejected)), "{shown}");
    claims_no_success(shown);
}

fn claims_no_success(shown: &str) {
    for text in [ko(T::HeldUndo), "되돌림 커밋"] {
        assert!(!shown.contains(text), "{text}\n{shown}");
    }
}

/// One line says that it was refused and why.
fn refused(shown: &str, why: &str) {
    let lines: Vec<_> = shown
        .lines()
        .filter(|l| l.contains(ko(T::Rejected)))
        .collect();
    assert_eq!(lines.len(), 1, "{shown}");
    assert!(lines[0].contains(why), "{shown}");
    claims_no_success(shown);
}

/// Both choices of the menu, the keys that open it and the one that says yes.
fn press_all(r: &mut Rig) {
    for key in ['1', '2', '1', '4', 'u'] {
        r.key(key);
        r.settle();
    }
    r.enter();
    r.settle();
}

fn back(r: &mut Rig) -> String {
    r.press(KeyCode::Esc);
    r.until_shown(ko(T::Results));
    r.settle();
    r.draw()
}

#[test]
fn a_refusal_right_after_the_yes_ends_it_without_a_wait() {
    let mut r = menu(&finished(&[("undo_last_merge", rejected())]));
    choose(&mut r, '1');
    r.idle();
    assert_eq!(r.screen.notice(), Some(T::Rejected));
    let shown = r.draw();
    refused(&shown, "main");
    assert!(!shown.contains(ko(T::Settling)) && !shown.contains(ko(T::Received)));
    assert!(shown.contains(ko(T::PickUndo)), "{shown}");
    // The yes is used up.
    r.enter();
    r.settle();
    assert_eq!(sent(&r), [LAST, "yes ch-0"]);
    claims_no_success(&back(&mut r));
}

#[test]
fn a_refusal_before_the_question_leaves_nothing_to_say_yes_to() {
    let mut data = finished(&[("undo_last_merge", accepted())]);
    data["responses"][0]["response"] = rejected();
    let mut r = menu(&data);
    r.key('1');
    r.until("the request", |r| r.sent().len() == 1);
    r.idle();
    let shown = r.draw();
    refused(&shown, "main");
    assert!(!shown.contains(ko(T::KeysDialog)), "{shown}");
    r.enter();
    r.settle();
    assert_eq!(sent(&r), [LAST]);
}

#[test]
fn checks_that_fail_after_they_began_are_told_as_a_refusal() {
    let mut data = last_refused_late();
    at(&mut data, FINISHED + 5.0, [undo("queued")]);
    let script = data["script"].as_array_mut().unwrap();
    script.sort_by(|a, b| {
        a["after_s"]
            .as_f64()
            .partial_cmp(&b["after_s"].as_f64())
            .unwrap()
    });
    let mut r = menu(&data);
    wait_for_checks(&mut r, '1');
    // The start of the checks is no result.
    let polls = r.wire.polls.load(SeqCst);
    r.advance(10.0);
    r.until("the news", |r| r.wire.polls.load(SeqCst) > polls + 1);
    assert!(r.screen.busy());
    claims_nothing(&r.draw());

    let shown = end_of_checks(&mut r, SETTLED);
    refused(&shown, CHECK);
    assert!(shown.contains(ko(T::PickUndo)), "{shown}");
    refused(&back(&mut r), CHECK);
    assert_eq!(sent(&r), [LAST, "yes ch-0"]);
}

#[test]
fn keys_during_the_checks_send_nothing_more() {
    let mut r = menu(&last_refused_late());
    wait_for_checks(&mut r, '1');
    press_all(&mut r);
    r.now += Duration::from_secs(120);
    press_all(&mut r);
    assert!(r.screen.busy());
    claims_nothing(&r.draw());
    refused(&end_of_checks(&mut r, SETTLED), CHECK);
    r.enter();
    r.settle();
    assert_eq!(sent(&r), [LAST, "yes ch-0"]);
}

/// The connection is lost and comes back while the checks run, or only after they failed.
#[test]
fn a_lost_connection_neither_ends_the_wait_nor_repeats_the_undo() {
    for still_running in [true, false] {
        let mut r = menu(&last_refused_late());
        wait_for_checks(&mut r, '1');
        r.wire.down.store(true, SeqCst);
        r.until("the loss", |r| !r.screen.connected());
        press_all(&mut r);
        claims_nothing(&r.draw());
        if !still_running {
            r.advance(SETTLED);
        }
        r.wire.down.store(false, SeqCst);
        r.until("the connection", |r| r.screen.connected());
        if still_running {
            r.settle();
            assert!(r.screen.busy(), "{}", r.draw());
            press_all(&mut r);
            claims_nothing(&r.draw());
            r.advance(SETTLED);
        }
        r.until_shown(CHECK);
        r.until("the end of the wait", |r| !r.screen.busy());
        r.settle();
        refused(&r.draw(), CHECK);
        assert_eq!(sent(&r), [LAST, "yes ch-0"], "{still_running}");
    }
}

/// The answer to the yes is lost, so nobody knows whether the checks run.
#[test]
fn a_lost_answer_is_unknown_and_the_refusal_is_told_when_it_comes() {
    let mut r = menu(&last_refused_late());
    ask(&mut r, '1');
    r.wire.lose_answer.store(true, SeqCst);
    r.enter();
    r.until("the loss", |r| !r.screen.connected());
    assert_eq!(r.screen.notice(), Some(T::Unknown));
    claims_nothing(&r.draw());
    r.wire.down.store(false, SeqCst);
    r.until("the connection", |r| r.screen.connected());
    r.settle();
    r.enter();
    r.settle();
    r.advance(SETTLED);
    r.until_shown(CHECK);
    r.settle();
    refused(&r.draw(), CHECK);
    assert_eq!(sent(&r), [LAST, "yes ch-0"]);
}

/// How the person leaves the page of G3 while the checks run.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    /// `Esc` ends the wait, closes the menu and goes to the home.
    Home,
    /// `Tab` goes to the page of the other goal.
    OtherGoal,
}

fn leave(r: &mut Rig, way: Way) {
    if way == Way::Home {
        for _ in 0..3 {
            r.press(KeyCode::Esc);
            r.settle();
        }
        assert_eq!(r.screen.open_goal(), None);
    } else {
        r.press(KeyCode::Tab);
        r.settle();
        assert_eq!(r.screen.open_goal(), Some("G4"));
    }
}

fn come_back(r: &mut Rig, way: Way) {
    if way == Way::Home {
        r.key('g');
    } else {
        r.press(KeyCode::BackTab);
    }
    r.settle();
    assert_eq!(r.screen.open_goal(), Some("G3"));
}

/// The same with a second finished goal beside it, for `Tab` to go to.
fn beside_another_goal(mut data: Value) -> Value {
    let script = data["script"].as_array().unwrap();
    let ready = script.iter().rfind(|e| e["event"]["kind"] == "goal_upsert");
    let mut other = ready.unwrap()["event"]["goal"].clone();
    other["goal_id"] = json!("G4");
    other["phase"] = json!("briefing");
    other["briefing_id"] = json!("B8");
    data["snapshot"]["goals"]
        .as_array_mut()
        .unwrap()
        .push(other);
    data
}

/// Leaving the page and coming back sends nothing, whenever the refusal comes.
#[test]
fn leaving_the_page_during_the_checks_keeps_the_refusal_for_the_return() {
    for way in [Way::Home, Way::OtherGoal] {
        for refused_while_away in [true, false] {
            let mut r = menu(&beside_another_goal(last_refused_late()));
            wait_for_checks(&mut r, '1');
            leave(&mut r, way);
            claims_no_success(&r.draw());
            if refused_while_away {
                r.advance(SETTLED);
                r.until("the end of the wait", |r| !r.screen.busy());
                r.settle();
                claims_no_success(&r.draw());
            }
            come_back(&mut r, way);
            if !refused_while_away {
                claims_nothing(&r.draw());
                r.advance(SETTLED);
            }
            r.until_shown(CHECK);
            r.until("the end of the wait", |r| !r.screen.busy());
            r.settle();
            refused(&r.draw(), CHECK);
            assert_eq!(sent(&r), [LAST, "yes ch-0"], "{way:?} {refused_while_away}");
        }
    }
}

/// `Esc` gives the wait up, so the menu can be used again during the checks. The engine runs one
/// undo at a time (§11.2) and says so before it asks anything. That is no result of the first.
#[test]
fn a_new_try_after_the_wait_was_given_up_is_busy_and_the_first_result_still_comes() {
    let mut data = finished(&[
        ("undo_last_merge", accepted()),
        ("undo_last_merge", accepted()),
    ]);
    data["responses"][2]["events"] = json!([]);
    data["responses"][2]["response"] = json!({"request_id": "", "status": "rejected",
        "error": {"code": "busy",
            "message": {"key": "error.busy", "args": {}, "text_args": {}}}});
    at(&mut data, SETTLED, refusal());
    let mut r = menu(&data);
    wait_for_checks(&mut r, '1');
    leave(&mut r, Way::Home);
    come_back(&mut r, Way::Home);
    reopen(&mut r);
    assert_eq!(sent(&r), [LAST, "yes ch-0"]);
    r.key('1');
    r.until("the request", |r| r.sent().len() == 3);
    r.idle();
    let shown = r.draw();
    refused(&shown, "처리 중");
    assert!(!shown.contains(CHECK), "{shown}");
    assert!(!shown.contains(ko(T::KeysDialog)), "{shown}");
    // There is nothing to say yes to.
    r.enter();
    r.settle();
    r.advance(SETTLED);
    r.until_shown(CHECK);
    claims_no_success(&r.draw());
    assert_eq!(sent(&r), [LAST, "yes ch-0", LAST]);
}

/// The same reason twice is two refusals, and the second wait ends too.
#[test]
fn the_same_refusal_of_another_try_is_told_again() {
    for (choices, wants) in [
        (['1', '1'], [LAST, LAST]),
        (['1', '2'], [LAST, GOAL]),
        (['2', '1'], [GOAL, LAST]),
    ] {
        let action = |c| {
            if c == '1' {
                "undo_last_merge"
            } else {
                "undo_goal"
            }
        };
        let mut data = finished(&choices.map(|c| (action(c), accepted())));
        at(&mut data, SETTLED, refusal());
        at(&mut data, 3.0 * SETTLED, refusal());
        let mut r = menu(&data);
        wait_for_checks(&mut r, choices[0]);
        refused(&end_of_checks(&mut r, SETTLED), CHECK);
        // What the first try came to is gone before the second yes.
        ask(&mut r, choices[1]);
        assert!(!r.draw().contains(CHECK), "{}", r.draw());
        r.enter();
        r.until("the answer", |r| r.sent().len() == 4);
        r.until_shown(ko(T::Settling));
        r.settle();
        claims_nothing(&r.draw());
        refused(&end_of_checks(&mut r, 2.0 * SETTLED), CHECK);
        assert_eq!(sent(&r), [wants[0], "yes ch-0", wants[1], "yes ch-1"]);
    }
}

/// The question is about one undo. The digit of the other one neither answers nor replaces it.
#[test]
fn the_other_digit_does_not_change_what_the_question_is_about() {
    for (choice, other, action, want) in [
        ('1', '2', "undo_last_merge", LAST),
        ('2', '1', "undo_goal", GOAL),
    ] {
        let mut data = finished(&[(action, accepted())]);
        at(&mut data, SETTLED, refusal());
        let mut r = menu(&data);
        ask(&mut r, choice);
        r.key(other);
        r.settle();
        assert_eq!(sent(&r), [want]);
        assert!(r.draw().contains(ko(T::KeysDialog)), "{}", r.draw());
        r.enter();
        r.until("the answer", |r| r.sent().len() == 2);
        r.until_shown(ko(T::Settling));
        refused(&end_of_checks(&mut r, SETTLED), CHECK);
        assert_eq!(sent(&r), [want, "yes ch-0"]);
    }
}

/// Without a last merge the undo of the whole goal is the first choice. A `1` that was meant for
/// the merge must not undo the goal.
#[test]
fn a_one_meant_for_the_merge_does_not_undo_the_goal_that_took_its_place() {
    let mut data = finished(&[("undo_goal", accepted())]);
    let mut merged = data["script"][0].clone();
    assert_eq!(merged["event"]["card"]["state"], "merged");
    merged["event"]["card"]["card_id"] = json!("C00030");
    at(&mut data, FINISHED + 5.0, [merged["event"].take()]);
    let mut r = menu(&data);
    assert!(r.draw().contains(ko(T::UndoLast)));
    let mut next = data["queries"]["briefing"].clone();
    next["undo_merge_id"] = Value::Null;
    r.wire
        .answers
        .lock()
        .unwrap()
        .insert("briefing".into(), next);
    r.advance(10.0);
    // The person's clock stands still, so nothing of the new menu can have been read.
    let end = Instant::now() + LIMIT;
    while r.draw().contains(ko(T::UndoLast)) || r.screen.looking() {
        assert!(Instant::now() < end, "the old menu stays:\n{}", r.draw());
        thread::sleep(Duration::from_millis(2));
    }
    let shown = r.draw();
    assert!(
        !shown.contains(ko(T::UndoLast)) && shown.contains("1  G3"),
        "{shown}"
    );
    r.key('1');
    assert!(r.none_sent(), "sent before it could be read");
    // Read, it is the choice that the screen shows.
    r.settle();
    ask(&mut r, '1');
    assert_eq!(sent(&r), [GOAL]);
}
