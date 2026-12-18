//! Installation and runtime checks use only contract data.
use orch_contract::{
    ActionParams, ActionRequest, ActionResult, ActionStatus, BlueprintRef, Expect, LoginState,
    MessageKey, TargetRef, ids::Kind,
};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkError};
use serde_json::{Value, json};

fn cli(name: &str) -> Value {
    json!({"harness":name, "path_display":null, "version":null, "tested":false,
        "adapter":"available", "login":"missing", "credential":"missing", "model_tiers":null,
        "quota_source":"none", "catalog_source":"none"})
}

fn scenario() -> Value {
    let snapshot = MockEngine::load("settings_default")
        .unwrap()
        .scenario_start();
    let mut detected = cli("codex");
    detected["login"] = json!("ok");
    detected["credential"] = json!("ok");
    json!({"about":"Onboarding and role routes","snapshot":snapshot,
        "queries":{"orchestration":snapshot.orchestration,
            "detect":{"at":snapshot.at,"clis":[cli("codex"), cli("agy")],
            "docker":{"installed":false,"running":false,"version":null,"memory_gib":null},
            "git_ok":true,"python_ok":true,
            "platform":{"os":"macos","arch":"arm64","apple_silicon":true,"gpu":"mps",
                "secrets_backend":"keychain","daemon_backend":"launchd"},
            "terminal":{"program":null,"truecolor":true,"clipboard":"none","select_bypass":"onboard.select_bypass.unknown"},
            "folder":{"path_display":".","kind":"empty","default_branch":null,"dirty_files":null,"manifests":[],"languages":[]},
            "proposal":{"routes":[],"judge_diversity":snapshot.modes.judge_diversity,"run_mode":snapshot.modes.run_mode,
                "approval":snapshot.modes.approval_default,"human_reserve_pct":20,"allow_api_fallback":false,
                "locale":snapshot.modes.locale,"warnings":[]},"blockers":[]}},
        "responses":[{"match":{"action":"cli_recheck","params":{"harness":"codex"}},
            "response":{"request_id":"","status":"done","result":{"kind":"cli_detect","detect":detected}}}]})
}

fn connected(data: Value) -> EngineLink<MockEngine> {
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    link
}

fn request(name: &str) -> ActionRequest {
    let params = ActionParams::CliRecheck {
        harness: name.into(),
    };
    ActionRequest {
        request_id: "check".into(),
        action: params.action(),
        params,
        item_id: None,
        target: None,
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    }
}

