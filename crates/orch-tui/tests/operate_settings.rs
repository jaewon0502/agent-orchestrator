//! The engine's settings behind `o`: what they are, what keeps one from being changed, and that a
//! change waits for the engine's own question (DESIGN.md §23.3).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionParams as P, Locale, Scalar, SettingKey as K};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::{collections::BTreeSet, sync::atomic::Ordering::SeqCst};

fn opened(data: &Value) -> Rig {
    let mut r = Rig::home(data);
    r.size.1 = 60;
    r.key('o');
    r.until_shown(ko(T::ItemCli));
    r.settle();
    r
}

/// The text of the selected row.
fn picked(shown: &str) -> &str {
    shown.lines().find(|l| l.contains('▸')).unwrap()
}

/// Select the row that has this text.
fn select(r: &mut Rig, text: &str) {
    // The list is read again when a page above it closes.
    r.until_shown("▸");
    r.key('1');
    for _ in 0..60 {
        if picked(&r.draw()).contains(text) {
            r.settle();
            return;
        }
        r.press(KeyCode::Down);
    }
    panic!("no row {text}\n{}", r.draw());
}

fn setting<'a>(data: &'a mut Value, key: &str) -> &'a mut Value {
    let rows = data["queries"]["settings"]["rows"].as_array_mut().unwrap();
    rows.iter_mut().find(|r| r["key"] == key).unwrap()
}

#[test]
fn o_lists_what_the_engine_has_and_a_number_goes_to_its_part() {
    let mut r = opened(&scenario("settings_default"));
    let shown = r.draw();
    for text in [
        "claude 2.1.0",
        "claude-a",
        "기본 승인 모드  중요한 것만 검토",
        "본인 몫 예약 비율(%)  20%",
        ko(T::NotPinned),
        ko(T::NotSet),
    ] {
        assert!(shown.contains(text), "{text}\n{shown}");
    }
    assert!(picked(&shown).contains("claude 2.1.0"), "{shown}");
    r.key('7');
    assert!(picked(&r.draw()).contains("기본 반영 방식"));
    r.press(KeyCode::Esc);
    r.settle();
    assert!(!r.draw().contains(ko(T::ItemCli)));
    assert!(r.none_sent());
}

#[test]
fn a_change_that_weakens_a_protection_says_so_and_waits_for_the_person() {
    let mut r = opened(&scenario("settings_weaken_human_only"));
    r.key('3');
    r.settle();
    r.enter();
    r.until_shown(ko(T::LessSafe));
    r.settle();
    r.enter();
    assert!(r.draw().contains(ko(T::SameValue)));
    assert!(r.none_sent(), "the value that it has is no change");
    r.press(KeyCode::Down);
    r.settle();
    r.enter();
    r.until_shown(ko(T::HumanOnly));
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    assert!(matches!(
        &sent[0].params,
        P::SettingsSet { key: K::ApprovalDefault, value: Scalar::Str(v) } if v == "auto"
    ));
    assert!(sent[0].target.is_none() && sent[0].item_id.is_none());
    r.idle();
    r.enter();
    r.until("the confirmation", |r| r.sent().len() == 2);
    r.idle();
    assert!(matches!(&r.sent()[1].params, P::Confirm { .. }));
}

#[test]
fn a_change_shows_in_the_list_after_the_engine_made_it() {
    let data = scenario("settings_weaken_human_only");
    let mut after = data["queries"]["settings"].clone();
    let rows = after["rows"].as_array_mut().unwrap();
    rows.iter_mut()
        .find(|r| r["key"] == "quality.premise_review_after")
        .unwrap()["value"] = json!(0);
    let mut r = opened(&data);
    let row = "전제 다시 보기까지의 연속 실패 횟수";
    select(&mut r, row);
    let before = picked(&r.draw()).to_owned();
    // Two values make a switch.
    r.key(' ');
    r.until("the question", |r| r.sent().len() == 1);
    r.idle();
    let mut answers = r.wire.answers.lock().unwrap();
    answers.insert("settings".into(), after);
    drop(answers);
    r.enter();
    r.until("the confirmation", |r| r.sent().len() == 2);
    r.idle();
    assert_ne!(picked(&r.draw()), before);
    assert!(picked(&r.draw()).contains(row));
}

#[test]
fn a_locked_setting_says_why_and_sends_nothing() {
    let mut data = scenario("settings_default");
    let why = json!({ "key": "error.busy", "args": {}, "text_args": {} });
    setting(&mut data, "approval.default")["disabled_reason"] = why;
    let mut r = opened(&data);
    r.key('3');
    r.settle();
    assert!(r.draw().contains(ko(T::SettingLocked)));
    for key in [KeyCode::Enter, KeyCode::Char(' ')] {
        r.press(key);
        r.settle();
        assert!(r.draw().contains(ko(T::ItemCli)), "the page stays");
    }
    assert!(r.none_sent());
}

