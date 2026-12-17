//! The settings rows against the Mock scenarios that show them (DESIGN.md §23.3, §27.10): the
//! engine's rows for the scenario's settings are the scenario's rows, field for field. In the
//! scenarios of 2-alpha the whole `settings` answer is the scenario's.

use std::path::PathBuf;

use orch_contract::CliDetect;
use orch_contract::{RoleRouteView, SettingsView};
use orch_engine::policy::init::template_text;
use orch_engine::policy::schema::{POLICY, Policy, Problem, parse_policy, read_toml};
use orch_engine::uxview::settings::{SettingsInputs, promote_pending, setting_rows, settings_view};
use serde_json::Value;

/// The scenarios with a `settings` query.
const SCENARIOS: [&str; 4] = [
    "settings_default",
    "settings_weaken_human_only",
    "promote_macos",
    "promote_linux",
];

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

#[test]
fn the_rows_are_the_mock_scenarios_rows() {
    // The scenarios' settings: the `policy.toml` a new control folder gets, the §32.2
    // defaults with the first onboarding's 20% reserve (§32.2 `[quota]`).
    let settings = policy(template_text(POLICY).unwrap());
    assert_eq!(settings.quota.human_reserve_pct, 20);
    for name in SCENARIOS {
        let s = scenario(name);
        let view: SettingsView = serde_json::from_value(s["queries"]["settings"].clone()).unwrap();
        let roles: Vec<RoleRouteView> =
            serde_json::from_value(s["snapshot"]["orchestration"]["roles"].clone()).unwrap();
        let vendors = ["anthropic".to_string(), "google".to_string()];
        let rows = setting_rows(&SettingsInputs {
            policy: &settings,
            roles: &roles,
            vendors: &vendors,
        });
        assert_eq!(rows.len(), view.rows.len(), "{name}");
        for (got, want) in rows.iter().zip(&view.rows) {
            assert_eq!(got, want, "{name} {:?}", want.key);
        }
        // The wire form too: the screen reads JSON.
        assert_eq!(
            serde_json::to_value(&rows).unwrap(),
            s["queries"]["settings"]["rows"],
            "{name}"
        );
    }
}

#[test]
fn the_settings_answer_is_the_mock_scenarios_answer() {
    let settings = policy("[quota]\nhuman_reserve_pct = 20\n");
    // The promotion wizard's scenarios (`promote_*`) come after 2-alpha.
    for name in &SCENARIOS[..2] {
        let s = scenario(name);
        let want = &s["queries"]["settings"];
        let roles: Vec<RoleRouteView> =
            serde_json::from_value(s["snapshot"]["orchestration"]["roles"].clone()).unwrap();
        let vendors = ["anthropic".to_string(), "google".to_string()];
        // The CLIs are as the detection found them, which this view only passes on.
        let clis: Vec<CliDetect> = serde_json::from_value(want["clis"].clone()).unwrap();
        let view = settings_view(
            &SettingsInputs {
                policy: &settings,
                roles: &roles,
                vendors: &vendors,
            },
            clis,
            promote_pending(),
        );
        assert_eq!(serde_json::to_value(&view).unwrap(), *want, "{name}");
    }
}
