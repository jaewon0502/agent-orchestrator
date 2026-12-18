//! The settings rows against the Mock scenarios that show them (DESIGN.md §23.3, §27.10): the
//! engine's rows for the scenario's settings are the scenario's rows, field for field. In the
//! scenarios of 2-alpha the whole `settings` answer is the scenario's.

use std::path::PathBuf;

use orch_contract::{CliDetect, RoleRouteView, SettingKey, SettingsView};
use orch_engine::policy::init::template_text;
use orch_engine::policy::routes::ROUTE_TABLE;
use orch_engine::policy::schema::{POLICY, Policy, Problem, parse_policy, read_toml};
use orch_engine::router::Offering;
use orch_engine::uxview::settings::{
    SettingsInputs, promote_pending, setting_rows, settings_view, subscription_vendors,
};
use serde_json::Value;

/// The scenarios with a `settings` query.
const SCENARIOS: [&str; 5] = [
    "settings_default",
    "settings_weaken_human_only",
    "promote_macos",
    "promote_linux",
    "settings_codex_subscription",
];

fn scenario(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../orch-mock/scenarios")
        .join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    serde_json::from_str(&text).unwrap()
}

/// The offerings of a scenario's roles, each as often as the roles list it. A Mock offering
/// id names its harness first (`codex-a`), on that harness's subscription route; `codex_api`
/// puts the Codex ones on the API route instead, which draws from no subscription.
fn offerings(roles: &[RoleRouteView], codex_api: bool) -> Vec<Offering> {
    roles
        .iter()
        .flat_map(|r| &r.order)
        .map(|id| {
            let harness = id.split('-').next().unwrap();
            let r = ROUTE_TABLE.iter().find(|r| r.1 == harness);
            let (route, _, owner) = r.unwrap_or_else(|| panic!("{id}: no route for {harness}"));
            let vendor = owner.split(':').next().unwrap();
            let (route, owner) = if harness == "codex" && codex_api {
                ("openai_api", "")
            } else {
                (*route, *owner)
            };
            Offering {
                id: id.clone(),
                harness: harness.into(),
                route: route.into(),
                model_alias: "m".into(),
                model: "m".into(),
                effort: None,
                model_vendor: vendor.into(),
                limit_owner: owner.into(),
            }
        })
        .collect()
}

fn roles(s: &Value) -> Vec<RoleRouteView> {
    serde_json::from_value(s["snapshot"]["orchestration"]["roles"].clone()).unwrap()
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
        let roles = roles(&s);
        // The vendors of the scenario's own routes: Codex's serves two roles but is one.
        let vendors = subscription_vendors(&offerings(&roles, false));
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

/// With Codex on the API route, the Codex scenario's save order is the default one: a vendor
/// with only an API key is not offered.
#[test]
fn an_api_key_alone_offers_no_vendor() {
    let settings = policy(template_text(POLICY).unwrap());
    let save_order = |name: &str, codex_api: bool| {
        let roles = roles(&scenario(name));
        let vendors = subscription_vendors(&offerings(&roles, codex_api));
        let rows = setting_rows(&SettingsInputs {
            policy: &settings,
            roles: &roles,
            vendors: &vendors,
        });
        let row = rows
            .into_iter()
            .find(|r| r.key == SettingKey::QuotaSaveOrder);
        row.unwrap().options
    };
    let codex = save_order("settings_codex_subscription", false);
    let openai = |options: &[orch_contract::SettingOption]| {
        options
            .iter()
            .filter(|o| o.value == orch_contract::Scalar::Str("openai".into()))
            .count()
    };
    assert_eq!(openai(&codex), 1);
    let api = save_order("settings_codex_subscription", true);
    assert_eq!(openai(&api), 0);
    assert_eq!(api, save_order("settings_default", false));
}
