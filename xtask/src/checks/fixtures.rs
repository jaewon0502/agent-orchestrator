//! Replay only the checked-in synthetic P0 streams. Never discover or read
//! recordings, launch an adapter, or expose lines from the fixture in a report.

use super::facts::Run;
use orch_contract::Outcome;
use serde_json::{Value, json};

#[derive(Default, PartialEq)]
enum Role {
    #[default]
    Worker,
    Review,
    Commander,
}

#[derive(Default)]
struct Options {
    role: Role,
    stderr: &'static str,
    quota: Option<bool>,
    repeated: bool,
    problem: Option<&'static str>,
    window: Option<&'static str>,
    slow_down: bool,
    retry: bool,
}

struct Case {
    id: &'static str,
    file: &'static str,
    stdout: &'static str,
    exit: i32,
    expected: Outcome,
    options: Options,
}

macro_rules! case {
    ($family:literal, $id:literal, $file:literal, $exit:literal, $outcome:ident $(, $k:ident = $v:expr)*) => {
        Case {
            id: concat!($family, "-", $id),
            file: concat!($family, "/synthetic_", $file, ".jsonl"),
            stdout: include_str!(concat!("../../../tests/fixtures/", $family, "/synthetic_", $file, ".jsonl")),
            exit: $exit,
            expected: Outcome::$outcome,
            options: Options { $($k: $v,)* ..Options::default() },
        }
    };
}

const LIMIT: &str = include_str!("../../../tests/fixtures/agy/synthetic_exit3_429.stderr.txt");
const AUTH: &str = include_str!("../../../tests/fixtures/agy/synthetic_auth_failure.stderr.txt");
const TIMEOUT: &str =
    include_str!("../../../tests/fixtures/agy/synthetic_print_timeout.stderr.txt");

fn cases() -> [Case; 23] {
    [
        case!("claude", "r1-normal", "r1_normal", 0, Succeeded),
        case!(
            "claude",
            "rate-limit-rejected",
            "rate_limit_rejected",
            1,
            QuotaExhausted,
            window = Some("five_hour")
        ),
        case!(
            "claude",
            "warning-overage",
            "rate_limit_warning_overage",
            0,
            Succeeded
        ),
        case!("claude", "api-retry-529", "api_retry_529", 0, Succeeded),
        case!(
            "claude",
            "billing-error",
            "billing_error",
            1,
            BillingBlocked
        ),
        case!(
            "claude",
            "credits-required",
            "credits_required",
            1,
            QuotaExhausted
        ),
        case!("claude", "auth-failed", "auth_failed", 1, AuthInvalid),
        case!(
            "claude",
            "wrong-auth-path",
            "wrong_auth_path",
            0,
            HarnessDrift,
            problem = Some("auth_source_mismatch")
        ),
        case!(
            "claude",
            "disallowed-mcp",
            "disallowed_mcp",
            0,
            HarnessDrift,
            problem = Some("mcp_not_allowed")
        ),
        case!(
            "claude",
            "commander-ok",
            "commander_init_ok",
            0,
            Succeeded,
            role = Role::Commander
        ),
        case!(
            "claude",
            "commander-bash",
            "commander_init_bash",
            0,
            HarnessDrift,
            role = Role::Commander,
            problem = Some("commander_forbidden_tool")
        ),
        case!(
            "claude",
            "compaction",
            "compaction",
            0,
            Succeeded,
            role = Role::Commander
        ),
        case!(
            "claude",
            "r0-structured",
            "r0_structured",
            0,
            Succeeded,
            role = Role::Review
        ),
        case!(
            "claude",
            "startup-sandbox",
            "startup_sandbox_unavailable",
            1,
            HarnessDrift
        ),
        case!("agy", "r1-normal", "r1_normal", 0, Succeeded),
        case!(
            "agy",
            "r0-structured",
            "r0_plan_structured",
            0,
            Succeeded,
            role = Role::Review
        ),
        case!("agy", "denied-actions", "denied_actions", 0, TaskFail),
        case!(
            "agy",
            "auth-failure",
            "auth_failure",
            3,
            AuthInvalid,
            role = Role::Review,
            stderr = AUTH
        ),
        case!(
            "agy",
            "print-timeout",
            "print_timeout",
            3,
            TimeoutInfra,
            stderr = TIMEOUT
        ),
        case!(
            "agy",
            "429-usage-unknown",
            "exit3_429",
            3,
            Transient,
            stderr = LIMIT,
            slow_down = true
        ),
        case!(
            "agy",
            "429-quota-left",
            "exit3_429",
            3,
            Transient,
            stderr = LIMIT,
            quota = Some(true),
            slow_down = true,
            retry = true
        ),
        case!(
            "agy",
            "429-quota-left-again",
            "exit3_429",
            3,
            PolicyBlock,
            stderr = LIMIT,
            quota = Some(true),
            repeated = true
        ),
        case!(
            "agy",
            "429-quota-exhausted",
            "exit3_429",
            3,
            QuotaExhausted,
            stderr = LIMIT,
            quota = Some(false)
        ),
    ]
}

