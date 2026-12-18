//! List and map settings use the current row, role and confirmation (§27.5, §27.10).
use orch_client::EngineClient;
use orch_contract::{
    ActionError, ActionKind, ActionParams, ActionRequest, ActionResponse, ActionResult,
    ActionStatus, Expect, Scalar, SettingKey,
};
use orch_mock::{MockEngine, Scenario, scenario_dir};
use orch_tui::link::{EngineLink, LinkError};
use serde_json::{Value, json};

fn request(params: ActionParams) -> ActionRequest {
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

fn order(values: &[&str]) -> ActionRequest {
    request(ActionParams::SettingsSetList {
        key: SettingKey::QuotaSaveOrder,
        values: values.iter().map(|s| (*s).to_owned()).collect(),
    })
}

fn pin(role: &str, offering: Option<&str>) -> ActionRequest {
    request(ActionParams::SettingsPin {
        role: role.into(),
        offering_id: offering.map(str::to_owned),
    })
}

fn connected(name: &str) -> EngineLink<MockEngine> {
    let mut link = EngineLink::new(MockEngine::load(name).unwrap());
    link.connect().unwrap();
    link
}

#[test]
fn both_changes_require_an_explicit_confirmation_in_the_official_scenario() {
    for (change, label) in [
        (order(&["google", "anthropic"]), "setting.quota.save_order"),
        (pin("verify", Some("agy-a")), "setting.parser.pins"),
    ] {
        let mut link = connected("settings_weaken_human_only");
        let now = link.snapshot().unwrap().at;
        let answer = link.act(&change).unwrap();
        assert_eq!(answer.status, ActionStatus::NeedsConfirm);
        assert_eq!(link.client_mut().requests(), &[change]);
        let prompt = answer.challenge.unwrap();
        assert_eq!(prompt.op_label.key.as_str(), label);
        assert!(!prompt.human_only);
        assert_eq!(
            link.confirm(&prompt.challenge_id, "ack".into(), now)
                .unwrap()
                .status,
            ActionStatus::Done
        );
        assert!(link.challenge().is_none());
    }
}

#[test]
fn collection_keys_cannot_use_scalar_actions_or_unadvertised_values() {
    let mut link = connected("settings_default");
    for change in [
        request(ActionParams::SettingsSet {
            key: SettingKey::ParserPins,
            value: Scalar::Str("agy-a".into()),
        }),
        request(ActionParams::SettingsSet {
            key: SettingKey::QuotaSaveOrder,
            value: Scalar::Null,
        }),
        request(ActionParams::SettingsSetList {
            key: SettingKey::ParserPins,
            values: vec![],
        }),
        request(ActionParams::SettingsSetList {
            key: SettingKey::UiMouse,
            values: vec![],
        }),
        order(&["google", "google"]),
        order(&["anthropic", "unknown"]),
        pin("build", Some("agy-a")),
        pin("unknown", None),
        pin("verify", Some("")),
    ] {
        assert_eq!(
            link.act(&change),
            Err(LinkError::InvalidAction),
            "{change:?}"
        );
    }
    assert!(link.client_mut().requests().is_empty());
}

// Reuse the published choices even for responses not covered by the scenario.
fn fixture(
    change: &ActionRequest,
    edit: impl FnOnce(&mut Value, &mut Value),
) -> EngineLink<MockEngine> {
    let key = match change.params {
        ActionParams::SettingsPin { .. } => "parser.pins",
        _ => "quota.save_order",
    };
    fixture_at("settings_default", change, key, edit)
}

fn fixture_at(
    scenario: &str,
    change: &ActionRequest,
    key: &str,
    edit: impl FnOnce(&mut Value, &mut Value),
) -> EngineLink<MockEngine> {
    let mut source = MockEngine::load(scenario).unwrap();
    let mut view = source.query("settings", &json!({})).unwrap();
    let row = view["rows"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|r| r["key"] == key)
        .unwrap();
    let snapshot = source.scenario_start();
    let mut response = json!({"request_id":"","status":"needs_confirm","challenge":{
        "challenge_id":"set","op":change.action,"human_only":false,"expires_at":snapshot.at+60.0,
        "op_label":{"key":format!("setting.{key}")}
    }});
    edit(row, &mut response);
    // Exercise the view rules on rows that still decode as valid wire types.
    serde_json::from_value::<orch_contract::SettingRow>(row.clone()).unwrap();
    let data = json!({"about":"Collection setting", "snapshot":snapshot, "queries":{"settings":view},
        "responses":[{"match":{"action":change.action},"response":response}]});
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    link
}

fn save_order(link: &mut EngineLink<MockEngine>) -> orch_contract::SettingRow {
    link.settings()
        .unwrap()
        .rows
        .into_iter()
        .find(|row| row.key == SettingKey::QuotaSaveOrder)
        .unwrap()
}

#[test]
fn codex_subscription_offers_one_localized_openai_choice_across_roles() {
    use orch_contract::{Locale, MessageKey};
    use orch_tui::i18n::{self, Part};

    let mut link = connected("settings_codex_subscription");
    let row = save_order(&mut link);
    let mut matches = row
        .options
        .iter()
        .filter(|option| matches!(&option.value, Scalar::Str(id) if id == "openai"));
    let choice = matches.next().expect("the connected subscription");
    assert!(matches.next().is_none());
    assert_eq!(choice.label.key, MessageKey::ValueVendorOpenai);
    for locale in Locale::ALL {
        assert_eq!(
            i18n::message(locale, &choice.label),
            Some(vec![Part::Literal("OpenAI")])
        );
    }
}

#[test]
fn codex_subscription_keeps_the_vendor_and_role_offering_distinct() {
    let scenario = "settings_codex_subscription";
    let mut link = connected(scenario);
    for change in [
        order(&["codex-a"]),
        pin("build", Some("openai")),
        pin("plan", Some("codex-a")),
        pin("test", Some("codex-a")),
    ] {
        assert_eq!(
            link.act(&change),
            Err(LinkError::InvalidAction),
            "{change:?}"
        );
    }
    assert!(link.client_mut().requests().is_empty());

    for (change, key) in [
        (order(&["openai", "google"]), "quota.save_order"),
        (pin("build", Some("codex-a")), "parser.pins"),
        (pin("verify", Some("codex-a")), "parser.pins"),
    ] {
        let mut link = fixture_at(scenario, &change, key, |_, _| {});
        let reply = link.act(&change).unwrap();
        assert_eq!(reply.status, ActionStatus::NeedsConfirm);
        assert!(!reply.challenge.unwrap().human_only);
        assert_eq!(link.client_mut().requests(), &[change]);
    }
}

#[test]
fn an_openai_api_ledger_does_not_enable_a_subscription_choice() {
    // The API account appears in limits, but has no subscription route (§27.10).
    let mut source = MockEngine::load("settings_default").unwrap();
    let settings = source.query("settings", &json!({})).unwrap();
    let data = json!({
        "about": "OpenAI API only",
        "snapshot": source.scenario_start(),
        "quota": [{
            "account": "openai:api", "vendor": "openai",
            "unobserved_source": "ledger", "observations": []
        }],
        "queries": {"settings": settings}
    });
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    assert!(link.snapshot().unwrap().limits.iter().any(|limit| {
        limit.vendor == "openai" && limit.source == orch_contract::QuotaSource::Ledger
    }));
    assert!(
        save_order(&mut link)
            .options
            .iter()
            .all(|option| !matches!(&option.value, Scalar::Str(id) if id == "openai"))
    );
    assert_eq!(link.act(&order(&["openai"])), Err(LinkError::InvalidAction));
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn a_disconnected_openai_subscription_can_be_cleared_but_not_reselected() {
    let clear = order(&[]);
    let mut link = fixture(&clear, |row, _| row["list"] = json!(["openai"]));
    assert_eq!(save_order(&mut link).list, ["openai"]);
    assert_eq!(link.act(&order(&["openai"])), Err(LinkError::InvalidAction));
    assert!(link.client_mut().requests().is_empty());
    let reply = link.act(&clear).unwrap();
    assert_eq!(reply.status, ActionStatus::NeedsConfirm);
    assert!(!reply.challenge.unwrap().human_only);
    assert_eq!(link.client_mut().requests(), &[clear]);
}

#[test]
fn a_subset_clear_and_role_specific_unpin_preserve_the_wire_values() {
    for change in [order(&["google"]), order(&[]), pin("verify", None)] {
        let mut link = fixture(&change, |row, _| {
            if row["key"] == "parser.pins" {
                row["map"] = json!({"verify":"agy-a","plan":"agy-a"});
            } else {
                row["list"] = json!(["anthropic", "google"]);
            }
        });
        assert_eq!(
            link.act(&change).unwrap().status,
            ActionStatus::NeedsConfirm
        );
        let sent = &link.client_mut().requests()[0];
        assert_eq!(sent, &change);
        if matches!(sent.params, ActionParams::SettingsPin { .. }) {
            assert_eq!(
                serde_json::to_value(&sent.params)
                    .unwrap()
                    .get("offering_id"),
                Some(&Value::Null)
            );
        }
    }
}

#[test]
fn neither_collection_accepts_success_without_confirmation_or_a_mislabelled_prompt() {
    for change in [order(&[]), pin("verify", None)] {
        for fault in ["accepted", "done", "wrong setting", "unexpected argument"] {
            let mut link = fixture(&change, |_, response| match fault {
                "accepted" | "done" => *response = json!({"request_id":"","status":fault}),
                "wrong setting" => {
                    response["challenge"]["op_label"]["key"] = json!("setting.ui.mouse")
                }
                _ => response["challenge"]["op_label"]["args"] = json!({"value":"other"}),
            });
            assert_eq!(link.act(&change), Err(LinkError::Protocol), "{fault}");
            assert!(!link.writable());
            assert!(link.challenge().is_none());
        }
    }
}

#[test]
fn an_inconsistent_view_never_authorizes_a_change() {
    for bad in [
        "mixed",
        "duplicate",
        "grade",
        "map",
        "entry",
        "list",
        "wrong offering",
        "missing auto",
        "extra role",
    ] {
        let change = if matches!(bad, "list" | "extra role") {
            order(&[])
        } else {
            pin("verify", None)
        };
        let mut link = fixture(&change, |row, _| match bad {
            "mixed" => row["value"] = json!("other"),
            "duplicate" => row["options"][1] = row["options"][0].clone(),
            "grade" => row["options"][0]["security"] = json!("unknown"),
            "map" => row["map"] = json!({"verify":""}),
            "entry" => row["options"][0]["entry"] = Value::Null,
            "list" => row["list"] = json!(["google", "google"]),
            "wrong offering" => row["options"][1]["label"]["args"]["offering_id"] = json!("other"),
            "missing auto" => {
                row["options"].as_array_mut().unwrap().remove(0);
            }
            _ => row["options"][0]["entry"] = json!("build"),
        });
        assert_eq!(link.act(&change), Err(LinkError::Protocol), "{bad}");
        assert!(link.client_mut().requests().is_empty());
    }
}

fn unexpected_text() -> Value {
    json!({"extra":{"text":"note","origin":"human","tainted":false}})
}

#[test]
fn vendor_order_requires_distinct_neutral_options_with_matching_plain_labels() {
    let change = order(&[]);
    for fault in [
        "scalar",
        "map",
        "duplicate",
        "grade",
        "vendor",
        "label",
        "args",
        "text",
        "blank saved",
    ] {
        let mut link = fixture(&change, |row, _| match fault {
            "scalar" => row["value"] = json!("google"),
            "map" => row["map"] = json!({"plan":"agy-a"}),
            "duplicate" => row["options"][1] = row["options"][0].clone(),
            "grade" => row["options"][0]["security"] = json!("unknown"),
            "vendor" => row["options"][0]["value"] = Value::Null,
            "label" => row["options"][0]["label"]["key"] = json!("value.vendor.google"),
            "args" => row["options"][0]["label"]["args"] = json!({"extra":true}),
            "text" => row["options"][0]["label"]["text_args"] = unexpected_text(),
            _ => row["list"] = json!([" "]),
        });
        assert_eq!(link.act(&change), Err(LinkError::Protocol), "{fault}");
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn pin_options_need_nonblank_roles_and_a_plain_automatic_choice() {
    let change = pin("verify", None);
    for fault in [
        "list",
        "auto label",
        "auto args",
        "text",
        "blank role",
        "blank saved role",
    ] {
        let mut link = fixture(&change, |row, _| match fault {
            "list" => row["list"] = json!(["google"]),
            "auto label" => row["options"][0]["label"]["key"] = json!("value.on"),
            "auto args" => row["options"][0]["label"]["args"] = json!({"extra":true}),
            "text" => row["options"][0]["label"]["text_args"] = unexpected_text(),
            "blank role" => {
                // Rename the entire group to keep its automatic choice intact.
                for option in row["options"].as_array_mut().unwrap() {
                    if option["entry"] == "plan" {
                        option["entry"] = json!(" ");
                    }
                }
            }
            _ => row["map"] = json!({" ":"agy-a"}),
        });
        assert_eq!(link.act(&change), Err(LinkError::Protocol), "{fault}");
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn scalar_settings_cannot_carry_collections_or_option_roles() {
    let change = request(ActionParams::SettingsSet {
        key: SettingKey::UiMouse,
        value: Scalar::Bool(false),
    });
    for (path, value) in [
        ("/list", json!(["google"])),
        ("/map", json!({"plan":"agy-a"})),
        ("/options/0/entry", json!("plan")),
    ] {
        let mut link = fixture_at("settings_default", &change, "ui.mouse", |row, _| {
            *row.pointer_mut(path).unwrap() = value;
        });
        assert_eq!(link.act(&change), Err(LinkError::Protocol), "{path}");
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn disabled_or_stale_choices_are_not_submitted() {
    for change in [order(&["google"]), pin("verify", Some("agy-a"))] {
        let mut disabled = fixture(&change, |row, _| {
            row["disabled_reason"] = json!({"key":"error.refused"})
        });
        assert_eq!(disabled.act(&change), Err(LinkError::InvalidAction));
        assert!(disabled.client_mut().requests().is_empty());

        let mut stale = fixture(&change, |row, _| {
            row["options"].as_array_mut().unwrap().retain(|o| {
                o["value"] != "google" && !(o["entry"] == "verify" && o["value"] == "agy-a")
            });
        });
        assert_eq!(stale.act(&change), Err(LinkError::InvalidAction));
        assert!(stale.client_mut().requests().is_empty());
    }
}

#[test]
fn disconnected_routes_can_be_cleared_without_blocking_other_settings() {
    let scalar = request(ActionParams::SettingsSet {
        key: SettingKey::UiMouse,
        value: Scalar::Bool(false),
    });
    for change in [order(&[]), pin("verify", None), scalar] {
        let mut link = fixture(&change, |row, reply| {
            if row["key"] == "parser.pins" {
                row["map"] = json!({"verify":"retired"});
            } else {
                row["list"] = json!(["retired"]);
            }
            if matches!(change.params, ActionParams::SettingsSet { .. }) {
                reply["challenge"]["op_label"]["key"] = json!("setting.ui.mouse");
            }
        });
        assert_eq!(
            link.act(&change).unwrap().status,
            ActionStatus::NeedsConfirm
        );
        assert_eq!(link.client_mut().requests(), &[change]);
    }
}

fn changes() -> [(&'static str, ActionRequest); 3] {
    let scalar = request(ActionParams::SettingsSet {
        key: SettingKey::SeedGuardrails,
        value: Scalar::Str("light".into()),
    });
    [
        ("ch-s3", scalar),
        ("ch-s4", order(&["google", "anthropic"])),
        ("ch-s5", pin("verify", Some("agy-a"))),
    ]
}

// Keep the official choices and challenge bindings, changing only the reply under test.
fn reply_to(
    change: &ActionRequest,
    id: &str,
    confirm: bool,
    edit: impl FnOnce(&mut ActionResponse),
) -> (EngineLink<MockEngine>, Result<ActionResponse, LinkError>) {
    let file = scenario_dir().join("settings_weaken_human_only.json");
    let mut data: Scenario = serde_json::from_reader(std::fs::File::open(file).unwrap()).unwrap();
    let entry = data
        .responses
        .iter_mut()
        .find(|r| {
            if confirm {
                r.when.action == ActionKind::Confirm
                    && r.when
                        .params
                        .as_ref()
                        .and_then(|p| p.get("challenge_id"))
                        .is_some_and(|v| v == id)
            } else {
                r.response
                    .challenge
                    .as_ref()
                    .is_some_and(|c| c.challenge_id == id)
            }
        })
        .unwrap();
    edit(&mut entry.response);
    let mut link = EngineLink::new(MockEngine::new(data).unwrap());
    link.connect().unwrap();
    let now = link.snapshot().unwrap().at;
    let mut answer = link.act(change);
    if confirm {
        assert_eq!(answer.unwrap().challenge.unwrap().challenge_id, id);
        answer = link.confirm(id, "ack".into(), now);
    }
    (link, answer)
}

fn bad_request() -> ActionError {
    serde_json::from_value(json!({"code":"bad_request","message":{"key":"error.bad_request"}}))
        .unwrap()
}

#[test]
fn setting_changes_cannot_offer_or_acknowledge_a_conflicting_reply() {
    for (id, change) in changes() {
        for status in [
            ActionStatus::NeedsConfirm,
            ActionStatus::Done,
            ActionStatus::Accepted,
        ] {
            let confirm = status != ActionStatus::NeedsConfirm;
            let (link, answer) = reply_to(&change, id, confirm, |reply| {
                reply.status = status;
                reply.error = Some(bad_request());
            });
            assert_eq!(answer, Err(LinkError::Protocol), "{id} {status:?}");
            assert!(link.challenge().is_none() && !link.writable());
        }
    }
}

#[test]
fn neither_step_of_a_setting_change_can_return_an_unrelated_goal() {
    for (id, change) in changes() {
        for confirm in [false, true] {
            let (link, answer) = reply_to(&change, id, confirm, |reply| {
                reply.result = Some(ActionResult::Goal {
                    goal_id: "G1".into(),
                });
            });
            assert_eq!(answer, Err(LinkError::Protocol), "{id} confirm={confirm}");
            assert!(link.challenge().is_none() && !link.writable());
        }
    }
}

#[test]
fn setting_changes_preserve_legitimate_rejections_and_stale_replies() {
    for (id, change) in changes() {
        for confirm in [false, true] {
            for status in [ActionStatus::Rejected, ActionStatus::Stale] {
                let (link, answer) = reply_to(&change, id, confirm, |reply| {
                    reply.status = status;
                    reply.challenge = None;
                    reply.error = Some(bad_request());
                });
                let reply = answer.unwrap();
                assert_eq!(reply.status, status);
                assert_eq!(reply.error, Some(bad_request()));
                assert!(link.challenge().is_none() && link.writable());
            }
        }
    }
}
