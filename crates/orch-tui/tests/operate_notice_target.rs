//! The word on a request that the person went away from names its goal, and only then: on
//! another goal or on the home it would read as one about what is shown there (DESIGN.md §25).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_mock::MockEngine;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::sync::atomic::Ordering::SeqCst;

const G1: &str = "목표 G1 · ";

/// Two goals at the same stage of the scenario, each waiting for the person. The engine gives
/// `response` to every request.
fn two_goals(name: &str, seconds: f64, response: Value) -> Value {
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
    data["responses"] = ["phase0_answer", "blueprint_cancel"]
        .iter()
        .map(|action| json!({"match": {"action": action}, "response": response}))
        .collect();
    data
}

fn done() -> Value {
    json!({"request_id": "", "status": "done"})
}

/// A refusal with its reason, as the settings scenario words it.
fn refused() -> Value {
    let all = scenario("home_single_judge")["responses"].clone();
    let mut all = all.as_array().unwrap().iter();
    let one = all.find(|r| r["response"]["error"]["code"] == "refused");
    one.unwrap()["response"].clone()
}

fn refusal() -> String {
    format!("{} · orch 엔진이 요청을 거절했습니다.", ko(T::Rejected))
}

/// Where the person is when the answer comes.
#[derive(Clone, Copy, Debug, PartialEq)]
enum At {
    Asked,
    Other,
    Home,
}

fn ask(data: &Value, key: char, at: At) -> Rig {
    let mut r = Rig::start(data, 0.0, OPERATE);
    assert_eq!(r.screen.open_goal(), Some("G1"));
    r.wire.hold_answer.store(true, SeqCst);
    r.key(key);
    r.until("the request", |r| r.wire.waiting.load(SeqCst));
    go(&mut r, at);
    r
}

fn go(r: &mut Rig, at: At) {
    match at {
        At::Asked => {}
        At::Other => r.press(KeyCode::Tab),
        At::Home => {
            r.key('g');
            if r.screen.open_goal().is_some() {
                r.press(KeyCode::Esc);
            }
        }
    }
    let open = match at {
        At::Asked => Some("G1"),
        At::Other => Some("G2"),
        At::Home => None,
    };
    assert_eq!(r.screen.open_goal(), open);
    r.settle();
}

fn release(r: &mut Rig) {
    r.wire.hold_answer.store(false, SeqCst);
}

/// Without spaces, so that no break of a line can split what is looked for.
fn squash(text: &str) -> String {
    text.split_whitespace().collect()
}

/// `text` is there, after the name of the goal unless its page is open.
fn named(r: &mut Rig, at: At, text: &str) {
    let shown = r.draw();
    let (flat, text) = (squash(&shown), squash(text));
    let labelled = flat.contains(&(squash(G1) + &text));
    assert!(flat.contains(&text), "{at:?} {text}:\n{shown}");
    assert_eq!(labelled, at != At::Asked, "{at:?} {text}:\n{shown}");
}

const PLACES: [At; 3] = [At::Asked, At::Other, At::Home];

#[test]
fn a_recorded_answer_names_the_goal_that_was_left() {
    for at in PLACES {
        let mut r = ask(&two_goals("s0_three_questions", 5.0, done()), '1', at);
        named(&mut r, at, ko(T::Sending));
        release(&mut r);
        r.until("the answer", |r| r.screen.notice() == Some(T::Done));
        named(&mut r, at, ko(T::Done));
    }
}

#[test]
fn a_request_that_was_only_taken_names_the_goal_that_was_left() {
    for at in PLACES {
        let mut r = ask(&two_goals("s0_three_questions", 5.0, done()), '1', at);
        r.wire.fate.store(ACCEPT, SeqCst);
        release(&mut r);
        r.until("the answer", |r| r.screen.notice() == Some(T::Received));
        named(&mut r, at, ko(T::Settling));
    }
}

#[test]
fn a_refusal_and_its_reason_name_the_goal_that_was_left() {
    for at in PLACES {
        let mut r = ask(&two_goals("s0_three_questions", 5.0, refused()), '1', at);
        release(&mut r);
        r.until("the answer", |r| r.screen.notice() == Some(T::Rejected));
        named(&mut r, at, &refusal());
    }
}