/// Record every finding in check_init order, without including tool or server names.
fn init_problems(v: &Value, agy: bool, role: &Role) -> Option<Vec<&'static str>> {
    let tools = v["tools"].as_array()?;
    let servers = v["mcp_servers"].as_array()?;
    let mut problems = Vec::new();
    if agy {
        let mode = if *role == Role::Review {
            "plan"
        } else {
            "accept-edits"
        };
        if v["permission_mode"] != mode {
            problems.push("permission_mode_mismatch");
        }
    } else {
        let expected: &[&str] = match role {
            Role::Worker => &["Bash", "Read", "Edit", "Write", "Glob", "Grep"],
            Role::Review => &["Read", "Glob", "Grep"],
            Role::Commander => &[
                "mcp__orch__dispatch",
                "mcp__orch__report",
                "mcp__orch__status",
            ],
        };
        let names = tools
            .iter()
            .map(Value::as_str)
            .collect::<Option<std::collections::BTreeSet<_>>>()?;
        // The review fixture requests a JSON schema, which may add StructuredOutput.
        let extra = names.iter().any(|name| {
            !expected.contains(name) && !(*role == Role::Review && *name == "StructuredOutput")
        });
        if extra || expected.iter().any(|name| !names.contains(name)) {
            problems.push("tools_mismatch");
        }
        if *role == Role::Commander && names.iter().any(|name| !name.starts_with("mcp__orch__")) {
            problems.push("commander_forbidden_tool");
        }
    }
    // Neither harness launches worker or review fixtures with MCP servers.
    if *role == Role::Commander {
        if servers.iter().any(|s| s["name"] != "orch") {
            problems.push("mcp_not_allowed");
        }
        // check_init builds a map keyed by name, retaining the last reported status.
        if servers
            .iter()
            .rfind(|s| s["name"] == "orch")
            .is_none_or(|s| s["status"] != "connected")
        {
            problems.push("mcp_not_connected");
        }
    } else if !servers.is_empty() {
        problems.push("mcp_not_allowed");
    }
    if !agy && !matches!(v["apiKeySource"].as_str()?, "none" | "oauth") {
        problems.push("auth_source_mismatch");
    }
    Some(problems)
}

