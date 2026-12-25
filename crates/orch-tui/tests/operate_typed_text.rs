//! A text whose input line is not there: pasted after the line did not open, or typed on after the
//! line closed. None of it runs a key of the page, and its Enter approves nothing (DESIGN.md
//! §26.11). A key that is meant still works.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::{Event, KeyCode};
use orch_contract::{ActionKind, ActionParams, GoalPhase};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::{sync::atomic::Ordering::SeqCst, time::Duration};

fn done(action: &str) -> Value {
    json!({"match": {"action": action}, "response": {"request_id": "", "status": "done"}})
}

fn wait(r: &mut Rig, ms: u64) {
    r.now += Duration::from_millis(ms);
    r.draw();
}

fn type_text(r: &mut Rig, text: &str) {
    for c in text.chars() {
        wait(r, 150);
        r.key(c);
    }
    wait(r, 150);
}

fn paste(r: &mut Rig, text: &str) {
    assert!(!r.screen.handle(Event::Paste(text.into()), r.now));
    r.draw();
}

/// A design whose second version has only just come, so `e` cannot open its line yet.
fn new_page() -> Rig {
    let mut data = scenario("s1_stale_confirm");
    data["responses"] = json!([done("blueprint_confirm")]);
    let mut r = Rig::start(&data, 7.0, OPERATE);
    r.advance(20.0);
    r.until_shown("v2");
    r.key('e');
    assert_eq!(r.screen.notice(), Some(T::Changed));
    r
}

/// The next Enter is meant, so it approves the design.
fn approves(r: &mut Rig) {
    assert!(r.none_sent());
    assert_eq!(r.phase(), GoalPhase::Blueprint);
    r.settle();
    r.enter();
    r.until("the approval", |r| !r.sent().is_empty());
    assert_eq!(r.kinds(), [ActionKind::BlueprintConfirm]);
}

#[test]
fn a_pasted_text_without_a_line_approves_nothing_however_late_its_enter_is() {
    for (before, after) in [(200, 200), (200, 1600), (200, 60_000), (5000, 3000)] {
        let mut r = new_page();
        wait(&mut r, before);
        paste(&mut r, "use argon2\ninstead of bcrypt");
        assert_eq!(r.screen.notice(), Some(T::TypedAhead));
        wait(&mut r, after);
        // Reading the page does not end the text.
        r.press(KeyCode::PageDown);
        r.enter();
        assert_eq!(r.screen.notice(), Some(T::TypedAhead), "{before} {after}");
        approves(&mut r);
    }
}

#[test]
fn a_pasted_text_leaves_the_line_to_the_key_that_opens_it() {
    let mut r = new_page();
    wait(&mut r, 200);
    paste(&mut r, "use argon2");
    wait(&mut r, 1600);
    r.key('e');
    let shown = r.draw();
    assert!(r.screen.cursor().is_some(), "{shown}");
    paste(&mut r, "use argon2");
    assert!(r.draw().contains("use argon2"));
}

/// The countdown has not stopped yet, so the answer to `e` is still out.
#[test]
fn a_text_pasted_while_the_countdown_stops_approves_nothing() {
    let mut r = Rig::load("s1_auto_hold", 7.0);
    r.wire.hold_answer.store(true, SeqCst);
    r.key('e');
    assert!(r.screen.busy());
    wait(&mut r, 200);
    paste(&mut r, "use argon2");
    r.wire.hold_answer.store(false, SeqCst);
    r.until_shown(ko(T::AutoWaits));
    wait(&mut r, 3000);
    r.enter();
    r.settle();
    assert_eq!(r.kinds(), [ActionKind::BlueprintHold]);
    assert_eq!(r.screen.notice(), Some(T::TypedAhead));
}

/// An answer is being typed when the questions end somewhere else and a design comes.
fn closed_line(text: &str) -> Rig {
    let mut data = scenario("s0_three_questions");
    let design = scenario("s1_web")["script"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step["event"].clone())
        .rfind(|e| e["kind"] == "phase0_update" && e["session"]["phase"] == "blueprint")
        .unwrap();
    let phase = json!({"kind": "goal_phase", "goal_id": "G1", "phase": "blueprint",
        "prev": "questioning"});
    let script = data["script"].as_array_mut().unwrap();
    script.extend([phase, design].map(|event| json!({"after_s": 30.0, "event": event})));
    data["responses"] = json!([done("blueprint_confirm"), done("blueprint_revise")]);
    let mut r = Rig::start(&data, 5.0, OPERATE);
    r.key('4');
    type_text(&mut r, text);
    assert!(r.screen.cursor().is_some());
    r.advance(30.0);
    r.until("the closed line", |r| r.screen.cursor().is_none());
    assert_eq!(r.screen.notice(), Some(T::DraftDropped));
    r
}

