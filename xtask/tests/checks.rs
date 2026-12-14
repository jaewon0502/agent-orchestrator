//! Drive the built xtask directly. No cargo invocation, shell, login home or provider.
use std::collections::BTreeSet;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

fn call(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(args)
        .env_clear()
        .env("PATH", "/nonexistent/xtask-no-tools")
        .env("CARGO", "/nonexistent/xtask-no-tools/cargo")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn report(args: &[&str], code: i32) -> Value {
    let output = call(args);
    assert!(output.stderr.is_empty());
    let v: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(code), "{v}");
    v
}

#[test]
fn catalog_preserves_all_kinds_and_dangerous_and_zero_turn_entries() {
    let v = report(&["checks", "list", "--json"], 0);
    let rows = v["checks"].as_array().unwrap();
    let ids: BTreeSet<_> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), 53);
    assert_eq!(ids.len(), rows.len());
    for (kind, count) in [("free", 11), ("paid", 27), ("manual", 15)] {
        assert_eq!(rows.iter().filter(|r| r["kind"] == kind).count(), count);
    }
    for row in rows {
        assert!(row["source"].as_str().unwrap().contains('§'));
        assert_eq!(row["dangerous"], row["id"] == "agy-auth-concurrency");
        if row["kind"] != "paid" {
            assert_eq!(row["expected_calls"], 0);
            assert_eq!(row["route"], "none");
        }
    }
    let find = |id: &str| rows.iter().find(|r| r["id"] == id).unwrap();
    assert_eq!(find("agy-auth-concurrency")["expected_calls"], 3);
    for id in ["agy-models", "agy-usage-shape"] {
        let query = find(id);
        assert_eq!(query["expected_calls"], 0);
        assert_eq!(query["status"], "confirmation_required");
    }
}

