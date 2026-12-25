//! A page whose newest lookup came too late still shows the answer before it. The page says so
//! whatever else it has to say, `r` reads it again, and one reread is asked for only once.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::ActionKind;
use orch_mock::MockEngine;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::{sync::Arc, thread, time::Duration};

/// The script of `s5_undo` ends with the briefing before this time.
const FINISHED: f64 = 35.0;
const LANDING: &str = "briefing";
/// The smallest window that the page is drawn in.
const SMALLEST: (u16, u16) = (48, 15);

fn lookups(r: &Rig, name: &str) -> usize {
    let lookups = r.wire.lookups.lock().unwrap();
    lookups.iter().filter(|n| *n == name).count()
}

fn slow(r: &Rig, name: Option<&'static str>) {
    *r.wire.slow.lock().unwrap() = name;
}

/// Turns of the terminal loop in which an answer on its way would come in.
fn turns(r: &mut Rig) {
    for _ in 0..20 {
        r.draw();
        thread::sleep(Duration::from_millis(3));
    }
}

/// The landing menu of a finished goal. `merges` makes another card merge, after which the page
/// reads its briefing again.
fn landing(engine: &str) -> (Rig, impl Fn(&mut Rig)) {
    let mut data = scenario("s5_undo");
    data["snapshot"]["engine"]["state"] = json!(engine);
    let script = data["script"].as_array_mut().unwrap();
    let mut merged = script[0].clone();
    merged["event"]["card"]["card_id"] = json!("C00030");
    merged["after_s"] = json!(FINISHED + 5.0);
    script.push(merged);
    let mut r = Rig::start(&data, FINISHED, OPERATE);
    r.size = (110, 80);
    r.key('g');
    r.until_shown(ko(T::Results));
    r.settle();
    r.key('2');
    r.until_shown(ko(T::PickLanding));
    r.settle();
    let merges = move |r: &mut Rig| {
        let mut mock = MockEngine::from_json(&data.to_string()).unwrap();
        mock.advance(FINISHED + 10.0).unwrap();
        *r.mock.lock().unwrap() = mock;
    };
    (r, merges)
}

/// The same menu after that reread came too late.
fn late_landing(engine: &str) -> Rig {
    let (mut r, merges) = landing(engine);
    slow(&r, Some(LANDING));
    merges(&mut r);
    r.until("the late reread", |r| {
        r.screen.notice() == Some(T::LoadFailed)
    });
    r.settle();
    r
}

/// A key pressed five times while the engine still works on the reread.
fn press_during_reread(r: &mut Rig, key: char) {
    let wire = Arc::clone(&r.wire);
    // The lookup waits for this lock inside the engine.
    let held = wire.slow.lock().unwrap();
    for _ in 0..5 {
        r.key(key);
        r.draw();
        r.now += Duration::from_secs(1);
        r.draw();
    }
    drop(held);
    turns(r);
}

#[test]
fn keys_during_a_reread_ask_for_no_other() {
    for key in ['1', 'r'] {
        let mut r = late_landing("running");
        slow(&r, None);
        let before = lookups(&r, LANDING);
        press_during_reread(&mut r, key);
        assert_eq!(lookups(&r, LANDING), before + 1, "{key}");
        assert!(r.none_sent(), "{key}");
        assert!(!r.draw().contains(ko(T::Old)), "{key}\n{}", r.draw());
        // The page is good again, so the choice goes out.
        r.settle();
        r.key('1');
        r.until("the landing", |r| !r.sent().is_empty());
        assert_eq!(r.kinds(), [ActionKind::LandingApply]);
    }
}

#[test]
fn a_reread_that_is_late_again_can_be_asked_for_again() {
    for key in ['1', 'r'] {
        let mut r = late_landing("running");
        let before = lookups(&r, LANDING);
        for n in 1..=3 {
            press_during_reread(&mut r, key);
            assert_eq!(lookups(&r, LANDING), before + n, "{key}");
            assert!(r.draw().contains(ko(T::OldAgain)), "{key}");
            r.settle();
        }
        assert!(r.none_sent() && r.screen.connected(), "{key}");
    }
}

