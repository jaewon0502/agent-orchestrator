//! The doctor query returns the last report, not a fresh detection or an action.
use orch_client::EngineClient;
use orch_contract::{DoctorReport, Level};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkError};
use serde_json::{Value, json};

fn report_fixture(edit: impl FnOnce(&mut Value)) -> EngineLink<MockEngine> {
    let mut source = MockEngine::load("doctor_report").unwrap();
    let mut report = source.query("doctor", &json!({})).unwrap();
    edit(&mut report);
    let mut snapshot = MockEngine::load("settings_default")
        .unwrap()
        .scenario_start();
    snapshot.contract_version = "999.0".into();
    let data = json!({"about":"Last report", "snapshot":snapshot, "queries":{"doctor":report}});
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    link
}

#[test]
fn the_published_report_is_returned_verbatim_without_actions() {
    let mut source = MockEngine::load("doctor_report").unwrap();
    let expected: DoctorReport =
        serde_json::from_value(source.query("doctor", &json!({})).unwrap()).unwrap();
    let mut link = EngineLink::new(source);
    assert_eq!(link.doctor(), Err(LinkError::Offline));
    link.connect().unwrap();
    let before = link.snapshot().unwrap().clone();
    let report = link.doctor().unwrap();
    assert_eq!(report, expected);
    assert_eq!(report.findings[0].level, Level::High);
    assert_eq!(link.doctor().unwrap(), report);
    assert_eq!(link.snapshot(), Some(&before));
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn no_report_does_not_disconnect_or_trigger_a_probe() {
    let mut link = EngineLink::new(MockEngine::load("settings_default").unwrap());
    link.connect().unwrap();
    assert_eq!(link.doctor(), Err(LinkError::UnknownQuery));
    assert!(link.writable());
    assert!(link.settings().is_ok());
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn a_past_report_is_valid_and_can_be_viewed_without_a_write_lease() {
    let mut link = report_fixture(|r| r["at"] = json!(1.0));
    assert!(!link.writable());
    assert_eq!(link.doctor().unwrap().at, 1.0);
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn separate_accounts_can_each_have_a_permissions_finding() {
    let mut link = report_fixture(|r| {
        let findings = r["findings"].as_array_mut().unwrap();
        let mut other = findings[0].clone();
        for key in ["message", "fix"] {
            other[key]["args"]["account"] = json!("acct-b");
        }
        findings.insert(1, other);
    });
    let report = link.doctor().unwrap();
    assert_eq!(report.findings[0].code, "secrets_perms");
    assert_eq!(report.findings[1].code, "secrets_perms");
    assert_ne!(
        report.findings[0].message.args,
        report.findings[1].message.args
    );
}

#[test]
fn login_findings_follow_report_cli_order_and_require_known_subjects() {
    // Keep subject, message and fix consistent even for an unlisted CLI.
    for subjects in [&["claude", "agy"][..], &["agy", "claude"], &["absent"]] {
        let mut link = report_fixture(|report| {
            report["clis"][0]["login"] = json!("missing");
            let login = report["findings"][1].clone();
            let replacements = subjects.iter().map(|subject| {
                let mut finding = login.clone();
                finding["subject"] = json!(subject);
                for field in ["message", "fix"] {
                    finding[field]["args"]["harness"] = json!(subject);
                }
                finding
            });
            report["findings"]
                .as_array_mut()
                .unwrap()
                .splice(1..2, replacements);
            serde_json::from_value::<DoctorReport>(report.clone()).unwrap();
        });
        if subjects == ["claude", "agy"] {
            let report = link.doctor().unwrap();
            assert_eq!(report.findings[1].subject.as_deref(), Some("claude"));
            assert_eq!(report.findings[2].subject.as_deref(), Some("agy"));
            assert!(link.snapshot().is_some());
        } else {
            assert_eq!(link.doctor(), Err(LinkError::Protocol), "{subjects:?}");
            assert!(link.snapshot().is_none());
        }
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn git_missing_is_accepted_only_with_a_failed_git_check() {
    for git_ok in [false, true] {
        let mut link = report_fixture(|report| {
            report["git_ok"] = json!(git_ok);
            report["findings"].as_array_mut().unwrap().insert(
                0,
                json!({
                    "code":"git_missing", "subject":null, "level":"high",
                    "message":{"key":"onboard.check.git_missing","args":{"min_version":"2.38"}},
                    "fix":{"key":"onboard.fix.git_missing","args":{"min_version":"2.38"}}
                }),
            );
        });
        if git_ok {
            assert_eq!(link.doctor(), Err(LinkError::Protocol));
            assert!(link.snapshot().is_none());
        } else {
            assert_eq!(link.doctor().unwrap().findings[0].code, "git_missing");
        }
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn inconsistent_reports_are_never_exposed_as_diagnostic_advice() {
    for fault in [
        "shape",
        "code",
        "level",
        "fix",
        "subject",
        "order",
        "duplicate",
        "message",
        "harness",
        "version",
        "args",
        "extra argument",
        "account",
        "blank account",
        "message text",
        "fix text",
        "git",
    ] {
        let mut link = report_fixture(|report| {
            let f = &mut report["findings"];
            match fault {
                "shape" => {
                    f[0].as_object_mut().unwrap().remove("subject");
                }
                "code" => f[0]["code"] = json!("agent_terminal"),
                "level" => f[0]["level"] = json!("info"),
                "fix" => f[1]["fix"] = Value::Null,
                "subject" => f[1]["subject"] = json!("claude"),
                "order" => f.as_array_mut().unwrap().swap(0, 1),
                "duplicate" => f[1] = f[0].clone(),
                "message" => f[0]["message"]["key"] = json!("onboard.check.git_missing"),
                "harness" => f[3]["message"]["args"]["harness"] = json!("other"),
                "version" => f[2]["message"]["args"]["version"] = json!("other"),
                "args" => f[0]["fix"]["args"]["account"] = json!("other"),
                "account" | "blank account" => {
                    for field in ["message", "fix"] {
                        f[0][field]["args"]["account"] = if fault == "account" {
                            Value::Null
                        } else {
                            json!("  ")
                        };
                    }
                }
                "message text" | "fix text" => {
                    let field = if fault == "message text" {
                        "message"
                    } else {
                        "fix"
                    };
                    f[0][field]["text_args"] =
                        json!({"extra":{"text":"note","origin":"human","tainted":false}});
                }
                "git" => report["git_ok"] = json!(false),
                _ => f[4]["message"]["args"] = json!({"unexpected":true}),
            }
        });
        assert_eq!(link.doctor(), Err(LinkError::Protocol), "{fault}");
        assert!(link.snapshot().is_none());
        assert!(link.client_mut().requests().is_empty());
    }
}

// §27.10 does not say when the engine raises `docker_unavailable` (it may add a memory
// floor), so accept any nonnegative memory size with or without a finding.
#[test]
fn docker_findings_follow_the_engine_rule_not_a_tui_rule() {
    for case in [
        "running but too small",
        "down without a finding",
        "zero memory",
    ] {
        let mut link = report_fixture(|report| match case {
            "running but too small" => {
                report["docker"]["running"] = json!(true);
                report["docker"]["memory_gib"] = json!(1.0);
            }
            "zero memory" => report["docker"]["memory_gib"] = json!(0.0),
            _ => report["findings"]
                .as_array_mut()
                .unwrap()
                .retain(|f| f["code"] != "docker_unavailable"),
        });
        let report = link.doctor().unwrap();
        let flagged = report
            .findings
            .iter()
            .any(|f| f.code == "docker_unavailable");
        assert_eq!(flagged, case != "down without a finding", "{case}");
        assert_eq!(
            report.docker.running,
            case == "running but too small",
            "{case}"
        );
        assert!(link.snapshot().is_some());
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn a_stored_report_checks_its_own_cli_and_skill_data() {
    for issue in ["tiers", "memory", "alias", "size", "hash"] {
        let mut link = report_fixture(|report| {
            match issue {
                "tiers" => report["clis"][0]["model_tiers"] = json!(-1),
                "memory" => report["docker"]["memory_gib"] = json!(-1.0),
                "alias" => report["skills"][1]["skill_id"] = json!("K01"),
                "size" => report["skills"][0]["size_bytes"] = json!(-1),
                _ => report["skills"][0]["sha256"] = json!("x".repeat(64)),
            }
            // Each case is well typed. The invalid value must be caught by the link.
            serde_json::from_value::<DoctorReport>(report.clone()).unwrap();
        });
        assert_eq!(link.doctor(), Err(LinkError::Protocol), "{issue}");
        assert!(link.snapshot().is_none());
        assert!(link.client_mut().requests().is_empty());
    }
}