#[test]
fn readiness_is_not_an_execution_result() {
    let status = report(&["checks", "status", "--json"], 0);
    let hosts = usize::from(cfg!(any(target_os = "linux", target_os = "macos")));
    assert_eq!(
        status["counts"],
        json!({"ready":3+hosts,"unavailable":8-hosts,"confirmation_required":27,"needs_manual":15})
    );
    assert!(status.get("results").is_none());
    assert!(
        status["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r.get("evidence").is_none())
    );
}

#[test]
fn explicit_measurements_are_available_only_on_their_own_platform() {
    for (id, native) in [
        ("measure-linux-once", cfg!(target_os = "linux")),
        ("measure-mac-once", cfg!(target_os = "macos")),
    ] {
        let v = report(&["checks", "status", "--only", id, "--json"], 0);
        let row = &v["checks"][0];
        if native {
            assert_eq!(row["status"], "ready");
            assert!(row["notes"].as_str().unwrap().contains("--only"));
        } else {
            assert_eq!(row["status"], "unavailable");
            let v = report(&["checks", "run", "--only", id, "--json"], 0);
            assert_eq!(v["results"][0]["status"], "skip");
            assert_eq!(v["results"][0]["evidence"], json!({}));
        }
    }
}

#[test]
fn default_free_run_replays_all_cases_and_separates_skips_from_passes() {
    let v = report(&["checks", "run", "--json"], 0);
    assert_eq!(v["exit_code"], 0);
    assert_eq!(
        v["counts"],
        json!({"pass":3,"fail":0,"skip":8,"needs_manual":0})
    );
    let rows = v["results"].as_array().unwrap();
    assert_eq!(rows.len(), 11);
    assert!(rows.iter().all(|r| r["kind"] == "free"));
    for r in rows {
        assert!(!r["notes"].as_str().unwrap().is_empty());
        if r["status"] == "skip" {
            assert_eq!(r["evidence"], json!({}));
        }
    }
    let settings = rows.iter().find(|r| r["id"] == "settings-watch").unwrap();
    assert_eq!(settings["evidence"]["unchanged_outcome"], "succeeded");
    assert_eq!(settings["evidence"]["changed_outcome"], "harness_drift");
    let fixture = rows
        .iter()
        .find(|r| r["id"] == "fixtures-classify")
        .unwrap();
    let cases = fixture["evidence"]["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 23);
    for c in cases {
        assert_eq!(c["ok"], true, "{c}");
        assert_eq!(c["got"], c["expected"]);
    }
    let case = |id: &str| cases.iter().find(|r| r["id"] == id).unwrap();
    assert_eq!(case("agy-429-usage-unknown")["retry_same_content"], false);
    assert_eq!(case("agy-429-quota-left")["retry_same_content"], true);
    assert_eq!(case("agy-429-quota-left-again")["got"], "policy_block");
    assert_eq!(case("agy-429-quota-exhausted")["got"], "quota_exhausted");
    assert_eq!(
        case("claude-rate-limit-rejected")["limit_window"],
        "five_hour"
    );
    assert_eq!(case("agy-print-timeout")["got"], "timeout_infra");
    let output = v.to_string();
    for field in [
        "synthetic-private-field",
        "session_id",
        "refresh_token",
        "conversation_id",
        "AGY_ERROR",
    ] {
        assert!(!output.contains(field));
    }
}

#[test]
fn explicit_ids_override_the_kind_and_keep_first_occurrence_order() {
    let v = report(
        &[
            "checks",
            "run",
            "--kind",
            "free",
            "--only",
            "settings-watch",
            "redaction-selftest",
            "--json",
            "--only",
            "settings-watch",
            "manual-mac-24h-record",
        ],
        0,
    );
    assert_eq!(v["results"][0]["id"], "settings-watch");
    assert_eq!(v["results"][1]["id"], "redaction-selftest");
    assert_eq!(v["results"][2]["status"], "needs_manual");
    assert_eq!(
        v["counts"],
        json!({"pass":2,"fail":0,"skip":0,"needs_manual":1})
    );
}

#[test]
fn restricted_entries_have_no_execution_path() {
    for id in [
        "agy-auth-concurrency",
        "agy-models",
        "agy-usage-shape",
        "claude-r1-init-auth",
    ] {
        let v = report(
            &["checks", "run", "--only", "fixtures-classify", id, "--json"],
            2,
        );
        assert_eq!(v["exit_code"], 2);
        assert_eq!(
            v["counts"],
            json!({"pass":0,"fail":0,"skip":2,"needs_manual":0})
        );
        assert_eq!(v["results"][0]["evidence"], json!({}));
        assert_eq!(v["results"][1]["evidence"], json!({}));
    }
    let all = report(&["checks", "run", "--kind", "all", "--json"], 2);
    assert_eq!(
        all["counts"],
        json!({"pass":0,"fail":0,"skip":38,"needs_manual":15})
    );
}

#[test]
fn invalid_input_fails_before_dispatch_and_is_not_echoed() {
    for tail in [
        vec!["--only"],
        vec!["--only", "--json"],
        vec!["--only", "settings-watch", "bad-\x1b[2J"],
        vec!["--kind", "typo"],
        vec!["--kind", "free", "--kind", "manual"],
        vec!["--json", "--json"],
        vec!["--record-fixtures"],
        vec!["--include-dangerous"],
        vec!["--cli", "bad-path"],
        vec!["--model", "bad-model"],
    ] {
        let out = call(&[&["checks", "run"][..], &tail].concat());
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        let error = String::from_utf8(out.stderr).unwrap();
        assert!(!error.is_empty() && !error.contains("bad-") && !error.contains('\x1b'));
    }
}

#[test]
#[cfg(unix)]
fn invalid_unicode_is_usage_error_without_an_argument_dump() {
    use std::os::unix::ffi::OsStrExt;
    let out = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .env_clear()
        .args(["checks", "run", "--only"])
        .arg(std::ffi::OsStr::from_bytes(b"private-label-\xff"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("private-label"));
}

#[test]
fn human_output_and_existing_commands_keep_their_dispatch() {
    let manual = call(&["checks", "list", "--kind", "manual"]);
    assert!(manual.status.success());
    let text = String::from_utf8(manual.stdout).unwrap();
    assert!(text.contains("[수동]") && text.contains("manual-tui-shell-slash"));
    assert!(!text.contains("[유료]"));
    let run = call(&["checks", "run", "--only", "detect-claude"]);
    assert!(run.status.success());
    let text = String::from_utf8(run.stdout).unwrap();
    assert!(text.contains("건너뜀") && text.contains("통과 0"));
    let schema = call(&["schema", "--check"]);
    assert!(schema.status.success());
    assert!(
        String::from_utf8(schema.stdout)
            .unwrap()
            .contains("matches StatusJson")
    );
    let deps = call(&["check-deps"]);
    assert_eq!(deps.status.code(), Some(1));
    assert!(
        String::from_utf8(deps.stderr)
            .unwrap()
            .contains("check-deps: could not run")
    );
    assert_eq!(call(&["schema", "unknown"]).status.code(), Some(2));
}