#[test]
fn settings_validate_cli_rows_without_requesting_a_new_report() {
    for field in ["valid", "harness", "tiers"] {
        let mut data = scenario();
        let mut entry = cli("codex");
        match field {
            "harness" => entry["harness"] = json!("  "),
            "tiers" => entry["model_tiers"] = json!(-1),
            _ => {}
        }
        data["queries"] = json!({"settings":{"rows":[],"clis":[entry],"promote":[]}});
        let mut link = connected(data);
        if field == "valid" {
            assert_eq!(link.settings().unwrap().clis[0].harness, "codex");
        } else {
            assert_eq!(link.settings(), Err(LinkError::Protocol), "{field}");
            assert!(link.snapshot().is_none());
        }
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn a_recheck_cannot_silently_report_another_cli() {
    let mut data = scenario();
    data["responses"][0]["response"]["result"]["detect"]["harness"] = json!("agy");
    let mut link = connected(data);
    assert_eq!(link.act(&request("codex")), Err(LinkError::Protocol));
    assert!(link.snapshot().is_none());
}

#[test]
fn empty_or_control_bearing_harness_names_are_not_sent() {
    for name in ["", "  ", "codex\n", "co\0dex"] {
        let mut link = connected(scenario());
        assert_eq!(link.act(&request(name)), Err(LinkError::InvalidAction));
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn a_cli_recheck_cannot_borrow_a_target_or_an_unrelated_revision() {
    let mut link = connected(scenario());
    let mut target = request("codex");
    target.target = Some(TargetRef::new(Kind::Repo, "R1").unwrap());
    let mut merge = request("codex");
    merge.expect.merge_id = Some("M1".into());
    let mut revision = request("codex");
    revision.expect.blueprint = Some(BlueprintRef {
        goal_id: "G1".into(),
        version: 1,
        hash: "unrelated".into(),
    });
    for invalid in [target, merge, revision] {
        assert_eq!(link.act(&invalid), Err(LinkError::InvalidAction));
    }
    assert!(link.client_mut().requests().is_empty());
    assert_eq!(
        link.act(&request("codex")).unwrap().status,
        ActionStatus::Done
    );
}

#[test]
fn recheck_can_find_a_new_cli_even_without_an_initial_detect_query() {
    for (name, harness, checks) in [
        ("onboard_no_cli", "claude", 2),
        ("home_single_judge", "agy", 1),
    ] {
        let mut link = EngineLink::new(MockEngine::load(name).unwrap());
        link.connect().unwrap();
        for n in 0..checks {
            let response = link.recheck_cli(format!("probe-{n}"), harness).unwrap();
            assert_eq!(response.status, ActionStatus::Done);
            assert!(matches!(response.result,
                Some(ActionResult::CliDetect { detect }) if detect.harness == harness));
        }
        assert_eq!(link.client_mut().requests().len(), checks);
    }
}

#[test]
fn reports_are_read_only_and_rechecking_only_updates_the_requested_cli() {
    let mut link = connected(scenario());
    let report = link.detect().unwrap();
    assert_eq!(report.clis[0].login, LoginState::Missing);
    // §27.10 `TerminalInfo.select_bypass` carries an `onboard.select_bypass.*` key.
    assert_eq!(
        report.terminal.select_bypass,
        MessageKey::OnboardSelectBypassUnknown
    );
    assert_eq!(
        link.orchestration().unwrap(),
        link.snapshot().unwrap().orchestration
    );
    assert!(link.client_mut().requests().is_empty());
    let before = link.snapshot().unwrap().clone();
    let response = link
        .recheck_cli("check".into(), &report.clis[0].harness)
        .unwrap();
    assert_eq!(response.status, ActionStatus::Done);
    let Some(ActionResult::CliDetect { detect }) = response.result else {
        panic!("expected a CLI result")
    };
    assert_eq!(detect.login, LoginState::Ok);
    let mut expected = request("codex");
    expected.expect.snapshot_seq = Some(before.seq);
    assert_eq!(link.client_mut().requests(), &[expected]);
    assert_eq!(link.snapshot(), Some(&before));
}

#[test]
fn read_only_links_can_inspect_reports_and_an_unknown_query_keeps_the_connection() {
    let mut data = scenario();
    data["snapshot"]["contract_version"] = json!("99.0");
    let mut link = connected(data);
    assert!(link.detect().is_ok());
    assert!(link.orchestration().is_ok());
    assert_eq!(
        link.recheck_cli("try".into(), "codex"),
        Err(LinkError::ReadOnly)
    );
    assert!(link.client_mut().requests().is_empty());
    let mut link = connected(json!({"about":"No reports", "snapshot":scenario()["snapshot"]}));
    assert_eq!(link.detect(), Err(LinkError::UnknownQuery));
    assert!(link.writable());
}

#[test]
fn a_completed_recheck_requires_a_well_formed_result() {
    for result in [Value::Null, json!({"kind":"goal","goal_id":"G1"})] {
        let mut data = scenario();
        data["responses"][0]["response"]["result"] = result;
        let mut link = connected(data);
        assert_eq!(
            link.recheck_cli("check".into(), "codex"),
            Err(LinkError::Protocol)
        );
        assert!(link.snapshot().is_none());
    }
}

#[test]
fn an_error_or_stale_result_cannot_be_presented_as_a_successful_recheck() {
    for issue in ["stale", "rejected", "negative tiers", "conflicting error"] {
        let mut data = scenario();
        let response = &mut data["responses"][0]["response"];
        match issue {
            "negative tiers" => response["result"]["detect"]["model_tiers"] = json!(-1),
            "conflicting error" => {
                response["error"] = json!({
                    "code":"refused","message":{"key":"error.refused"}
                })
            }
            status => response["status"] = json!(status),
        }
        let mut link = connected(data);
        assert_eq!(
            link.act(&request("codex")),
            Err(LinkError::Protocol),
            "{issue}"
        );
        assert!(link.snapshot().is_none());
    }
    let mut data = scenario();
    data["responses"][0]["response"] = json!({"request_id":"","status":"rejected",
        "error":{"code":"refused","message":{"key":"error.refused"}}});
    let mut link = connected(data);
    assert_eq!(
        link.act(&request("codex")).unwrap().status,
        ActionStatus::Rejected
    );
    assert!(link.writable());
}

#[test]
fn impossible_counts_or_ratios_never_reach_the_caller() {
    for field in [
        "tiers", "files", "memory", "reserve", "share", "target", "role", "pending", "count",
    ] {
        let mut data = scenario();
        let q = &mut data["queries"];
        match field {
            "tiers" => q["detect"]["clis"][0]["model_tiers"] = json!(-1),
            "files" => q["detect"]["folder"]["dirty_files"] = json!(-1),
            "memory" => q["detect"]["docker"]["memory_gib"] = json!(-1.0),
            "reserve" => q["detect"]["proposal"]["human_reserve_pct"] = json!(101),
            "share" => q["orchestration"]["verify_share"]["actual"] = json!(1.01),
            "target" => q["orchestration"]["verify_share"]["target"] = json!(-0.01),
            "role" => q["orchestration"]["roles"][0]["running_attempts"] = json!(-1),
            "pending" => q["orchestration"]["commander"]["actions_pending"] = json!(-1),
            _ => {
                q["orchestration"]["workers_by_model"] =
                    json!([{"label":"worker","vendor":"test","running":-1}])
            }
        }
        let mut link = connected(data);
        let result = if matches!(field, "share" | "target" | "role" | "pending" | "count") {
            link.orchestration().map(|_| ())
        } else {
            link.detect().map(|_| ())
        };
        assert_eq!(result, Err(LinkError::Protocol), "{field}");
        assert!(link.snapshot().is_none());
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn a_recheck_cannot_accept_a_request_and_report_an_error_at_once() {
    for refused in [false, true] {
        let mut data = scenario();
        let reply = &mut data["responses"][0]["response"];
        *reply = json!({"request_id":"","status":"accepted"});
        if refused {
            reply["error"] = json!({"code":"refused","message":{"key":"error.refused"}});
        }
        let mut link = connected(data);
        let result = link.recheck_cli("check".into(), "codex");
        if refused {
            assert_eq!(result, Err(LinkError::Protocol));
            assert!(link.snapshot().is_none());
        } else {
            assert_eq!(result.unwrap().status, ActionStatus::Accepted);
            assert!(link.writable());
        }
        assert_eq!(link.client_mut().requests().len(), 1);
    }
}

fn rejects_detect(report: Value) {
    // The message keys decode individually. Their role in this report is the error.
    serde_json::from_value::<orch_contract::DetectReport>(report.clone()).unwrap();
    let mut data = scenario();
    data["queries"]["detect"] = report;
    let mut link = connected(data);
    assert_eq!(link.detect(), Err(LinkError::Protocol));
    assert!(link.snapshot().is_none());
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn onboarding_examples_and_detection_only_blockers_remain_readable() {
    for name in [
        "onboard_no_cli",
        "onboard_single_claude",
        "onboard_two_clis",
    ] {
        let mut link = EngineLink::new(MockEngine::load(name).unwrap());
        link.connect().unwrap();
        link.detect().unwrap();
        assert!(link.client_mut().requests().is_empty());
    }

    let mut data = scenario();
    let report = &mut data["queries"]["detect"];
    report["terminal"]["select_bypass"] = json!("onboard.select_bypass.shift_drag");
    report["proposal"]["warnings"] = json!([{"key":"onboard.warn.version_untested",
        "args":{"harness":"codex","min_version":"1.0"}}]);
    report["blockers"] = json!([{"code":"agent_terminal",
        "message":{"key":"onboard.check.agent_terminal"},
        "fix":{"key":"onboard.fix.agent_terminal"}}]);
    let mut link = connected(data);
    link.detect().unwrap();
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn a_warning_cannot_replace_the_terminal_selection_hint() {
    let mut report = scenario()["queries"]["detect"].take();
    report["terminal"]["select_bypass"] = json!("onboard.warn.single_judge");
    rejects_detect(report);
}

#[test]
fn every_proposal_warning_needs_a_warning_key_and_its_arguments() {
    for invalid in [
        json!({"key":"onboard.fix.no_cli"}),
        json!({"key":"onboard.warn.version_untested","args":{"harness":"codex"}}),
        json!({"key":"onboard.warn.single_judge","args":{"extra":1}}),
        json!({"key":"onboard.warn.single_judge",
            "text_args":{"extra":{"text":"note","origin":"human","tainted":false}}}),
    ] {
        let mut report = scenario()["queries"]["detect"].take();
        report["proposal"]["warnings"] = json!([{"key":"onboard.warn.single_judge"}, invalid]);
        rejects_detect(report);
    }
}

#[test]
fn blocker_messages_and_fixes_must_describe_the_same_problem() {
    let blocker = json!({"code":"no_cli","message":{"key":"onboard.check.no_cli"},
        "fix":{"key":"onboard.fix.no_cli"}});
    let mut report = scenario()["queries"]["detect"].take();
    report["blockers"] = json!([blocker, {"code":"git_missing",
        "message":{"key":"onboard.check.git_missing","args":{"min_version":"2.4"}},
        "fix":{"key":"onboard.fix.git_missing","args":{"min_version":"2.4"}}}]);
    for (field, key) in [
        ("message", "onboard.check.agent_terminal"),
        ("fix", "onboard.fix.agent_terminal"),
    ] {
        let mut bad = report.clone();
        bad["blockers"][0][field]["key"] = json!(key);
        rejects_detect(bad);
    }
    let mut valid = scenario();
    valid["queries"]["detect"] = report.clone();
    connected(valid).detect().unwrap();
    for (field, invalid) in [
        ("code", json!("no_cli")),
        (
            "fix",
            json!({"key":"onboard.fix.git_missing","args":{"min_version":"2.5"}}),
        ),
    ] {
        let mut bad = report.clone();
        bad["blockers"][1][field] = invalid;
        rejects_detect(bad);
    }
    for field in ["message", "fix"] {
        report["blockers"][1][field]["args"] = json!({});
    }
    rejects_detect(report);
}
