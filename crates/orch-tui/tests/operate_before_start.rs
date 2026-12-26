//! What orch knows before a goal starts: which kind of work it takes the goal for, why the
//! questions are general ones, and what it did to a card of the plan (DESIGN.md §25.1, §25.4).
//! And a text that is typed before its input line is there.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use orch_contract::{ActionKind, GoalPhase};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::{sync::atomic::Ordering::SeqCst, time::Duration};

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

/// The page of a goal whose questions came to nothing, with this message instead.
fn told(data: &mut Value, key: &str, goal: &str) {
    for step in data["script"].as_array_mut().unwrap() {
        if let Some(banner) = step["event"].get_mut("banner") {
            banner["message"]["key"] = json!(key);
            banner["message"]["args"]["goal_id"] = json!(goal);
        }
    }
}

/// The page of G1 at its design.
fn page(data: &Value) -> String {
    let mut r = Rig::start(data, 45.0, OPERATE);
    if r.screen.open_goal().is_none() {
        r.key('g');
        r.settle();
    }
    assert_eq!(r.screen.open_goal(), Some("G1"));
    r.draw()
}

#[test]
fn a_goal_without_questions_says_on_the_home_and_at_its_design_that_the_ai_decides() {
    const NONE: &str = "질문 없이 AI가 알아서 정합니다";
    let data = scenario("s0_no_route_waits");
    let mut r = Rig::home_at(&data, 45.0, OPERATE);
    let shown = r.draw();
    assert!(shown.contains(NONE), "{shown}");

    // While the design is made, and once it is there.
    let mut made = data.clone();
    let design = scenario("s1_web")["script"][0]["event"]["session"]["blueprint"].clone();
    assert!(design.is_object());
    for step in made["script"].as_array_mut().unwrap() {
        if step["event"]["kind"] == "phase0_update" && step["after_s"] == 40 {
            step["event"]["session"]["blueprint"] = design.clone();
        }
    }
    for data in [&data, &made] {
        let shown = page(data);
        assert!(shown.contains(NONE) && !shown.contains("1/"), "{shown}");
    }

    // That of another goal says nothing about this one.
    let mut other = data.clone();
    told(&mut other, "phase0.no_questions", "G9");
    let shown = page(&other);
    assert!(!shown.contains(NONE), "{shown}");
    // An older recording said that built-in questions were asked, and is still read.
    let mut older = data;
    told(&mut older, "phase0.fixed_questions", "G1");
    let shown = page(&older);
    assert!(shown.contains(FIXED), "{shown}");
}