#[test]
fn a_page_with_the_answer_before_a_late_one_names_the_key_that_reads_again() {
    let mut r = late_landing("running");
    let row = |shown: &str, text: T| shown.lines().position(|l| l.contains(ko(text)));
    for size in [SMALLEST, (110, 80)] {
        r.size = size;
        let late = r.draw();
        assert!(late.contains(ko(T::OldAgain)), "{late}");
        // It has a line of its own, so no choice moves or leaves the page for it.
        let (mut good, _) = landing("running");
        good.size = size;
        let good = good.draw();
        for text in [T::PickLanding, T::LandBranchWhat] {
            assert_eq!(row(&late, text), row(&good, text), "{late}\n{good}");
        }
        assert!(row(&late, T::PickLanding).is_some());
    }
}

/// The settings with a changed value, which the engine confirmed, and a list that came too late.
fn changed_setting(size: (u16, u16)) -> (Rig, Value) {
    const ROW: &str = "전제 다시 보기까지의 연속 실패 횟수";
    let data = scenario("settings_weaken_human_only");
    let mut after = data["queries"]["settings"].clone();
    let rows = after["rows"].as_array_mut().unwrap();
    let row = rows
        .iter_mut()
        .find(|r| r["key"] == "quality.premise_review_after");
    row.unwrap()["value"] = json!(0);
    let mut r = Rig::home(&data);
    r.size = (100, 60);
    r.key('o');
    r.until_shown(ko(T::ItemCli));
    r.settle();
    for _ in 0..60 {
        let shown = r.draw();
        if shown.lines().any(|l| l.contains('▸') && l.contains(ROW)) {
            break;
        }
        r.press(KeyCode::Down);
    }
    r.settle();
    r.key(' ');
    r.until("the question", |r| r.sent().len() == 1);
    r.idle();
    r.size = size;
    slow(&r, Some("settings"));
    r.settle();
    r.enter();
    r.until("the change", |r| r.sent().len() == 2);
    r.idle();
    turns(&mut r);
    (r, after)
}

#[test]
fn a_change_beside_the_old_list_is_not_shown_as_the_new_list() {
    for size in [SMALLEST, (100, 60)] {
        let (mut r, after) = changed_setting(size);
        let shown = r.draw();
        assert_eq!(r.screen.notice(), Some(T::Done), "{shown}");
        assert!(shown.contains(ko(T::Done)), "{shown}");
        assert!(shown.contains(ko(T::OldAgain)), "{shown}");
        r.wire
            .answers
            .lock()
            .unwrap()
            .insert("settings".into(), after);
        slow(&r, None);
        r.key('r');
        r.until("the new list", |r| r.screen.notice().is_none());
        turns(&mut r);
        assert!(!r.draw().contains(ko(T::Old)), "{}", r.draw());
    }
}

/// The diagnosis is read again once the AI has answered.
#[test]
fn a_diagnosis_without_the_answer_of_the_ai_is_called_the_earlier_one() {
    let mut r = Rig::load("s4_ask_ai_explain", 0.0);
    r.size = (200, 80);
    if r.screen.open_goal().is_none() {
        r.key('g');
        r.settle();
    }
    r.enter();
    r.until_shown(ko(T::Tries));
    r.settle();
    slow(&r, Some("diagnosis"));
    r.key('5');
    r.until("the question", |r| !r.screen.busy() && !r.sent().is_empty());
    turns(&mut r);
    let shown = r.draw();
    assert_eq!(r.screen.notice(), Some(T::Received));
    assert!(shown.contains(ko(T::OldAgain)), "{shown}");
    assert!(!shown.contains(ko(T::AiHint)), "{shown}");

    slow(&r, None);
    r.key('r');
    r.until_shown(ko(T::AiHint));
    assert!(!r.draw().contains(ko(T::Old)), "{}", r.draw());
}

/// A stopped engine is told on the same line.
#[test]
fn a_stopped_engine_does_not_hide_that_the_content_is_old() {
    let mut r = late_landing("stopped");
    for (size, old, stopped) in [
        // The narrow line keeps both facts and gives up their ends.
        (SMALLEST, ko(T::Old), "전체 정지 상태"),
        ((110, 80), ko(T::OldAgain), ko(T::Stopped)),
    ] {
        r.size = size;
        let shown = r.draw();
        let line = shown.lines().find(|l| l.contains(old));
        assert!(line.is_some_and(|l| l.contains(stopped)), "{shown}");
    }
}