#[test]
fn a_changed_version_names_the_goal_that_was_left() {
    for at in PLACES {
        let stale = json!({"request_id": "", "status": "stale"});
        let mut r = ask(&two_goals("s1_web", 7.0, stale), 'c', at);
        release(&mut r);
        r.until("the answer", |r| r.screen.notice() == Some(T::Stale));
        named(&mut r, at, ko(T::Stale));
    }
}

/// Unknown stays unknown, and so does the state that comes after it.
#[test]
fn an_unknown_result_names_the_goal_that_was_left() {
    for at in PLACES {
        let data = two_goals("s1_web", 7.0, done());
        let mut r = ask(&data, 'c', at);
        r.wire.fate.store(DROP, SeqCst);
        release(&mut r);
        r.until("the answer", |r| r.screen.notice() == Some(T::NoAnswer));
        named(&mut r, at, ko(T::NoAnswer));
    }
}

#[test]
fn a_lost_connection_names_the_goal_that_was_left() {
    for at in PLACES {
        let mut r = ask(&two_goals("s1_web", 7.0, done()), 'c', at);
        r.wire.lose_answer.store(true, SeqCst);
        release(&mut r);
        r.until("the loss", |r| r.screen.notice() == Some(T::Unknown));
        named(&mut r, at, ko(T::Unknown));
        r.wire.down.store(false, SeqCst);
        r.until("a connection", |r| r.screen.connected());
        assert_eq!(r.screen.notice(), Some(T::Unknown));
        named(&mut r, at, ko(T::Unknown));
    }
}

/// The word is told on the page of its goal and stays when the person goes home.
#[test]
fn a_result_gets_its_goal_when_the_page_is_left() {
    let mut r = ask(
        &two_goals("s0_three_questions", 5.0, done()),
        '1',
        At::Asked,
    );
    release(&mut r);
    r.until("the answer", |r| r.screen.notice() == Some(T::Done));
    named(&mut r, At::Asked, ko(T::Done));
    r.key('g');
    named(&mut r, At::Home, ko(T::Done));
}

/// The state that comes after an unknown result is still no result.
#[test]
fn a_new_state_after_an_unknown_result_names_the_goal_that_was_left() {
    for at in PLACES {
        let data = two_goals("s0_three_questions", 5.0, done());
        let mut r = ask(&data, '1', at);
        r.wire.lose_answer.store(true, SeqCst);
        release(&mut r);
        r.until("the loss", |r| r.screen.notice() == Some(T::Unknown));
        let mut later = data.clone();
        later["snapshot"]["phase0"][0]["questions"][0]["prompt"]["text"] = json!("changed");
        *r.mock.lock().unwrap() = MockEngine::from_json(&later.to_string()).unwrap();
        r.wire.down.store(false, SeqCst);
        r.until("the state", |r| r.screen.notice() == Some(T::NewState));
        named(&mut r, at, ko(T::NewState));
        assert!(!r.draw().contains(ko(T::Done)));
    }
}

/// The Enter for the engine's own question is about the goal of the first request.
#[test]
fn a_confirmed_request_names_the_goal_that_was_left() {
    let mut data = two_goals("s1_web", 7.0, done());
    let arena = scenario("s3_arena");
    let mut answers = arena["responses"].as_array().unwrap().iter();
    let asks = answers.find(|r| r["response"]["status"] == "needs_confirm");
    let mut asks = asks.unwrap()["response"].clone();
    asks["challenge"]["op"] = json!("blueprint_cancel");
    asks["challenge"]["op_label"]["key"] = json!("action.blueprint_cancel.label");
    data["responses"] = json!([
        {"match": {"action": "blueprint_cancel"}, "response": asks},
        {"match": {"action": "confirm"}, "response": done()},
    ]);
    let mut r = ask(&data, 'c', At::Asked);
    release(&mut r);
    r.until_shown(ko(T::KeysDialog));
    r.settle();
    r.enter();
    r.until("the answer", |r| r.screen.notice() == Some(T::Done));
    named(&mut r, At::Asked, ko(T::Done));
    // The page still waits for the new state, and the other goal can be read meanwhile.
    go(&mut r, At::Other);
    named(&mut r, At::Other, ko(T::Settling));
}