/// Recognize the event shapes used by this fixed corpus. Extra diagnostic
/// fields are deliberately discarded. An unknown shape cannot produce a pass.
fn observe(
    stdout: &str,
    stderr: &str,
    agy: bool,
    role: &Role,
    exit: i32,
) -> Option<(Run, Vec<&'static str>)> {
    let mut run = Run {
        pid: Some(0),
        exit: Some(exit),
        ..Run::default()
    };
    let mut problems = Vec::new();
    for line in stdout.lines() {
        let v: Value = serde_json::from_str(line).ok()?;
        let kind = v["type"].as_str()?;
        if run.result_ok.is_some() {
            return None;
        }
        match (agy, kind) {
            (true, "init") | (false, "system") if agy || v["subtype"] == "init" => {
                if run.initialized {
                    return None;
                }
                problems = init_problems(&v, agy, role)?;
                run.initialized = true;
                // Any init finding implies drift. Keep the full list for the report.
                run.problem = problems.first().copied();
            }
            // Only the explicit sandbox refusal can precede init. A missing
            // init alone must not let a truncated stream pass the drift case.
            (false, "result")
                if !run.initialized
                    && v["is_error"] == true
                    && v["subtype"] == "error_during_execution"
                    && v["startup_failure_reason"] == "sandbox_required_unavailable"
                    && v["errors"].as_array()?.iter().any(|e| {
                        e.as_str()
                            .is_some_and(|s| s.contains("sandbox.failIfUnavailable"))
                    }) =>
            {
                run.result_ok = Some(false);
            }
            _ if !run.initialized => return None,
            (false, "system")
                if matches!(
                    v["subtype"].as_str(),
                    Some("api_retry" | "compact_boundary")
                ) => {}
            (false, "assistant") => {
                match v["error"].as_str() {
                    Some("authentication_failed") => run.auth = true,
                    Some("billing_error") => run.billing = true,
                    Some("rate_limit") => run.rate_limited = true,
                    None => {}
                    _ => return None,
                }
                if let Some(parts) = v["message"]["content"].as_array() {
                    run.tool_calls += parts.iter().filter(|p| p["type"] == "tool_use").count();
                }
            }
            (false, "user") => {}
            (false, "rate_limit_event") => {
                let info = &v["rate_limit_info"];
                if info["status"].as_str()? == "rejected"
                    || info["errorCode"] == "credits_required"
                    || (info["utilization"].as_f64().is_some_and(|u| u >= 1.)
                        && info["isUsingOverage"] != true)
                {
                    run.exhausted = true;
                    run.window = match info["rateLimitType"].as_str() {
                        Some("five_hour") => Some("five_hour"),
                        Some("seven_day") => Some("seven_day"),
                        None => None,
                        _ => return None,
                    };
                }
            }
            (true, "step_update") => {
                if v["tool_info"].is_object()
                    && matches!(
                        v["status"].as_str(),
                        Some(
                            "done"
                                | "completed"
                                | "complete"
                                | "success"
                                | "succeeded"
                                | "error"
                                | "failed"
                                | "canceled"
                                | "cancelled"
                                | "denied"
                        ) | None
                    )
                {
                    run.tool_calls += 1;
                }
            }
            (_, "result") => {
                let ok = if agy {
                    run.denied = v["denied_actions"]
                        .as_array()
                        .is_some_and(|a| !a.is_empty());
                    match (v["status"].as_str()?, v["finished_reason"].as_str()) {
                        ("SUCCESS", None) => true,
                        ("ERROR", Some("error")) => false,
                        ("ERROR", Some("print_timeout")) => {
                            run.timed_out = true;
                            false
                        }
                        _ => return None,
                    }
                } else {
                    if v["subtype"] != "success" {
                        return None;
                    }
                    !v["is_error"].as_bool()?
                };
                if ok && *role == Role::Review && !v["structured_output"].is_object() {
                    return None;
                }
                run.result_ok = Some(ok);
            }
            _ => return None,
        }
    }
    for line in stderr.lines() {
        run.stderr_error = true;
        if let Some(body) = line.strip_prefix("AGY_ERROR: ") {
            let e: Value = serde_json::from_str(body).ok()?;
            match e["code"].as_u64() {
                Some(429) => run.rate_limited = true,
                Some(401) => run.auth = true,
                None if e["short_error"].as_str()?.starts_with("print timeout") => {
                    run.timed_out = true
                }
                _ => return None,
            }
        } else if line.starts_with("[agy] print timeout") {
            run.timed_out = true;
        } else {
            return None;
        }
    }
    // Only an init refusal can end before the result event.
    (run.result_ok.is_some() || run.problem.is_some()).then_some((run, problems))
}

