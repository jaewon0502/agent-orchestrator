//! Settings use the engine's security classification and always require a challenge.
use orch_contract::{
    ActionParams, ActionRequest, ActionStatus, Expect, Scalar, SettingKey, TargetRef, ids::Kind,
};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkError};
use serde_json::{Value, json};

fn change(key: SettingKey, value: Scalar) -> ActionRequest {
    let params = ActionParams::SettingsSet { key, value };
    ActionRequest {
        request_id: "change".into(),
        action: params.action(),
        item_id: None,
        target: None,
        params,
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    }
}

fn row(key: SettingKey, old: Scalar, new: Scalar, security: &str) -> Value {
    json!({"key":key,"scope":null,"value":old,"disabled_reason":null,
        "options":[{"value":new,"security":security,"label":{"key":"action.settings_set.label"}}]})
}

fn connected(rows: Value, status: &str, human: bool) -> EngineLink<MockEngine> {
    with_label(
        rows,
        status,
        human,
        json!({"key":"action.settings_set.label"}),
    )
}

fn with_label(rows: Value, status: &str, human: bool, label: Value) -> EngineLink<MockEngine> {
    let snap = MockEngine::load("settings_default")
        .unwrap()
        .scenario_start();
    let mut response = json!({"request_id":"","status":status});
    if status == "needs_confirm" {
        response["challenge"] = json!({"challenge_id":"set","op":"settings_set","human_only":human,
            "op_label":label,"expires_at":snap.at+90.0});
    }
    let data = json!({"about":"Settings changes","snapshot":snap,
        "queries":{"settings":{"rows":rows,"clis":[],"promote":[]}},
        "responses":[{"match":{"action":"settings_set"},"response":response},
                     {"match":{"action":"confirm"},"response":{"request_id":"","status":"done"}}]});
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    link
}

const LOWER: &str = "confirm.setting.quota.human_reserve_pct.lower";
const RAISE: &str = "confirm.setting.credits.api_daily_cap_usd.raise";

#[test]
fn scalar_prompts_can_name_the_setting_or_the_requested_change() {
    use SettingKey as K;
    let text = |value: &str| Scalar::Str(value.into());
    for (key, old, new, suffix) in [
        (
            K::ApprovalDefault,
            text("review_important"),
            text("auto"),
            "auto",
        ),
        (
            K::RunMode,
            text("unattended"),
            text("foreground"),
            "foreground",
        ),
        (
            K::AllowApiFallback,
            Scalar::Bool(false),
            Scalar::Bool(true),
            "on",
        ),
        (
            K::CreditsApiUseWhen,
            text("after_subscription"),
            text("always"),
            "always",
        ),
        (K::LandingDefault, text("draft_pr"), text("main"), "main"),
        (K::SeedGuardrails, text("strict"), text("light"), "light"),
        (K::SeedGuardrails, text("light"), text("off"), "off"),
    ] {
        let rows = json!([row(key, old, new.clone(), "weaken")]);
        let request = change(key, new);
        for name in [
            format!("setting.{}", key.as_str()),
            format!("confirm.setting.{}.{suffix}", key.as_str()),
        ] {
            let mut link = with_label(rows.clone(), "needs_confirm", true, json!({"key":name}));
            let now = link.snapshot().unwrap().at;
            assert_eq!(
                link.act(&request).unwrap().status,
                ActionStatus::NeedsConfirm
            );
            assert_eq!(
                link.confirm("set", "ack".into(), now).unwrap().status,
                ActionStatus::Done
            );
        }
    }
}

fn reject_prompt(key: SettingKey, old: Scalar, new: Scalar, label: Value) {
    let rows = json!([row(key, old, new.clone(), "weaken")]);
    let request = change(key, new);
    let mut link = with_label(rows, "needs_confirm", true, label.clone());
    let now = link.snapshot().unwrap().at;
    assert_eq!(link.act(&request), Err(LinkError::Protocol), "{label}");
    assert!(link.challenge().is_none() && link.snapshot().is_none());
    assert!(link.confirm("set", "ack".into(), now).is_err());
    assert_eq!(link.client_mut().requests(), &[request]);
}

