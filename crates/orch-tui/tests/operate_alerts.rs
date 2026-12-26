//! The number of waiting decisions, which the title of the terminal's tab names, and the one
//! question whether the person wants desktop notifications (DESIGN.md §25.5 `U25`).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionKind, ActionParams, Scalar, SettingKey};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

/// A goal at work with decisions that wait, and the settings with desktop notifications off.
fn data() -> Value {
    let mut data = scenario("home_running");
    data["queries"]["settings"] = scenario("settings_default")["queries"]["settings"].clone();
    data["responses"] = json!([
        {"match": {"action": "settings_set"},
            "response": {"request_id": "", "status": "needs_confirm", "challenge": {
                "challenge_id": "ch-1", "op": "settings_set",
                "op_label": {"key": "action.settings_set.label", "args": {}, "text_args": {}},
                "human_only": false, "expires_at": 1_965_400_120.0}}},
        {"match": {"action": "confirm"},
            "response": {"request_id": "", "status": "done"}},
    ]);
    data
}

fn alerts(data: &mut Value) -> &mut Value {
    let rows = data["queries"]["settings"]["rows"].as_array_mut().unwrap();
    rows.iter_mut()
        .find(|row| row["key"] == "alerts.desktop")
        .unwrap()
}

fn asked(data: &Value) -> Rig {
    let mut r = Rig::home(data);
    r.screen.ask_about_alerts();
    r.until("the settings", |r| {
        r.wire
            .lookups
            .lock()
            .unwrap()
            .iter()
            .any(|l| l == "settings")
    });
    for _ in 0..20 {
        r.settle();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    r
}

#[test]
fn the_first_waiting_decision_asks_about_notifications_and_y_turns_them_on() {
    let mut r = asked(&data());
    let shown = r.draw();
    assert!(shown.contains(ko(T::AskAlerts)) && shown.contains(ko(T::AskAlertsKeys)));
    assert!(!r.screen.alerts_answered());
    r.key('y');
    r.until("the question", |r| !r.sent().is_empty() && !r.screen.busy());
    r.settle();
    assert_eq!(
        r.sent()[0].params,
        ActionParams::SettingsSet {
            key: SettingKey::AlertsDesktop,
            value: Scalar::Bool(true),
        }
    );
    r.enter();
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::SettingsSet, ActionKind::Confirm]);
    assert!(r.screen.alerts_answered());
    assert!(!r.draw().contains(ko(T::AskAlerts)));
}

#[test]
fn n_ends_the_question_and_sends_nothing() {
    // The same key on the Korean layout.
    for key in ['n', 'ㅜ'] {
        let mut r = asked(&data());
        r.key(key);
        r.settle();
        assert!(r.screen.alerts_answered() && r.none_sent());
        assert!(!r.draw().contains(ko(T::AskAlerts)));
        assert_eq!(r.screen.notice(), Some(T::AlertsLater));
        r.key('y');
        r.settle();
        assert!(r.none_sent(), "the question is over");
    }
}

#[test]
fn nobody_is_asked_without_a_decision_or_with_notifications_on() {
    let mut on = data();
    alerts(&mut on)["value"] = json!(true);
    let mut calm = data();
    calm["snapshot"]["todo"]["decide_now"] = json!([]);
    let mut unread = data();
    unread["queries"]
        .as_object_mut()
        .unwrap()
        .remove("settings");
    for data in [on, calm, unread] {
        let mut r = asked(&data);
        assert!(!r.draw().contains(ko(T::AskAlerts)), "{}", r.draw());
        r.key('y');
        r.settle();
        assert!(r.none_sent() && !r.screen.alerts_answered());
    }
    // The caller did not say that a notification can reach the person.
    let mut r = Rig::home(&data());
    r.settle();
    assert!(!r.draw().contains(ko(T::AskAlerts)));
}

/// The question covers no decision and no key of one: a window without room for it does not have
/// it, and its keys do nothing there.
#[test]
fn a_question_that_is_not_on_the_screen_has_no_keys() {
    let mut r = asked(&data());
    r.key('o');
    r.settle();
    r.key('y');
    r.settle();
    assert!(r.none_sent() && !r.screen.alerts_answered());
    r.press(KeyCode::Esc);
    r.settle();
    assert!(r.draw().contains(ko(T::AskAlerts)));
}

/// `y` and `n` have one meaning on a screen, and a decision that takes them comes first.
#[test]
fn the_question_waits_while_a_decision_takes_its_keys() {
    let mut data = data();
    let asks = scenario("package_auto_logged");
    let script = asks["script"].as_array().unwrap();
    let mut rows = script.iter().map(|s| &s["event"]["item"]);
    let row = rows.find(|row| row["item_id"] == "package_request:D8");
    data["snapshot"]["todo"]["decide_now"][1] = row.unwrap().clone();
    let mut r = asked(&data);
    assert!(!r.draw().contains(ko(T::AskAlerts)), "{}", r.draw());
    assert!(!r.screen.alerts_answered());
}

#[test]
fn the_title_counts_the_decisions_and_nothing_else() {
    let mut r = Rig::home(&data());
    assert_eq!(r.screen.waiting_decisions(), 3);
    r.wire.down.store(true, std::sync::atomic::Ordering::SeqCst);
    r.until("the loss", |r| !r.screen.connected());
    assert_eq!(r.screen.waiting_decisions(), 0);
    let r = Rig::home(&scenario("s0_plain_folder"));
    assert_eq!(r.screen.waiting_decisions(), 0);
}