#[test]
fn the_save_order_and_a_pin_are_sent_as_the_engine_takes_them() {
    let mut r = opened(&scenario("settings_weaken_human_only"));
    select(&mut r, "한도 아낄 순서");
    r.enter();
    r.until_shown(ko(T::SpendFirst));
    r.press(KeyCode::Down);
    r.settle();
    r.enter();
    r.until("the order", |r| r.sent().len() == 1);
    assert!(matches!(
        &r.sent()[0].params,
        P::SettingsSetList { key: K::QuotaSaveOrder, values } if values == &["google", "anthropic"]
    ));
    r.idle();
    r.until_shown(ko(T::KeysDialog));
    r.press(KeyCode::Esc);
    r.question_gone();
    r.settle();
    r.press(KeyCode::Esc);
    r.settle();
    select(&mut r, "고정한 모델 배치");
    r.enter();
    r.until_shown("verify");
    // The last role's routes are its own: agy-a, then claude-a.
    for _ in 0..10 {
        r.press(KeyCode::Down);
    }
    r.settle();
    assert!(picked(&r.draw()).contains("agy-a"), "{}", r.draw());
    r.enter();
    r.until("the pin", |r| r.sent().len() == 2);
    assert!(matches!(
        &r.sent()[1].params,
        P::SettingsPin { role, offering_id: Some(id) } if role == "verify" && id == "agy-a"
    ));
}

#[test]
fn a_cli_is_checked_again_and_a_route_goes_off_and_on() {
    let mut data = scenario("settings_default");
    let off = json!({ "key": "route.skip.turned_off", "args": {}, "text_args": {} });
    for role in data["snapshot"]["orchestration"]["roles"]
        .as_array_mut()
        .unwrap()
    {
        if role["order"].as_array().unwrap().contains(&json!("agy-b")) {
            role["active"]
                .as_array_mut()
                .unwrap()
                .retain(|id| id != "agy-b");
            role["skipped"] = json!([{ "offering_id": "agy-b", "reason": off }]);
        }
    }
    let mut r = opened(&data);
    for (row, does) in [
        ("claude 2.1.0", T::Recheck),
        ("claude-a", T::TurnOff),
        ("agy-b", T::TurnOn),
    ] {
        select(&mut r, row);
        assert!(picked(&r.draw()).contains(ko(does)), "{}", r.draw());
        let before = r.sent().len();
        r.enter();
        r.until(row, |r| r.sent().len() > before);
        r.idle();
    }
    let sent = r.sent();
    assert!(matches!(&sent[0].params, P::CliRecheck { harness } if harness == "claude"));
    assert!(
        matches!(&sent[1].params, P::OfferingDisable { offering_id } if offering_id == "claude-a")
    );
    assert!(matches!(&sent[2].params, P::OfferingEnable { offering_id } if offering_id == "agy-b"));
    assert!(
        sent.iter()
            .all(|a| a.target.is_none() && a.item_id.is_none())
    );
}

#[test]
fn a_row_that_is_off_the_screen_takes_no_key() {
    let mut r = opened(&scenario("settings_default"));
    select(&mut r, "claude-a");
    r.size = (80, 20);
    r.settle();
    for key in [KeyCode::Enter, KeyCode::Char(' ')] {
        for _ in 0..2 {
            r.press(KeyCode::PageDown);
            r.settle();
        }
        assert!(!r.draw().contains('▸'), "{}", r.draw());
        r.press(key);
        assert_eq!(r.screen.notice(), Some(T::RowHidden));
        assert!(picked(&r.draw()).contains("claude-a"));
        assert!(r.none_sent());
    }
}

#[test]
fn the_question_about_a_route_names_it() {
    let mut data = scenario("settings_default");
    let ask = json!({"request_id": "", "status": "needs_confirm", "challenge": {
        "challenge_id": "ch-1", "op": "offering_disable", "human_only": false,
        "op_label": {"key": "action.offering_disable.label"},
        "expires_at": data["snapshot"]["at"].as_f64().unwrap() + 60.0,
    }});
    data["responses"] = json!([{"match": {"action": "offering_disable"}, "response": ask}]);
    let mut r = opened(&data);
    select(&mut r, "claude-a");
    r.enter();
    r.until_shown(ko(T::KeysDialog));
    let shown = r.draw();
    let rows: Vec<_> = shown.lines().collect();
    let label = rows.iter().position(|l| l.contains("실행 경로 끄기"));
    assert!(rows[label.unwrap() + 1].contains("claude-a"), "{shown}");
}

#[test]
fn the_limits_are_named_as_on_the_home() {
    let mut data = scenario("settings_default");
    let now = data["snapshot"]["at"].as_f64().unwrap();
    data["quota"] = json!([{"account": "anthropic:subscription", "vendor": "anthropic",
        "unobserved_source": "none", "concurrency_cap": null, "observations": [
            {"account": "anthropic:subscription", "window": "seven_day", "used_frac": 0.42,
             "resets_at": now + 86400.0, "observed_at": now - 180.0, "source": "passive"}]}]);
    let mut r = opened(&data);
    r.size = (160, 60);
    r.until_shown(&format!("Claude {} 42%", ko(T::WindowWeek)));
}