#[test]
fn the_plan_shows_the_notes_of_a_card_under_it() {
    let mut r = Rig::load("s3_plan_facts", 10.0);
    r.size = (140, 60);
    r.key('s');
    r.settle();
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

#[test]
fn the_plan_names_the_personal_skills_each_card_gets() {
    let mut data = scenario("s3_plan_facts");
    let cards = &mut data["script"][0]["event"]["session"]["plan"]["cards"];
    assert_eq!(cards[0]["skills"], json!(["cli-style"]));
    cards[2]["skills"] = json!([]);
    let mut r = Rig::start(&data, 10.0, OPERATE);
    r.size = (140, 60);
    let named = format!("{}: cli-style", ko(T::Skills));
    assert!(!r.draw().contains(&named), "a detail, so it is folded");
    r.settle();
    r.key('s');
    let shown = r.draw();
    let (_, first) = shown.split_once("마감일 칸 더하기").unwrap();
    let (first, rest) = first.split_once("마감일 순 정렬").unwrap();
    assert!(first.contains(&named), "{shown}");
    assert!(!rest.contains(&ko(T::Skills).to_owned()), "{shown}");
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

/// Type at an even speed, and check that no line opens in the middle of the text.
fn type_text(r: &mut Rig, text: &str) {
    for c in text.chars() {
        wait(r, 150);
        r.key(c);
        let shown = r.draw();
        assert!(r.screen.cursor().is_none(), "{c} opened a line:\n{shown}");
    }
}

#[test]
fn a_text_typed_before_its_line_opens_approves_nothing() {
    // Among the letters are the keys that change, cancel and leave the page, and the one that
    // opens the line: soon after the first press, and long after it.
    for text in [
        "use argon",
        "make q better",
        "add a dark theme switch",
        "ㅇ이름을 ㄷ 바꿔 줘",
    ] {
        let mut r = new_page();
        r.key('e');
        assert_eq!(r.screen.notice(), Some(T::Changed));
        type_text(&mut r, text);
        assert_eq!(r.screen.notice(), Some(T::TypedAhead), "{text}");
        // A correction and a new line belong to the text too.
        wait(&mut r, 150);
        r.press(KeyCode::Backspace);
        wait(&mut r, 150);
        assert!(!r.event(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)));
        type_text(&mut r, "k more");
        wait(&mut r, 150);
        r.enter();
        r.settle();
        assert!(r.none_sent(), "{text}");
        assert_eq!(r.phase(), GoalPhase::Blueprint);
        assert_eq!(r.screen.notice(), Some(T::TypedAhead));

        // An Enter that is meant approves the design.
        r.enter();
        r.until("the approval", |r| !r.sent().is_empty());
        assert_eq!(r.kinds(), [ActionKind::BlueprintConfirm]);
    }
}

/// Screen 3 with a countdown, whose stop shows after the engine took it.
fn launch(seconds: f64) -> Rig {
    let mut data = scenario("s3_launch_countdown");
    let script = data["script"].as_array_mut().unwrap();
    script.retain(|step| step["after_s"].as_f64().unwrap() < 30.0);
    data["responses"] = json!([
        {"match": {"action": "launch_hold"},
         "response": {"request_id": "", "status": "accepted"},
         "events": [{"kind": "countdown", "goal_id": "G1", "purpose": "launch",
            "deadline_at": null}]},
        {"match": {"action": "launch_now"},
         "response": {"request_id": "", "status": "accepted"}}]);
    Rig::start(&data, seconds, OPERATE)
}

#[test]
fn a_text_typed_on_a_plan_that_has_just_come_starts_nothing() {
    let mut r = launch(1.0);
    r.draw_goal();
    r.advance(16.0);
    r.until_shown(ko(T::AutoLaunch));
    r.key('e');
    assert_eq!(r.screen.notice(), Some(T::Changed));
    type_text(&mut r, "add cache tests");
    wait(&mut r, 150);
    r.enter();
    r.settle();
    assert!(r.none_sent());
    assert_eq!(r.screen.notice(), Some(T::TypedAhead));
    r.enter();
    r.until("the start", |r| !r.sent().is_empty());
    assert_eq!(r.kinds(), [ActionKind::LaunchNow]);
}

/// The line that waits for the countdown to stop does not open for the rest of the text.
#[test]
fn a_text_typed_while_the_plan_stops_counting_is_not_cut_in_two() {
    let mut r = launch(17.0);
    r.wire.hold_answer.store(true, SeqCst);
    r.key('e');
    type_text(&mut r, "add ");
    r.wire.hold_answer.store(false, SeqCst);
    r.until_shown(ko(T::LaunchWaits));
    type_text(&mut r, "e2e tests");
    wait(&mut r, 150);
    r.enter();
    r.settle();
    assert_eq!(r.kinds(), [ActionKind::LaunchHold]);
    assert!(r.screen.cursor().is_none());
    r.key('e');
    let shown = r.draw();
    assert!(r.screen.cursor().is_some(), "{shown}");
}

/// `4` for a question that is out of view only brings it back.
#[test]
fn a_text_typed_for_a_hidden_question_ends_no_questions() {
    let mut r = Rig::load("s0_three_questions", 5.0);
    r.size = (48, 15);
    r.settle();
    r.press(KeyCode::End);
    r.settle();
    r.key('4');
    assert_eq!(r.screen.notice(), Some(T::RowHidden), "{}", r.draw());
    type_text(&mut r, "1 day");
    wait(&mut r, 800);
    r.enter();
    r.settle();
    assert!(r.none_sent());
    assert_eq!(r.phase(), GoalPhase::Questioning);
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
    r.key('s');
    r.settle();
    let shown = r.draw();
    assert!(shown.contains("정렬 수락 테스트") && !shown.contains("README.md"));
}