/// On the smallest window the name takes nothing from the result, its reason or a full stop.
#[test]
fn a_narrow_window_shows_the_goal_and_the_whole_result() {
    let stale = json!({"request_id": "", "status": "stale"});
    let cases = [
        (refused(), RUN, T::Rejected, refusal()),
        (stale, RUN, T::Stale, ko(T::Stale).to_owned()),
        (done(), DROP, T::NoAnswer, ko(T::NoAnswer).to_owned()),
    ];
    for size in [(48, 15), (60, 20), (80, 24)] {
        for at in PLACES {
            for (response, fate, notice, text) in &cases {
                let data = two_goals("s0_three_questions", 5.0, response.clone());
                let mut r = ask(&data, '1', at);
                r.size = size;
                r.wire.fate.store(*fate, SeqCst);
                release(&mut r);
                r.until("the answer", |r| r.screen.notice() == Some(*notice));
                named(&mut r, at, text);
                assert!(r.draw().contains(ko(T::StopKey)), "{size:?} {at:?}");
            }
            let mut r = ask(&two_goals("s0_three_questions", 5.0, done()), '1', at);
            r.size = size;
            r.wire.lose_answer.store(true, SeqCst);
            release(&mut r);
            r.until("the loss", |r| r.screen.notice() == Some(T::Unknown));
            named(&mut r, at, ko(T::Unknown));
        }
    }
}

/// The home says that everything is stopped, also under a long result. The result is that of
/// feedback, which is told after the input line has closed.
#[test]
fn a_result_does_not_cover_a_full_stop_on_the_home() {
    let mut data = scenario("home_stopped");
    data["snapshot"]["engine"]["stops"][0]["scope"] = json!("all");
    let taken = scenario("feedback_applied")["responses"][0]["response"].clone();
    data["responses"] = json!([{"match": {"action": "feedback_submit"}, "response": taken}]);
    data["script"] = json!([]);
    let mut r = Rig::start(&data, 0.0, OPERATE);
    r.size = (48, 15);
    r.press(KeyCode::Esc);
    assert_eq!(r.screen.open_goal(), None);
    let state = r.mock.lock().unwrap().state().clone();
    r.screen.home_mut().refresh(Some(&state));
    let quiet = r.draw();
    // The row that says why nothing runs, and the row of keys below it.
    let why = quiet.lines().position(|l| l.contains("병목  전체 멈춤"));
    let before: Vec<_> = quiet.lines().skip(why.unwrap()).take(2).collect();
    r.key('g');
    let goal = r.screen.open_goal().unwrap().to_owned();
    r.settle();
    r.key('f');
    r.key('x');
    r.settle();
    r.enter();
    r.until("the answer", |r| {
        r.screen.notice() == Some(T::FeedbackReceived)
    });
    let text = squash(&format!("목표 {goal} · {}", ko(T::FeedbackReceived)));
    assert!(!squash(&r.draw()).contains(&text));
    r.press(KeyCode::Esc);
    assert_eq!(r.screen.open_goal(), None);
    let shown = r.draw();
    assert!(squash(&shown).contains(&text), "{shown}");
    let rows: Vec<_> = shown.lines().collect();
    assert!(rows.windows(2).any(|two| two == before), "{shown}");
}

/// A pause of the whole queue is about no goal, whichever page it was sent from.
#[test]
fn a_request_about_everything_names_no_goal() {
    let mut data = scenario("feedback_applied");
    data["responses"] = json!([{"match": {"action": "pause"}, "response": done()}]);
    data["script"] = json!([]);
    let mut r = Rig::start(&data, 0.0, OPERATE);
    r.key('g');
    r.settle();
    r.wire.hold_answer.store(true, SeqCst);
    r.key('p');
    r.until("the request", |r| r.wire.waiting.load(SeqCst));
    r.press(KeyCode::Esc);
    assert_eq!(r.screen.open_goal(), None);
    release(&mut r);
    r.until("the answer", |r| r.screen.notice() == Some(T::Done));
    assert!(r.sent()[0].target.is_none());
    let shown = r.draw();
    assert!(
        shown.contains(&format!("{} · {}", ko(T::StopKey), ko(T::Done))),
        "{shown}"
    );
}

