//! The settings actions against the Mock scenarios that answer them (DESIGN.md §23.3, §27.5):
//! a request the scenario turns down is turned down with the same error, and one it asks about
//! meets the same modal with the same label.

use std::path::PathBuf;

use orch_contract::{
    ActionRequest, ConfirmNeed, ConfirmState, JudgeDiversity, MessageRef, RoleRouteView,
};
use orch_engine::policy::schema::{POLICY, Policy, Problem, parse_policy, read_toml};
use orch_engine::uxview::settings::{SettingsInputs, op_label, refusal, setting_change};
use serde_json::{Value, json};

const SCENARIOS: [&str; 2] = ["settings_weaken_human_only", "home_single_judge"];

fn scenario(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../orch-mock/scenarios")
        .join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    serde_json::from_str(&text).unwrap()
}

fn policy(text: &str) -> Policy {
    let mut problems: Vec<Problem> = Vec::new();
    let doc = read_toml(POLICY, text, &mut problems).unwrap();
    let policy = parse_policy(&doc, &mut problems);
    assert_eq!(problems, vec![]);
    policy
}

/// The request a response of the scenario matches.
fn request(matched: &Value) -> ActionRequest {
    let action = matched["action"].as_str().unwrap();
    let mut params = matched["params"].clone();
    params["kind"] = json!(action);
    serde_json::from_value(json!({
        "request_id": "r1",
        "action": action,
        "item_id": matched.get("item_id").cloned().unwrap_or(Value::Null),
        "target": null,
        "params": params,
        "expect": {},
    }))
    .unwrap_or_else(|e| panic!("{matched}: {e}"))
}

#[test]
fn the_settings_answers_are_the_mock_scenarios_answers() {
    // The scenarios' settings, as in `settings_rows.rs`.
    let settings = policy("[quota]\nhuman_reserve_pct = 20\n");
    let vendors = ["anthropic".to_string(), "google".to_string()];
    let mut seen = 0;
    for name in SCENARIOS {
        let s = scenario(name);
        let roles: Vec<RoleRouteView> =
            serde_json::from_value(s["snapshot"]["orchestration"]["roles"].clone()).unwrap();
        let judge: JudgeDiversity =
            serde_json::from_value(s["snapshot"]["modes"]["judge_diversity"].clone()).unwrap();
        let inputs = SettingsInputs {
            policy: &settings,
            roles: &roles,
            vendors: &vendors,
        };
        for r in s["responses"].as_array().unwrap() {
            if !r["match"]["action"]
                .as_str()
                .is_some_and(|a| a.starts_with("settings_"))
            {
                continue;
            }
            seen += 1;
            let req = request(&r["match"]);
            let response = &r["response"];
            let turned_down = refusal(&inputs, judge, &req);
            match response["status"].as_str().unwrap() {
                "rejected" => {
                    let got = turned_down.unwrap_or_else(|| panic!("{name} {req:?}"));
                    assert_eq!(got.code(), response["error"]["code"], "{name} {req:?}");
                    assert_eq!(
                        json!(got.message()),
                        response["error"]["message"]["key"],
                        "{name} {req:?}"
                    );
                }
                "needs_confirm" => {
                    assert_eq!(turned_down, None, "{name} {req:?}");
                    let challenge = &response["challenge"];
                    let need = req.params.confirm_need(ConfirmState {
                        setting: setting_change(&inputs, &req.params),
                        ..ConfirmState::default()
                    });
                    let human_only = challenge["human_only"].as_bool().unwrap();
                    let want = if human_only {
                        ConfirmNeed::HumanOnly
                    } else {
                        ConfirmNeed::Enter
                    };
                    assert_eq!(need, want, "{name} {req:?}");
                    let label: MessageRef =
                        serde_json::from_value(challenge["op_label"].clone()).unwrap();
                    assert_eq!(
                        op_label(&inputs, &req.params),
                        Some(label),
                        "{name} {req:?}"
                    );
                }
                other => panic!("{name}: a settings answer {other}"),
            }
        }
    }
    // Five modals and a refusal in one scenario, the refused switch in the other.
    assert_eq!(seen, 7);
}