fn replay(case: &Case, stdout: &str, stderr: &str) -> Value {
    let agy = case.file.starts_with("agy/");
    let opts = &case.options;
    let Some((run, problems)) = observe(stdout, stderr, agy, &opts.role, case.exit) else {
        return json!({"id":case.id,"expected":case.expected,"ok":false,"error":"invalid_fixture"});
    };
    let Some(result) = run.classify(agy, opts.quota, opts.repeated) else {
        return json!({"id":case.id,"expected":case.expected,"ok":false,"error":"not_spawned"});
    };
    let ok = result.outcome == case.expected
        && opts.problem.is_none_or(|p| problems.contains(&p))
        && run.window == opts.window
        && result.slow_down == opts.slow_down
        && result.retry_same_content == opts.retry;
    json!({
        "id":case.id,"expected":case.expected,"got":result.outcome,"ok":ok,
        "slow_down":result.slow_down,"retry_same_content":result.retry_same_content,
        "limit_window":run.window,"init_problems":problems,
    })
}

pub(super) fn classify() -> (bool, Value) {
    let rows: Vec<_> = cases()
        .iter()
        .map(|c| replay(c, c.stdout, c.options.stderr))
        .collect();
    (rows.iter().all(|r| r["ok"] == true), json!({"cases":rows}))
}

