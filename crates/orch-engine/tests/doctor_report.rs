//! Parity checks for `uxview::doctor` against the official Mock scenarios (`doctor_report.json`
//! and `onboard_no_cli.json`, DESIGN.md §22.4, §23.1, §27.10).

use std::path::PathBuf;

use orch_contract::{DetectReport, DoctorReport};
use orch_engine::uxview::doctor::{DoctorInputs, blockers, doctor_report, findings};
use serde_json::Value;

fn scenario(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../orch-mock/scenarios")
        .join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    serde_json::from_str(&text).unwrap()
}

#[test]
fn doctor_report_matches_mock_scenario_field_for_field() {
    let doc = scenario("doctor_report");
    let expected: DoctorReport =
        serde_json::from_value(doc["queries"]["doctor"].clone()).expect("doctor scenario");

    let got = doctor_report(DoctorInputs {
        at: expected.at,
        clis: expected.clis.clone(),
        docker: expected.docker.clone(),
        git_ok: expected.git_ok,
        loose_secret_accounts: vec!["acct-a".to_owned()],
        limits: expected.limits.clone(),
        skills: expected.skills.clone(),
        idle_rules: expected.idle_rules.clone(),
    });

    assert_eq!(got, expected);
}

#[test]
fn onboard_no_cli_blockers_match_mock_scenario() {
    let doc = scenario("onboard_no_cli");
    let detect: DetectReport =
        serde_json::from_value(doc["queries"]["detect"].clone()).expect("detect scenario");

    let found = findings(&detect.clis, &detect.docker, detect.git_ok, &[]);
    assert_eq!(blockers(&found), detect.blockers);
}