/// The person matches a route to `routes.toml` here, so its id stands behind its name.
#[test]
fn a_route_has_its_name_and_its_id() {
    let id = "claude.claude_plan.default.high";
    let data = scenario("settings_weaken_human_only").to_string();
    let mut data: Value = serde_json::from_str(&data.replace("claude-a", id)).unwrap();
    setting(&mut data, "parser.pins")["map"] = json!({"build": id});
    let ask = json!({"request_id": "", "status": "needs_confirm", "challenge": {
        "challenge_id": "ch-1", "op": "offering_disable", "human_only": false,
        "op_label": {"key": "action.offering_disable.label"},
        "expires_at": data["snapshot"]["at"].as_f64().unwrap() + 60.0,
    }});
    data["responses"] = json!([{"match": {"action": "offering_disable"}, "response": ask}]);
    let name = format!("claude · {} · high ({id})", ko(T::RouteDefault));
    let mut r = opened(&data);
    r.size = (160, 60);
    select(&mut r, "고정한 모델 배치");
    assert!(picked(&r.draw()).contains(&format!("build {name}")));
    r.enter();
    r.until_shown(&ko_with(T::StopRoute, &[("name", &name)]));
    r.press(KeyCode::Esc);
    r.settle();
    select(&mut r, &format!("{name} ·"));
    r.enter();
    r.until_shown(ko(T::KeysDialog));
    let shown = r.draw();
    let asked = shown.split("실행 경로 끄기").nth(1).unwrap();
    assert!(asked.contains(&name), "{shown}");
    assert!(matches!(&r.sent()[0].params, P::OfferingDisable { offering_id } if offering_id == id));
}

/// Without spaces, so that no break of a line can split what is looked for.
fn squash(text: &str) -> String {
    text.split_whitespace().collect()
}

#[test]
fn what_a_setting_does_can_be_read_to_its_end() {
    let what = [
        T::WhatApiCap,
        T::WhatApiWhen,
        T::WhatParser,
        T::WhatPins,
        T::WhatApproval,
        T::WhatRunMode,
        T::WhatReserve,
        T::WhatSaveOrder,
        T::WhatFallback,
        T::WhatWorkers,
        T::WhatSkillScan,
        T::WhatLanding,
        T::WhatAlerts,
        T::WhatLocale,
        T::WhatMouse,
        T::WhatGuardrails,
        T::WhatPremise,
        T::WhatArena,
        T::WhatVerifyShare,
    ];
    for (language, locale) in [("ko", Locale::Ko), ("en", Locale::En)] {
        let mut data = scenario("settings_default");
        data["snapshot"]["modes"]["locale"] = json!(language);
        let mut r = Rig::home(&data);
        r.size = (160, 60);
        r.key('o');
        r.until_shown(T::ItemCli.text(locale));
        let mut read = BTreeSet::new();
        let mut last = String::new();
        loop {
            r.settle();
            let row = picked(&r.draw()).to_owned();
            if row == last {
                break;
            }
            last = row;
            if last.contains(T::Change.text(locale)) {
                r.enter();
                for size in [(80, 20), (48, 15)] {
                    r.size = size;
                    r.settle();
                    let shown = squash(&r.draw());
                    let mut all = what.iter().map(|t| t.text(locale));
                    let whole = all.find(|t| shown.contains(&squash(t)));
                    let whole = whole.unwrap_or_else(|| panic!("{size:?}\n{}", r.draw()));
                    if size.0 == 48 {
                        read.insert(whole);
                    }
                }
                r.size = (160, 60);
                r.press(KeyCode::Esc);
                r.until_shown("▸");
            }
            r.press(KeyCode::Down);
        }
        assert_eq!(read.len(), what.len(), "{read:?}");
    }
}

#[test]
fn a_screen_without_rights_shows_no_settings_and_no_key_sends() {
    let mut r = Rig::home_at(&scenario("settings_default"), 0.0, READ_ONLY);
    r.key('o');
    r.until_shown(ko(T::NoRights));
    r.settle();
    r.enter();
    r.settle();
    assert!(r.none_sent());
}

#[test]
fn the_look_of_this_screen_opens_from_the_settings_and_without_the_engine() {
    let mut r = opened(&scenario("settings_default"));
    select(&mut r, ko(T::DisplayHere));
    r.enter();
    let local = r.draw();
    assert!(local.contains("/   화면 설정"), "{local}");
    r.wire.down.store(true, SeqCst);
    r.press(KeyCode::Esc);
    r.until("the loss", |r| !r.screen.connected());
    r.key('o');
    assert!(r.draw().contains("/   화면 설정"));
}
