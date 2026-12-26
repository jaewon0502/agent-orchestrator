//! Logging in, storing a value and the steps to unattended mode, from the home and from the
//! settings (DESIGN.md §23.2, §26.4, §26.13).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionKind, ActionParams as P, PromoteStep};
use orch_tui::{i18n::ScreenText as T, maedeup::operate::Job};
use rig::*;
use serde_json::{Value, json};
use std::io;

fn message(key: &str) -> Value {
    json!({ "key": key, "args": {}, "text_args": {} })
}

/// An action that leaves the person one value for `param`, as the engine sends it.
fn action(key: &str, action: &str, param: &str, value: &str) -> Value {
    json!({"action": action, "query": null, "copy": null, "key": key,
        "label": {"key": format!("action.{action}.label"), "args": {}},
        "human_only": false, "needs_confirm": false, "destructive": false,
        "params": [{"name": param, "type": "choice", "required": true, "max_len": null,
            "choices": [{"value": value, "label": {"key": "action.cred_connect.label", "args": {}}}]}]})
}

/// The home with this one row.
fn with_row(kind: &str, about: &str, actions: &Value) -> Value {
    let mut data = scenario("home_running");
    data["script"] = json!([]);
    let mut row = data["snapshot"]["todo"]["decide_now"][0].clone();
    row["item_id"] = json!(format!("{kind}:{about}"));
    row["kind"] = json!(kind);
    row["target"] = Value::Null;
    row["title"] = message(&format!("todo.{kind}.title"));
    row["detail"] = Value::Null;
    row["actions"] = actions.clone();
    data["snapshot"]["todo"] = json!({ "decide_now": [row], "fyi": [] });
    data
}

fn suspends(kind: &str) -> Value {
    json!({"match": {"action": "cred_connect", "params": {"harness": kind}},
        "response": {"request_id": "", "status": "done", "result": {"kind": "suspend_command",
            "argv": ["/opt/orch", "cred", "add", kind],
            "hint": {"key": "onboard.suspend.login", "args": {"harness": kind}, "text_args": {}}}}})
}

fn lost_login() -> Value {
    let actions = json!([
        action("enter", "cred_connect", "harness", "agy"),
        action("r", "cli_recheck", "harness", "agy"),
    ]);
    let mut data = with_row("agy_login", "agy", &actions);
    data["responses"] = json!([suspends("agy")]);
    data
}

/// The command that waits for the terminal, once.
fn command(r: &mut Rig) -> Vec<String> {
    let job = r.screen.take_edit();
    assert!(r.screen.take_edit().is_none());
    match job {
        Some(Job::Command { argv, .. }) => argv,
        _ => panic!("no command for the terminal"),
    }
}

#[test]
fn enter_on_a_lost_login_logs_in_at_this_terminal() {
    let mut r = Rig::home(&lost_login());
    r.enter();
    r.idle();
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    assert!(matches!(&sent[0].params, P::CredConnect { harness } if harness == "agy"));
    assert_eq!(sent[0].item_id.as_deref(), Some("agy_login:agy"));
    // The engine's words are run as they are, by nothing but the terminal's owner.
    assert_eq!(command(&mut r), ["/opt/orch", "cred", "add", "agy"]);
    r.screen.edited(Ok(Some(Vec::new())), r.now);
    assert_eq!(r.screen.notice(), Some(T::Connected));
    assert_eq!(r.sent().len(), 1);
}

#[test]
fn a_login_that_was_not_finished_says_so_and_can_be_tried_again() {
    let mut data = lost_login();
    data["responses"] = json!([suspends("agy"), suspends("agy")]);
    let mut r = Rig::home(&data);
    for (n, saved) in [Ok(None), Err(io::ErrorKind::NotFound.into())]
        .into_iter()
        .enumerate()
    {
        r.enter();
        r.idle();
        assert_eq!(r.sent().len(), n + 1);
        command(&mut r);
        r.screen.edited(saved, r.now);
        assert_eq!(r.screen.notice(), Some(T::ConnectFailed));
        r.settle();
    }
}

#[test]
fn r_looks_at_the_cli_again_without_the_row() {
    let mut r = Rig::home(&lost_login());
    r.key('r');
    r.until("the look", |r| !r.sent().is_empty());
    let sent = r.sent();
    assert!(matches!(&sent[0].params, P::CliRecheck { harness } if harness == "agy"));
    assert!(sent[0].item_id.is_none() && sent[0].expect.item_version.is_none());
}

#[test]
fn a_screen_that_may_only_read_shows_the_clis_instead() {
    let mut r = Rig::home_at(&lost_login(), 0.0, READ_ONLY);
    r.enter();
    r.until_shown(ko(T::ItemCli));
    assert!(r.none_sent());
    assert!(r.screen.take_edit().is_none());
}