#[test]
fn a_new_goal_whose_start_is_unknown_gets_no_name() {
    let mut data = two_goals("s0_three_questions", 5.0, done());
    data["queries"]["folder"] = scenario("s0_plain_folder")["queries"]["folder"].clone();
    data["queries"]["folder"]["kind"] = json!("git");
    let mut r = Rig::start(&data, 0.0, OPERATE);
    go(&mut r, At::Home);
    r.key('/');
    r.key('x');
    r.settle();
    r.until("the folder", |r| r.wire.polls.load(SeqCst) > 0);
    let end = std::time::Instant::now() + LIMIT;
    while r.draw().contains(ko(T::Loading)) {
        assert!(std::time::Instant::now() < end);
    }
    r.settle();
    r.wire.fate.store(DROP, SeqCst);
    r.enter();
    r.until("the answer", |r| r.screen.notice() == Some(T::NoAnswer));
    let shown = squash(&r.draw());
    assert!(shown.contains(&squash(ko(T::NoAnswer))));
    assert!(
        !shown.contains(&squash(&format!("· {}", ko(T::NoAnswer)))),
        "{shown}"
    );
}

#[test]
fn a_wait_that_a_restart_ends_names_the_goal_that_was_left() {
    for at in PLACES {
        let data = two_goals("s0_three_questions", 5.0, done());
        let mut r = ask(&data, '1', at);
        r.wire.fate.store(ACCEPT, SeqCst);
        release(&mut r);
        r.until("the answer", |r| r.screen.notice() == Some(T::Received));
        r.wire.down.store(true, SeqCst);
        r.until("the loss", |r| !r.screen.connected());
        let text = data.to_string().replace("\"run-1\"", "\"run-2\"");
        *r.mock.lock().unwrap() = MockEngine::from_json(&text).unwrap();
        r.wire.down.store(false, SeqCst);
        r.until("the end", |r| r.screen.notice() == Some(T::Unknown));
        named(&mut r, at, ko(T::Unknown));
    }
}

/// The word on a full stop is about no goal, and the wait next to it is about one.
#[test]
fn a_stop_and_a_wait_are_told_apart() {
    let mut data = two_goals("s0_three_questions", 5.0, done());
    let stop = json!({"match": {"action": "stop"}, "response": done()});
    data["responses"].as_array_mut().unwrap().push(stop);
    let mut r = ask(&data, '1', At::Other);
    r.wire.fate.store(ACCEPT, SeqCst);
    release(&mut r);
    r.until("the answer", |r| r.screen.notice() == Some(T::Received));
    r.key('!');
    r.until("the stop", |r| r.screen.notice() == Some(T::StopDone));
    let shown = r.draw();
    let text = format!("{} · {G1}{}", ko(T::StopDone), ko(T::Settling));
    assert!(squash(&shown).contains(&squash(&text)), "{shown}");
    assert!(!squash(&shown).contains(&squash(&format!("{G1}{}", ko(T::StopDone)))));
}

#[test]
fn a_result_and_its_wait_name_their_goal_once() {
    let mut data = two_goals("s1_web", 7.0, done());
    data["responses"][0]["match"]["action"] = json!("blueprint_confirm");
    let mut r = Rig::start(&data, 0.0, OPERATE);
    r.wire.hold_answer.store(true, SeqCst);
    r.enter();
    r.until("the request", |r| r.wire.waiting.load(SeqCst));
    go(&mut r, At::Other);
    release(&mut r);
    r.until("the answer", |r| r.screen.notice() == Some(T::Done));
    let text = format!("{} · {}", ko(T::Done), ko(T::Settling));
    named(&mut r, At::Other, &text);
}
