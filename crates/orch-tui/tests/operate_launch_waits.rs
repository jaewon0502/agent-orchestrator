//! Screen 3 without a countdown says that a person has to start the goal (DESIGN.md §25.4).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionKind, ActionParams, GoalPhase};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

/// Screen 3 with 13 seconds left, and an engine that takes `p`. What it sends then is `events`.
fn counting(events: Value) -> Value {
    let mut data = scenario("s3_launch_countdown");
    let script = data["script"].as_array_mut().unwrap();
    script.retain(|step| step["after_s"].as_f64().unwrap() < 30.0);
    assert!(script.iter().any(|s| s["event"]["kind"] == "countdown"));
    data["responses"] = json!([
        {"match": {"action": "launch_hold"},
         "response": {"request_id": "", "status": "accepted"}, "events": events},
        {"match": {"action": "launch_now"},
         "response": {"request_id": "", "status": "accepted"}, "events": [
            {"kind": "goal_phase", "goal_id": "G1", "phase": "running", "prev": "launching"}]},
        {"match": {"action": "launch_revise"},
         "response": {"request_id": "", "status": "accepted"}},
    ]);
    data
}

fn stops() -> Value {
    json!([{"kind": "countdown", "goal_id": "G1", "purpose": "launch", "deadline_at": null}])
}

fn waits(r: &mut Rig) -> bool {
    let shown = r.draw();
    let waits = shown.contains(ko(T::LaunchWaits));
    assert_ne!(shown.contains(ko(T::AutoLaunch)), waits, "{shown}");
    waits
}

#[test]
fn a_stopped_launch_says_that_a_person_starts_it() {
    let mut r = Rig::start(&counting(stops()), 17.0, OPERATE);
    assert!(!waits(&mut r));
    r.key('p');
    r.until_shown(ko(T::LaunchWaits));
    assert!(waits(&mut r));
    assert_eq!(r.kinds(), [ActionKind::LaunchHold]);
    r.advance(60.0);
    r.settle();
    assert!(waits(&mut r));
    assert_eq!(r.phase(), GoalPhase::Launching);
    r.enter();
    r.until("the launch", |r| r.sent().len() == 2);
    assert_eq!(r.kinds()[1], ActionKind::LaunchNow);
    r.until("the run", |r| r.phase() == GoalPhase::Running);
    r.settle();
    assert!(!r.draw().contains(ko(T::LaunchWaits)));
}

/// The answer is no news of the countdown: only the engine's event says that it stopped.
#[test]
fn a_launch_that_goes_on_counting_is_not_called_stopped() {
    let mut r = Rig::start(&counting(json!([])), 17.0, OPERATE);
    r.key('p');
    r.until("the answer", |r| r.screen.notice().is_some());
    assert_eq!(r.kinds(), [ActionKind::LaunchHold]);
    r.settle();
    assert!(!waits(&mut r));
}

/// The text can only go out while the plan has not started, so writing it stops the countdown.
#[test]
fn writing_a_change_stops_the_countdown_first() {
    let mut r = Rig::start(&counting(stops()), 17.0, OPERATE);
    r.key('e');
    r.until("the input line", |r| {
        r.kinds() == [ActionKind::LaunchHold] && !r.screen.busy()
    });
    r.settle();
    assert!(waits(&mut r));
    for c in "smaller cards".chars() {
        r.key(c);
    }
    r.advance(60.0);
    r.settle();
    r.enter();
    r.until("the change", |r| r.sent().len() == 2);
    let text = "smaller cards".to_owned();
    assert_eq!(r.sent()[1].params, ActionParams::LaunchRevise { text });
}

/// Nothing is left to stop, and an engine that goes on counting leaves no line to write in.
#[test]
fn a_change_asks_for_one_stop_only_while_the_plan_counts() {
    let mut r = Rig::start(&counting(stops()), 17.0, OPERATE);
    r.key('p');
    r.until("the stop", |r| !r.sent().is_empty() && !r.screen.busy());
    r.settle();
    r.key('e');
    r.key('x');
    r.settle();
    assert_eq!(r.kinds(), [ActionKind::LaunchHold]);
    r.enter();
    r.until("the change", |r| r.sent().len() == 2);
    assert_eq!(r.kinds()[1], ActionKind::LaunchRevise);

    let mut data = counting(json!([]));
    data["responses"][0]["response"]["status"] = json!("rejected");
    let mut r = Rig::start(&data, 17.0, OPERATE);
    r.key('e');
    r.until("the refusal", |r| r.screen.notice() == Some(T::Rejected));
    r.settle();
    assert!(r.screen.cursor().is_none());
    assert_eq!(r.kinds(), [ActionKind::LaunchHold]);
}

/// A plan with problems cannot be started, and the other phases have words of their own.
#[test]
fn nothing_is_said_where_a_person_cannot_start_the_goal() {
    let broken = json!([{"field_path": "plan", "code": "build_without_test",
        "message": {"key": "violation.build_without_test", "args": {}, "text_args": {}}}]);
    let mut data = counting(stops());
    for step in data["script"].as_array_mut().unwrap() {
        if step["event"]["session"]["phase"] == "launching" {
            step["event"]["session"]["plan"]["violations"] = broken.clone();
        }
    }
    data["script"]
        .as_array_mut()
        .unwrap()
        .retain(|step| step["event"]["kind"] != "countdown");
    let mut r = Rig::start(&data, 17.0, OPERATE);
    assert_eq!(r.phase(), GoalPhase::Launching);
    assert!(!r.draw().contains(ko(T::LaunchWaits)));
    let mut r = Rig::start(&counting(stops()), 1.0, OPERATE);
    assert_eq!(r.phase(), GoalPhase::Planning);
    assert!(!r.draw().contains(ko(T::LaunchWaits)));
}

#[test]
fn the_words_are_whole_on_small_windows() {
    let squeeze = |text: &str| text.split_whitespace().collect::<String>();
    for size in [(100, 50), (80, 24), (60, 20), (48, 15)] {
        let mut r = Rig::start(&counting(stops()), 17.0, OPERATE);
        r.size = size;
        r.settle();
        r.press(KeyCode::Char('p'));
        r.until("the stop", |r| !r.sent().is_empty() && !r.screen.busy());
        r.settle();
        let shown = r.draw();
        assert!(
            squeeze(&shown).contains(&squeeze(ko(T::LaunchWaits))),
            "{size:?}:\n{shown}"
        );
    }
}
