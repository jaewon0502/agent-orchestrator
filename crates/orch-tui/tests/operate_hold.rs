//! Screen 1 in Auto: a key stops the countdown, and only the engine's news says that it stopped
//! (DESIGN.md §25.2, §27.5 `blueprint_hold`).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionKind, ActionParams as P, GoalPhase};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::sync::atomic::Ordering::SeqCst;

const AUTO: &str = "s1_auto_hold";

fn answers(status: &str) -> Value {
    let mut data = scenario(AUTO);
    data["responses"][0]["response"]["status"] = json!(status);
    data
}

/// An engine that gives this answer and goes on counting.
fn refuses(status: &str) -> Value {
    let mut data = answers(status);
    data["responses"][0]["events"] = json!([]);
    data
}

fn counting(r: &mut Rig) -> bool {
    let shown = r.draw();
    let stopped = shown.contains(ko(T::AutoWaits));
    assert_ne!(shown.contains(ko(T::AutoConfirm)), stopped, "{shown}");
    !stopped
}

fn stopped(r: &mut Rig) {
    r.until_shown(ko(T::AutoWaits));
    r.idle();
}

#[test]
fn any_key_stops_the_countdown_and_the_person_approves() {
    // The engine of 2-alpha answers `done`, the scenario `accepted`.
    for status in ["accepted", "done"] {
        for key in [
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Char('e'),
            KeyCode::Char('c'),
            KeyCode::Char('k'),
            KeyCode::Char('z'),
        ] {
            let mut r = Rig::start(&answers(status), 7.0, OPERATE);
            assert!(counting(&mut r));
            r.press(key);
            stopped(&mut r);
            let sent = r.sent();
            assert_eq!(sent.len(), 1, "{status} {key:?}");
            assert_eq!(
                sent[0].params,
                P::BlueprintHold {
                    goal_id: "G1".into()
                }
            );
            r.advance(60.0);
            r.settle();
            assert_eq!(r.phase(), GoalPhase::Blueprint, "{status} {key:?}");
            assert!(!counting(&mut r));
            // Stopped once, the keys mean what the bottom row says.
            r.press(KeyCode::Down);
            r.settle();
            r.enter();
            r.until("the approval", |r| r.sent().len() == 2);
            assert_eq!(r.kinds()[1], ActionKind::BlueprintConfirm);
            assert_eq!(r.phase(), GoalPhase::Preparing);
            r.idle();
            assert!(!r.draw().contains(ko(T::AutoWaits)));
        }
    }
}

/// No answer says that it stopped. Only the countdown in the engine's news does.
#[test]
fn a_countdown_that_goes_on_is_never_called_stopped() {
    for fate in [ACCEPT, LATE, DROP, BUSY] {
        let mut r = Rig::load(AUTO, 7.0);
        r.wire.hold_events.store(true, SeqCst);
        r.wire.fate.store(fate, SeqCst);
        r.press(KeyCode::Down);
        r.until("the answer", |r| {
            r.wire.fate.load(SeqCst) == RUN && r.screen.notice().is_some()
        });
        for _ in 0..3 {
            r.settle();
            assert!(counting(&mut r), "{fate}");
        }
        r.wire.hold_events.store(false, SeqCst);
        if fate == LATE {
            // The engine had taken it. Its news tells so, and no key is needed again.
            r.until_shown(ko(T::AutoWaits));
        }
    }
    for status in ["done", "rejected", "stale"] {
        let mut r = Rig::start(&refuses(status), 7.0, OPERATE);
        r.press(KeyCode::Down);
        r.until("the answer", |r| r.screen.notice().is_some());
        r.settle();
        assert!(counting(&mut r), "{status}");
    }
}

/// An engine without this action refuses it. The person can still approve, change or cancel.
#[test]
fn a_refused_stop_leaves_the_other_keys_their_meaning() {
    for (key, kind) in [
        (KeyCode::Enter, Some(ActionKind::BlueprintConfirm)),
        (KeyCode::Char('c'), Some(ActionKind::BlueprintCancel)),
        (KeyCode::Char('e'), None),
        // A key that means nothing else here asks for the stop again.
        (KeyCode::Down, Some(ActionKind::BlueprintHold)),
    ] {
        let mut r = Rig::start(&refuses("rejected"), 7.0, OPERATE);
        r.key('z');
        r.until("the refusal", |r| r.screen.notice() == Some(T::Rejected));
        r.settle();
        r.press(key);
        match kind {
            Some(kind) => {
                r.until("the request", |r| r.sent().len() == 2);
                assert_eq!(r.kinds(), [ActionKind::BlueprintHold, kind]);
            }
            None => {
                r.settle();
                assert!(r.draw().contains(ko(T::KeysText)));
                assert_eq!(r.kinds(), [ActionKind::BlueprintHold]);
            }
        }
    }
}