#[test]
fn enter_registers_missing_background_jobs_after_the_persons_own_yes() {
    let mut register = action("enter", "settings_promote", "step", "daemon");
    register["human_only"] = json!(true);
    register["needs_confirm"] = json!(true);
    let mut data = with_row("daemon_missing", "R1", &json!([register]));
    data["responses"] = scenario("promote_macos")["responses"].clone();
    let mut r = Rig::home(&data);
    r.enter();
    r.until_shown(ko(T::HumanOnly));
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    let step = PromoteStep::Daemon;
    assert!(matches!(&sent[0].params, P::SettingsPromote { step: s } if *s == step));
    assert_eq!(sent[0].item_id.as_deref(), Some("daemon_missing:R1"));
    r.idle();
    r.enter();
    r.until("the confirmation", |r| r.sent().len() == 2);
    r.idle();
    assert_eq!(
        r.kinds(),
        [ActionKind::SettingsPromote, ActionKind::Confirm]
    );
}

/// The settings ask for it on the row of the home, whose version is then checked.
#[test]
fn the_settings_connect_a_cli_that_has_a_row_too() {
    let mut data = scenario("promote_macos");
    data["queries"]["settings"]["clis"][1]["login"] = json!("missing");
    data["snapshot"]["todo"] = lost_login()["snapshot"]["todo"].clone();
    data["responses"] = json!([suspends("agy")]);
    let mut r = settings(&data);
    select(&mut r, "agy 1.5.0");
    r.enter();
    r.idle();
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].item_id.as_deref(), Some("agy_login:agy"));
    command(&mut r);
}

#[test]
fn a_row_about_one_step_leaves_the_other_steps_open() {
    let register = action("enter", "settings_promote", "step", "daemon");
    let rows = with_row("daemon_missing", "R1", &json!([register]));
    let mut data = scenario("promote_macos");
    data["snapshot"]["todo"] = rows["snapshot"]["todo"].clone();
    for (row, item) in [
        ("상주 작업 등록", Some("daemon_missing:R1")),
        ("웹훅 알림 설정", None),
    ] {
        let mut r = settings(&data);
        select(&mut r, row);
        r.enter();
        r.until_shown(ko(T::HumanOnly));
        assert_eq!(r.sent()[0].item_id.as_deref(), item);
    }
}

fn settings(data: &Value) -> Rig {
    let mut r = Rig::home(data);
    r.size.1 = 60;
    r.key('o');
    r.until_shown(ko(T::ItemCli));
    r.settle();
    r
}

/// Go down to the row with this text.
fn select(r: &mut Rig, text: &str) {
    for _ in 0..60 {
        let shown = r.draw();
        if shown.lines().any(|l| l.contains('▸') && l.contains(text)) {
            return r.settle();
        }
        r.press(KeyCode::Down);
    }
    panic!("no row {text}\n{}", r.draw());
}

#[test]
fn the_settings_show_every_step_and_run_the_selected_one() {
    let mut r = settings(&scenario("promote_macos"));
    let shown = r.draw();
    for text in [
        "상주 작업 등록",
        "Claude 로그인 유지",
        "무인 상주 모드로 전환",
    ] {
        assert!(shown.contains(text), "{text}\n{shown}");
    }
    select(&mut r, "상주 작업 등록");
    r.enter();
    r.until_shown(ko(T::HumanOnly));
    let sent = r.sent();
    assert!(sent[0].item_id.is_none());
    assert!(matches!(&sent[0].params, P::SettingsPromote { step } if *step == PromoteStep::Daemon));
}

#[test]
fn c_stores_the_value_of_a_step_and_does_nothing_on_another() {
    let mut data = scenario("promote_macos");
    let kinds = ["webhook", "claude-setup-token"];
    data["responses"] = json!(kinds.map(suspends));
    let mut r = settings(&data);
    select(&mut r, "상주 작업 등록");
    r.key('c');
    r.settle();
    assert!(r.none_sent());
    for (n, (row, kind)) in [
        ("Claude 로그인 유지", kinds[1]),
        ("웹훅 알림 설정", kinds[0]),
    ]
    .into_iter()
    .enumerate()
    {
        select(&mut r, row);
        r.key('c');
        r.idle();
        let sent = r.sent();
        assert_eq!(sent.len(), n + 1);
        assert!(matches!(&sent[n].params, P::CredConnect { harness } if harness == kind));
        assert_eq!(command(&mut r).last().unwrap(), kind);
        r.screen.edited(Ok(Some(Vec::new())), r.now);
        r.settle();
    }
}

#[test]
fn enter_on_a_signed_out_cli_logs_in_and_then_looks_again() {
    let mut data = scenario("promote_macos");
    data["queries"]["settings"]["clis"][1]["login"] = json!("missing");
    data["responses"] = json!([suspends("agy")]);
    let after = scenario("promote_macos")["queries"]["settings"].clone();
    let mut r = settings(&data);
    select(&mut r, "agy 1.5.0");
    assert!(r.draw().contains(ko(T::LoginMissing)));
    r.enter();
    r.idle();
    assert!(matches!(&r.sent()[0].params, P::CredConnect { harness } if harness == "agy"));
    command(&mut r);
    r.wire
        .answers
        .lock()
        .unwrap()
        .insert("settings".into(), after);
    r.screen.edited(Ok(Some(Vec::new())), r.now);
    // The page asks the engine again by itself.
    r.until("the new state", |_| true);
    for _ in 0..200 {
        if !r.draw().contains(ko(T::LoginMissing)) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("the page still shows the old state\n{}", r.draw());
}