#[test]
fn a_confirmation_cannot_describe_a_different_choice() {
    for (value, label) in [("off", "light"), ("light", "off")] {
        reject_prompt(
            SettingKey::SeedGuardrails,
            Scalar::Str("strict".into()),
            Scalar::Str(value.into()),
            json!({"key":format!("confirm.setting.seed.guardrails.{label}")}),
        );
    }
    reject_prompt(
        SettingKey::AllowApiFallback,
        Scalar::Bool(true),
        Scalar::Bool(false),
        json!({"key":"confirm.setting.credits.allow_api_fallback.on"}),
    );
    reject_prompt(
        SettingKey::UiMouse,
        Scalar::Bool(false),
        Scalar::Bool(true),
        json!({"key":"confirm.setting.credits.allow_api_fallback.on"}),
    );
}

#[test]
fn a_scalar_prompt_cannot_name_another_setting_or_supply_extra_arguments() {
    for label in [
        json!({"key":"setting.ui.mouse"}),
        json!({"key":"confirm.undo_goal"}),
        json!({"key":"action.settings_set.label","args":{"value":"strict"}}),
        json!({"key":"setting.seed.guardrails","args":{"value":"strict"}}),
        json!({"key":"confirm.setting.seed.guardrails.off","text_args":{"extra":{"text":"note","origin":"human","tainted":false}}}),
    ] {
        reject_prompt(
            SettingKey::SeedGuardrails,
            Scalar::Str("strict".into()),
            Scalar::Str("off".into()),
            label,
        );
    }
}

#[test]
fn numeric_setting_prompts_show_the_requested_amount() {
    for (key, old, new, label) in [
        (
            SettingKey::HumanReservePct,
            Scalar::Int(20),
            Scalar::Int(10),
            json!({"key":LOWER,"args":{"value":10}}),
        ),
        (
            SettingKey::CreditsApiDailyCapUsd,
            Scalar::Float(5.0),
            Scalar::Float(10.0),
            json!({"key":RAISE,"args":{"usd":"10"}}),
        ),
        (
            SettingKey::CreditsApiDailyCapUsd,
            Scalar::Float(5.0),
            Scalar::Float(7.5),
            json!({"key":RAISE,"args":{"usd":"7.5"}}),
        ),
    ] {
        let rows = json!([row(key, old, new.clone(), "weaken")]);
        let mut link = with_label(rows, "needs_confirm", true, label.clone());
        let now = link.snapshot().unwrap().at;
        let reply = link.act(&change(key, new)).unwrap();
        assert_eq!(reply.status, ActionStatus::NeedsConfirm);
        let prompt = link.challenge().unwrap();
        assert_eq!(
            prompt.op_label,
            serde_json::from_value::<orch_contract::MessageRef>(label).unwrap()
        );
        assert_eq!(
            link.confirm("set", "ack".into(), now).unwrap().status,
            ActionStatus::Done
        );
    }
}

#[test]
fn numeric_setting_prompts_reject_misleading_amounts_before_confirmation() {
    for (key, old, new, labels) in [
        (
            SettingKey::HumanReservePct,
            Scalar::Int(20),
            Scalar::Int(10),
            [
                json!({"key":LOWER,"args":{"value":20}}),
                json!({"key":LOWER,"args":{"value":"10"}}),
                json!({"key":LOWER}),
                json!({"key":LOWER,"args":{"value":10,"extra":true}}),
                json!({"key":RAISE,"args":{"usd":"10"}}),
            ],
        ),
        (
            SettingKey::CreditsApiDailyCapUsd,
            Scalar::Float(5.0),
            Scalar::Float(10.0),
            [
                json!({"key":RAISE,"args":{"usd":"5"}}),
                json!({"key":RAISE,"args":{"usd":10.0}}),
                json!({"key":RAISE}),
                json!({"key":RAISE,"args":{"usd":"10"},
                "text_args":{"extra":{"text":"note","origin":"human","tainted":false}}}),
                json!({"key":LOWER,"args":{"value":10}}),
            ],
        ),
    ] {
        for label in labels {
            reject_prompt(key, old.clone(), new.clone(), label);
        }
    }
}