/// Exercise the real evidence projection on both valid and broken fake streams.
/// The local report omits all free text, even fields that look like identifiers.
/// This does not authorize sanitizing or publishing a provider recording.
pub(super) fn redaction() -> (bool, Value) {
    let case = &cases()[0];
    let marker = "synthetic-private-field-한글";
    let reference = replay(case, case.stdout, "");
    let mut stream = String::new();
    for line in case.stdout.lines() {
        let Ok(mut value) = serde_json::from_str::<Value>(line) else {
            return (false, json!({"error":"invalid_fixture"}));
        };
        if !value.is_object() {
            return (false, json!({"error":"invalid_fixture"}));
        }
        value["session_id"] = json!(marker);
        value["diagnostic"] = json!({"nested":[marker],"refresh_token":marker});
        value["result"] = json!(format!("\u{1b}[2J{marker}"));
        stream.push_str(&value.to_string());
        stream.push('\n');
    }
    let valid = replay(case, &stream, "");
    let invalid = replay(case, &format!("{stream}{marker}"), "");
    let stderr = replay(case, &stream, marker);
    let clean = |row: &Value| !row.to_string().contains(marker);
    let ok = reference["ok"] == true
        && valid == reference
        && clean(&valid)
        && invalid["ok"] == false
        && clean(&invalid)
        && stderr["ok"] == false
        && clean(&stderr);
    (
        ok,
        json!({"scope":"synthetic_report","valid":valid == reference && clean(&valid),
        "malformed":clean(&invalid),"stderr":clean(&stderr)}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::path::Path;

    #[test]
    fn every_synthetic_stream_has_an_expectation() {
        let all = cases();
        let ids: BTreeSet<_> = all.iter().map(|c| c.id).collect();
        assert_eq!(ids.len(), all.len());
        let expected: BTreeSet<_> = all.iter().map(|c| c.file.to_owned()).collect();
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures");
        let mut found = BTreeSet::new();
        for harness in ["claude", "agy"] {
            for entry in std::fs::read_dir(root.join(harness)).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().into_string().unwrap();
                if name.starts_with("synthetic_") && name.ends_with(".jsonl") {
                    assert!(entry.file_type().unwrap().is_file());
                    found.insert(format!("{harness}/{name}"));
                }
            }
        }
        assert_eq!(found, expected);
    }

    #[test]
    fn a_truncated_stream_cannot_masquerade_as_the_expected_failure() {
        let all = cases();
        let startup = all
            .iter()
            .find(|c| c.id == "claude-startup-sandbox")
            .unwrap();
        let auth = all.iter().find(|c| c.id == "agy-auth-failure").unwrap();
        let wrong = all
            .iter()
            .find(|c| c.id == "claude-wrong-auth-path")
            .unwrap();
        let no_source = wrong.stdout.replace("apiKeySource", "missing");
        for (case, stdout, stderr) in [
            (startup, r#"{"type":"user"}"#, ""),
            (auth, auth.stdout.lines().next().unwrap(), AUTH),
            (wrong, no_source.as_str(), ""),
        ] {
            assert_eq!(replay(case, stdout, stderr)["ok"], false, "{}", case.id);
        }
    }

    #[test]
    fn claude_replay_reports_all_init_problems_in_reference_order() {
        let all = cases();
        for (id, specific) in [
            ("claude-disallowed-mcp", "mcp_not_allowed"),
            ("claude-commander-bash", "commander_forbidden_tool"),
        ] {
            let case = all.iter().find(|c| c.id == id).unwrap();
            let row = replay(case, case.stdout, "");
            assert_eq!(row["ok"], true, "{id}");
            assert_eq!(row["got"], "harness_drift");
            assert_eq!(row["init_problems"], json!(["tools_mismatch", specific]));
        }
    }

    #[test]
    fn missing_commander_tools_do_not_imply_a_forbidden_tool() {
        let all = cases();
        let case = all
            .iter()
            .find(|c| c.id == "claude-commander-bash")
            .unwrap();
        let mut init: Value = serde_json::from_str(case.stdout).unwrap();
        init["tools"] = json!(["mcp__orch__status"]);
        let row = replay(case, &init.to_string(), "");
        assert_eq!(row["init_problems"], json!(["tools_mismatch"]));
        assert_eq!(row["ok"], false);
        init["mcp_servers"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"orch", "status":"failed"}));
        let row = replay(case, &init.to_string(), "");
        assert_eq!(
            row["init_problems"],
            json!(["tools_mismatch", "mcp_not_connected"])
        );
    }

    #[test]
    fn agy_worker_and_review_reject_unexpected_mcp_servers() {
        let all = cases();
        for id in ["agy-r1-normal", "agy-r0-structured"] {
            let case = all.iter().find(|c| c.id == id).unwrap();
            let (init, rest) = case.stdout.split_once('\n').unwrap();
            let mut init: Value = serde_json::from_str(init).unwrap();
            init["mcp_servers"] = json!([{"name":"extra-synthetic","status":"connected"}]);
            let row = replay(case, &format!("{init}\n{rest}"), "");
            assert_eq!(row["ok"], false, "{id}");
            assert_eq!(row["got"], "harness_drift");
            assert_eq!(row["init_problems"], json!(["mcp_not_allowed"]));
            assert!(!row.to_string().contains("extra-synthetic"));
        }
    }

    #[test]
    fn an_unknown_result_status_cannot_be_hidden_by_an_expected_stderr_error() {
        let all = cases();
        let auth = all.iter().find(|c| c.id == "agy-auth-failure").unwrap();
        let invalid = auth.stdout.replace("\"ERROR\"", "\"UNKNOWN\"");
        assert_eq!(replay(auth, &invalid, AUTH)["error"], "invalid_fixture");
    }

    #[test]
    fn changing_the_evidence_changes_the_decision() {
        let all = cases();
        let normal = &all[0];
        let wrong = all
            .iter()
            .find(|c| c.id == "claude-wrong-auth-path")
            .unwrap();
        let mismatch = replay(normal, wrong.stdout, "");
        assert_eq!(mismatch["ok"], false);
        assert_eq!(mismatch["got"], "harness_drift");
        let limited = all.iter().find(|c| c.id == "agy-429-quota-left").unwrap();
        assert_eq!(replay(limited, limited.stdout, AUTH)["got"], "auth_invalid");
        assert_eq!(replay(limited, limited.stdout, "")["ok"], false);
        assert_eq!(replay(normal, "", "")["ok"], false);
        assert_eq!(replay(normal, &normal.stdout.repeat(2), "")["ok"], false);
    }
}