#[test]
fn nothing_is_stopped_where_no_countdown_runs_or_the_right_is_missing() {
    // Review mode, and a design that waits for the person already.
    let mut waits = scenario(AUTO);
    waits["script"].as_array_mut().unwrap().truncate(1);
    let review = scenario(AUTO).to_string().replace(
        r#""approval_mode":"auto""#,
        r#""approval_mode":"review_important""#,
    );
    let review = serde_json::from_str(&review).unwrap();
    for (data, auto) in [(scenario("s1_web"), false), (review, false), (waits, true)] {
        let mut r = Rig::start(&data, 7.0, OPERATE);
        let shown = r.draw();
        assert_eq!(shown.contains(ko(T::AutoWaits)), auto, "{shown}");
        assert!(!shown.contains(ko(T::AutoStops)), "{shown}");
        r.press(KeyCode::Down);
        r.key('z');
        r.settle();
        assert!(r.none_sent());
        assert_eq!(r.screen.notice(), None);
    }
    for level in [READ_ONLY, STOP_ONLY] {
        let mut r = Rig::start(&scenario(AUTO), 7.0, level);
        assert!(!r.draw().contains(ko(T::AutoStops)));
        r.press(KeyCode::Down);
        r.settle();
        assert!(r.none_sent(), "{level}");
        assert_eq!(r.screen.notice(), None, "{level}");
        assert!(counting(&mut r));
    }
    // The emergency stop is that and nothing else.
    let mut r = Rig::load(AUTO, 7.0);
    r.key('!');
    r.until("the stop", |r| !r.sent().is_empty());
    r.settle();
    assert_eq!(r.kinds(), [ActionKind::Stop]);
}

/// With two designs on screen 1, the one on the page is stopped and the other goes on.
#[test]
fn only_the_goal_on_the_page_is_stopped() {
    let mut data = scenario(AUTO);
    let other = |v: &Value| -> Value {
        serde_json::from_str(&v.to_string().replace("\"G1\"", "\"G2\"")).unwrap()
    };
    for at in [
        "/snapshot/goals",
        "/snapshot/phase0",
        "/script",
        "/responses",
    ] {
        let rows = data.pointer_mut(at).unwrap().as_array_mut().unwrap();
        let more: Vec<_> = rows.iter().map(other).collect();
        rows.extend(more);
    }
    let mut r = Rig::start(&data, 7.0, OPERATE);
    assert_eq!(r.screen.open_goal(), Some("G1"));
    r.press(KeyCode::Tab);
    r.until("the request", |r| !r.sent().is_empty());
    r.idle();
    assert_eq!(r.screen.open_goal(), Some("G2"));
    let left = |r: &Rig, i: usize| r.mock.lock().unwrap().state().phase0[i].countdown_deadline;
    assert_eq!((left(&r, 0), left(&r, 1).is_some()), (None, true));
    assert!(counting(&mut r));
    // The stop of the other goal does not make this Enter an approval.
    r.enter();
    stopped(&mut r);
    assert_eq!(left(&r, 1), None);
    let goals: Vec<_> = r.sent().into_iter().map(|a| a.params).collect();
    let hold = |goal: &str| P::BlueprintHold {
        goal_id: goal.into(),
    };
    assert_eq!(goals, [hold("G1"), hold("G2")]);
}

/// Many terminals report a held key as one press after another.
#[test]
fn a_held_key_asks_for_the_stop_once() {
    let mut r = Rig::start(&refuses("rejected"), 7.0, OPERATE);
    r.press(KeyCode::Down);
    r.until_still("the refusal", |r| r.screen.notice() == Some(T::Rejected));
    for _ in 0..20 {
        r.now += std::time::Duration::from_millis(100);
        r.press(KeyCode::Down);
        r.draw();
    }
    assert_eq!(r.kinds(), [ActionKind::BlueprintHold]);
    assert!(!r.draw().contains(ko(T::AutoStops)));
}

/// The seconds, the way to stop and the state after the stop are whole on small windows too.
#[test]
fn small_windows_show_the_countdown_and_its_end() {
    let squeeze = |text: &str| text.split_whitespace().collect::<String>();
    for size in [(100, 50), (80, 24), (60, 20), (48, 15)] {
        let mut r = Rig::load(AUTO, 7.0);
        r.size = size;
        r.settle();
        let shown = squeeze(&r.draw());
        for text in [T::AutoConfirm, T::AutoStops] {
            assert!(
                shown.contains(&squeeze(ko(text))),
                "{size:?}:\n{}",
                r.draw()
            );
        }
        r.press(KeyCode::Down);
        r.until("the stop", |r| !r.sent().is_empty() && !r.screen.busy());
        r.settle();
        let shown = squeeze(&r.draw());
        assert!(
            shown.contains(&squeeze(ko(T::AutoWaits))),
            "{size:?}:\n{}",
            r.draw()
        );
        assert!(!shown.contains(&squeeze(ko(T::AutoConfirm))));
    }
}