#[test]
fn run_mode_and_weaker_options_never_accept_ordinary_confirmation() {
    for (key, old, new, security) in [
        (SettingKey::RunMode, "foreground", "unattended", "neutral"),
        (
            SettingKey::RunMode,
            "unattended",
            "foreground",
            "strengthen",
        ),
        (SettingKey::SeedGuardrails, "strict", "light", "weaken"),
    ] {
        let value = Scalar::Str(new.into());
        let row = row(key, Scalar::Str(old.into()), value.clone(), security);
        let request = change(key, value);
        let mut weak = connected(json!([row]), "needs_confirm", false);
        assert_eq!(weak.act(&request), Err(LinkError::Protocol));
        assert!(weak.challenge().is_none());
        let mut link = connected(json!([row]), "needs_confirm", true);
        let now = link.snapshot().unwrap().at;
        assert_eq!(
            link.act(&request).unwrap().status,
            ActionStatus::NeedsConfirm
        );
        assert_eq!(link.client_mut().requests(), &[request]);
        assert_eq!(
            link.confirm("set", "ack".into(), now).unwrap().status,
            ActionStatus::Done
        );
    }
}

#[test]
fn even_an_ordinary_change_cannot_skip_confirmation() {
    let key = SettingKey::UiMouse;
    let rows = json!([row(key, Scalar::Bool(true), Scalar::Bool(false), "neutral")]);
    let request = change(key, Scalar::Bool(false));
    for status in ["accepted", "done"] {
        let mut link = connected(rows.clone(), status, false);
        assert_eq!(link.act(&request), Err(LinkError::Protocol));
        assert!(link.snapshot().is_none());
    }
    let mut link = connected(rows, "needs_confirm", false);
    assert_eq!(
        link.act(&request).unwrap().status,
        ActionStatus::NeedsConfirm
    );
    assert!(!link.challenge().unwrap().human_only);
}

#[test]
fn the_setting_and_choice_must_be_enabled_and_unambiguous() {
    let key = SettingKey::HumanReservePct;
    let base = row(key, Scalar::Int(20), Scalar::Int(10), "weaken");
    let request = change(key, Scalar::Int(10));
    for fault in [
        "missing",
        "disabled",
        "two rows",
        "two choices",
        "unavailable",
        "target",
        "unknown grade",
    ] {
        let mut request = request.clone();
        let mut rows = json!([base]);
        match fault {
            "missing" => rows = json!([]),
            "disabled" => rows[0]["disabled_reason"] = json!({"key":"error.refused"}),
            "two rows" => rows = json!([base, base]),
            "two choices" => rows[0]["options"] = json!([base["options"][0], base["options"][0]]),
            "unavailable" => rows[0]["options"][0]["value"] = json!(30),
            "target" => request.target = Some(TargetRef::new(Kind::Goal, "G1").unwrap()),
            _ => rows[0]["options"][0]["security"] = json!("unknown"),
        }
        let mut link = connected(rows, "needs_confirm", true);
        assert_eq!(link.act(&request), Err(LinkError::InvalidAction), "{fault}");
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn direct_input_defers_to_the_engine_but_still_requires_a_challenge() {
    let key = SettingKey::CreditsApiDailyCapUsd;
    let rows = json!([{"key":key,"scope":null,"value":5,"options":[],"disabled_reason":null}]);
    let request = change(key, Scalar::Int(8));
    let mut link = connected(rows.clone(), "needs_confirm", true);
    assert_eq!(link.settings().unwrap().rows[0].key, key);
    assert!(link.client_mut().requests().is_empty());
    assert_eq!(
        link.act(&request).unwrap().status,
        ActionStatus::NeedsConfirm
    );
    assert!(link.challenge().unwrap().human_only);
    let mut bypass = connected(rows, "done", false);
    assert_eq!(bypass.act(&request), Err(LinkError::Protocol));
}

#[test]
fn direct_input_does_not_expand_the_allowed_run_modes() {
    let key = SettingKey::RunMode;
    let rows =
        json!([{"key":key,"scope":null,"value":"foreground","options":[],"disabled_reason":null}]);
    let mut link = connected(rows, "needs_confirm", false);
    assert_eq!(
        link.act(&change(key, Scalar::Str("invalid".into()))),
        Err(LinkError::InvalidAction)
    );
    assert!(link.client_mut().requests().is_empty());
    assert_eq!(
        link.act(&change(key, Scalar::Str("unattended".into()))),
        Err(LinkError::Protocol)
    );
}

#[test]
fn an_unreadable_settings_reply_prevents_submission() {
    let mut link = connected(json!([{}]), "needs_confirm", true);
    let request = change(SettingKey::UiMouse, Scalar::Bool(true));
    assert_eq!(link.act(&request), Err(LinkError::Protocol));
    assert!(link.snapshot().is_none());
    assert!(link.client_mut().requests().is_empty());
}
