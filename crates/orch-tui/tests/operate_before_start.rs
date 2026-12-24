//! What orch knows before a goal starts: which kind of work it takes the goal for, why the
//! questions are general ones, and what it did to a card of the plan (DESIGN.md §25.1, §25.4).
//! And a text that is typed before its input line is there.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionKind, GoalPhase};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::time::Duration;

const FIXED: &str = "정해 둔 질문";

#[test]
fn the_questions_say_which_playbook_orch_guesses() {
    let mut data = scenario("s0_three_questions");
    let guess = json!({"playbook": "bugfix",
        "reason": {"key": "playbook.signal.stack_trace", "args": {}, "text_args": {}}});
    for step in data["script"].as_array_mut().unwrap() {
        if let Some(session) = step["event"].get_mut("session") {
            session["playbook_guess"] = guess.clone();
        }
    }
    let mut r = Rig::start(&data, 5.0, OPERATE);
    let shown = r.draw();
    let title = ko(T::PlaybookGuess).split('{').next().unwrap();
    let line = shown.lines().find(|l| l.contains(title)).unwrap();
    assert!(line.contains(ko(T::Bugfix)), "{line}");
    // The question to answer is in view beside it, also on a small window.
    for size in [(80, 24), (48, 15)] {
        r.size = size;
        r.settle();
        assert!(r.draw().contains("▸ 1/3"), "{}", r.draw());
    }
    let mut r = Rig::load("s0_three_questions", 5.0);
    assert!(!r.draw().contains(title));
}

#[test]
fn built_in_questions_say_that_they_are_built_in() {
    let mut r = Rig::load("s0_no_route_waits", 45.0);
    let shown = r.draw();
    assert!(shown.contains(FIXED) && shown.contains("1/"), "{shown}");
    assert_eq!(r.screen.open_goal(), Some("G1"));

    // Those of another goal say nothing about this one.
    let mut data = scenario("s0_no_route_waits");
    for step in data["script"].as_array_mut().unwrap() {
        if let Some(banner) = step["event"].get_mut("banner") {
            banner["message"]["args"]["goal_id"] = json!("G9");
        }
    }
    let mut r = Rig::start(&data, 45.0, OPERATE);
    let shown = r.draw();
    assert!(shown.contains("1/") && !shown.contains(FIXED), "{shown}");
}

#[test]
fn the_plan_shows_the_notes_of_a_card_under_it() {
    let mut r = Rig::load("s3_plan_facts", 10.0);
    r.size = (140, 60);
    let shown = r.draw();
    let lines: Vec<_> = shown.lines().map(str::trim).collect();
    let at = |text: &str| {
        let found = lines.iter().position(|l| l.contains(text));
        found.unwrap_or_else(|| panic!("no {text}:\n{shown}"))
    };
    let raised = at("크기를 한 단계 올림");
    assert!(lines[raised - 1].contains("마감일 칸 더하기"), "{shown}");
    assert!(at("마감일 순 정렬") < at("tests/test_sort.py"));
    assert!(at("README.md") < at("정렬 수락 테스트"), "{shown}");
}

/// A design whose second version has only just come.
fn new_page() -> Rig {
    let mut data = scenario("s1_stale_confirm");
    data["responses"] = json!([{"match": {"action": "blueprint_confirm"},
        "response": {"request_id": "", "status": "done"}}]);
    let mut r = Rig::start(&data, 7.0, OPERATE);
    r.advance(20.0);
    r.until_shown("v2");
    r
}

fn wait(r: &mut Rig, ms: u64) {
    r.now += Duration::from_millis(ms);
    r.draw();
}

#[test]
fn a_text_typed_before_its_line_opens_approves_nothing() {
    let mut r = new_page();
    r.key('e');
    assert_eq!(r.screen.notice(), Some(T::Changed));
    // Among the letters are the keys that change, cancel and leave the page.
    for c in "make q better".chars() {
        wait(&mut r, 120);
        r.key(c);
        if c == 'm' {
            assert_eq!(r.screen.notice(), Some(T::TypedAhead));
        }
        // The key that opens the line does so as soon as the page may be acted on.
        if r.draw().contains(ko(T::AskRevise)) {
            break;
        }
    }
    assert!(r.none_sent());

    let mut r = new_page();
    r.key('e');
    for c in "이름을 바꿔 줘".chars().filter(|c| *c != 'ㄷ') {
        wait(&mut r, 100);
        r.key(c);
    }
    wait(&mut r, 100);
    r.enter();
    r.settle();
    assert!(r.none_sent());
    assert_eq!(r.phase(), GoalPhase::Blueprint);
    assert_eq!(r.screen.notice(), Some(T::TypedAhead));

    // An Enter that is meant approves the design.
    r.enter();
    r.until("the approval", |r| !r.sent().is_empty());
    assert_eq!(r.kinds(), [ActionKind::BlueprintConfirm]);
}

/// While Auto counts down, `e` only stops the countdown.
#[test]
fn a_text_typed_while_the_countdown_stops_approves_nothing() {
    let mut r = Rig::load("s1_auto_hold", 7.0);
    r.key('e');
    r.until_shown(ko(T::AutoWaits));
    for c in "이름".chars() {
        wait(&mut r, 100);
        r.key(c);
    }
    wait(&mut r, 1000);
    r.enter();
    r.settle();
    assert_eq!(r.kinds(), [ActionKind::BlueprintHold]);
    assert_eq!(r.screen.notice(), Some(T::TypedAhead));
}

#[test]
fn after_a_pause_and_for_reading_every_key_works_again() {
    let mut r = new_page();
    r.key('e');
    wait(&mut r, 100);
    r.press(KeyCode::PageDown);
    wait(&mut r, 1600);
    r.key('k');
    assert!(r.draw().contains(ko(T::PickPlaybook)), "{}", r.draw());

    let mut r = new_page();
    r.key('e');
    wait(&mut r, 800);
    r.key('e');
    assert!(r.draw().contains(ko(T::AskRevise)), "{}", r.draw());
}

#[test]
fn nothing_is_said_about_a_plan_without_notes() {
    let mut data = scenario("s3_plan_facts");
    for step in data["script"].as_array_mut().unwrap() {
        if let Some(Value::Array(cards)) = step["event"].pointer_mut("/session/plan/cards") {
            cards.iter_mut().for_each(|card| {
                card.as_object_mut().unwrap().remove("notes");
            });
        }
    }
    let mut r = Rig::start(&data, 10.0, OPERATE);
    r.size = (140, 60);
    let shown = r.draw();
    assert!(shown.contains("정렬 수락 테스트") && !shown.contains("README.md"));
}