#[test]
fn a_text_goes_on_after_its_line_closed_and_runs_no_key() {
    // Among the letters are the keys that change the design, cancel it and leave the page.
    for text in [
        "o two days",
        "bb and tests",
        "make q cheaper",
        "ㅇ이름을 ㄷ 바꿔",
    ] {
        let mut r = closed_line("tw");
        type_text(&mut r, text);
        // What became of the text stays on the screen.
        assert_eq!(r.screen.notice(), Some(T::DraftDropped), "{text}");
        assert!(r.screen.cursor().is_none(), "{}", r.draw());
        r.enter();
        assert_eq!(r.screen.notice(), Some(T::DraftDropped), "{text}");
        approves(&mut r);
    }
    // The person thought about the last word, or was at its end already.
    let mut r = closed_line("two days");
    wait(&mut r, 5000);
    r.enter();
    approves(&mut r);
}

#[test]
fn a_key_pressed_slowly_is_not_dropped_for_ever() {
    // `c` asks the engine, `k` opens a list.
    for key in ['c', 'k'] {
        let mut r = new_page();
        for n in 1.. {
            assert!(n <= 3, "{key} was dropped {n} times");
            wait(&mut r, 1000);
            r.key(key);
            if r.screen.busy() || r.draw().contains(ko(T::PickPlaybook)) {
                break;
            }
        }
    }
    // The key that opens the line too, after a letter of a text.
    let mut r = new_page();
    wait(&mut r, 1000);
    r.key('a');
    for _ in 0..3 {
        wait(&mut r, 1000);
        r.key('e');
    }
    r.draw();
    assert!(r.screen.cursor().is_some());
    assert!(r.none_sent());
}

/// Twice the same letter is in many words.
#[test]
fn a_text_typed_slowly_still_approves_nothing() {
    let mut r = new_page();
    for c in "success, cc me".chars() {
        wait(&mut r, 1000);
        r.key(c);
        assert_eq!(r.screen.notice(), Some(T::TypedAhead), "{c}\n{}", r.draw());
    }
    wait(&mut r, 1000);
    r.enter();
    approves(&mut r);
}

#[test]
fn a_question_that_4_brought_back_takes_the_first_answer() {
    let hidden = || {
        let mut r = Rig::load("s0_three_questions", 5.0);
        r.size = (48, 15);
        r.settle();
        r.press(KeyCode::End);
        r.settle();
        r.key('4');
        assert_eq!(r.screen.notice(), Some(T::RowHidden), "{}", r.draw());
        r
    };
    for key in ['1', 's', 'ㄴ'] {
        let mut r = hidden();
        wait(&mut r, 1000);
        r.key(key);
        r.until("the answer", |r| !r.sent().is_empty());
        assert_eq!(r.kinds(), [ActionKind::Phase0Answer], "{key}");
    }
    let mut r = hidden();
    wait(&mut r, 1000);
    r.key('4');
    r.draw();
    assert!(r.screen.cursor().is_some());
}

#[test]
fn a_new_goal_typed_while_an_answer_is_out_runs_no_key_of_the_home() {
    let mut data = scenario("package_request_review");
    data["responses"] = json!([{"match": {"action": "package_decide"},
        "response": {"request_id": "", "status": "rejected"}}]);
    let mut r = Rig::home_at(&data, 10.0, OPERATE);
    r.wire.hold_answer.store(true, SeqCst);
    r.key('x');
    assert!(r.screen.busy());
    wait(&mut r, 1000);
    r.key('/');
    assert_eq!(r.screen.notice(), Some(T::LineWaits));
    assert!(r.draw().contains(ko(T::LineWaits)));
    r.wire.hold_answer.store(false, SeqCst);
    // The person types on without a pause.
    r.until_still("the answer", |r| !r.screen.busy());
    type_text(&mut r, "add x to it");
    r.enter();
    r.idle();
    assert_eq!(r.sent().len(), 1, "{:?}", r.sent());
    let ActionParams::PackageDecide { request_id, .. } = &r.sent()[0].params else {
        panic!()
    };
    assert_eq!(request_id, "D7");
    assert_eq!(r.screen.open_goal(), None);

    r.key('/');
    type_text(&mut r, "add x to it");
    assert!(r.screen.cursor().is_some());
    assert!(r.draw().contains("add x to it"));
}
