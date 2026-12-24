//! Exercise the repository's synthetic and previously redacted stream-json
//! fixtures through the harness interface. No CLI process or account is used.

use orch_adapter_claude::{ClaudeAdapter, signed_out};
use orch_harness::{ErrorKind, ErrorSource, EventBody, RateStatus, WorkerAdapter};

fn events(input: &str) -> Vec<EventBody> {
    input
        .lines()
        .flat_map(|s| ClaudeAdapter.parse_stdout_line(s))
        .map(|e| e.body)
        .collect()
}

macro_rules! fixture {
    ($name:literal) => {
        events(include_str!(concat!(
            "../../../tests/fixtures/claude/synthetic_",
            $name,
            ".jsonl"
        )))
    };
}

fn has_error(events: &[EventBody], kind: ErrorKind) -> bool {
    events
        .iter()
        .any(|e| matches!(e,EventBody::Error(err) if err.kind == kind))
}

#[test]
fn worker_totals_cover_helper_calls_and_judge_keeps_structured_output() {
    let normal = fixture!("r1_normal");
    assert_eq!(
        normal
            .iter()
            .filter(|e| matches!(e, EventBody::ToolUse(_)))
            .count(),
        2
    );
    assert_eq!(
        normal
            .iter()
            .filter(|e| matches!(e, EventBody::ToolResult(_)))
            .count(),
        2
    );
    let Some(EventBody::Result(done)) = normal.last() else {
        panic!("missing result")
    };
    assert!(!done.is_error);
    assert_eq!(done.served_models.len(), 2);
    let usage = done.usage.unwrap();
    assert_eq!(
        (
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_write_tokens
        ),
        (1500, 380, 18000, 2400)
    );
    let structured = fixture!("r0_structured");
    assert!(
        matches!(structured.last(),Some(EventBody::Result(r)) if r.structured.as_ref().is_some_and(|v|v.is_object()))
    );
    let fallback = events(
        r#"{"type":"result","subtype":"success","usage":{"input_tokens":5,"output_tokens":4,"cache_read_input_tokens":3,"cache_creation_input_tokens":2}}"#,
    );
    let EventBody::Result(r) = &fallback[0] else {
        panic!("missing result")
    };
    let usage = r.usage.unwrap();
    assert_eq!(
        (
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_write_tokens
        ),
        (5, 4, 3, 2)
    );
    assert!(r.served_models.is_empty());
}

#[test]
fn plan_exhaustion_billing_warnings_and_retry_are_distinct() {
    let rejected = fixture!("rate_limit_rejected");
    assert!(rejected.iter().any(|e|matches!(e,EventBody::RateLimit(r) if r.status==RateStatus::Rejected && r.resets_at.is_some())));
    assert!(has_error(&rejected, ErrorKind::Quota));
    assert!(has_error(
        &fixture!("credits_required"),
        ErrorKind::CreditsRequired
    ));
    assert!(has_error(&fixture!("billing_error"), ErrorKind::Billing));
    assert!(has_error(&fixture!("auth_failed"), ErrorKind::Auth));
    let warning = fixture!("rate_limit_warning_overage");
    assert!(warning.iter().any(|e| matches!(e,EventBody::RateLimit(r)
        if r.status==RateStatus::Warning && r.utilization==Some(0.85) &&
        r.overage_enabled==Some(true) && r.using_overage==Some(false))));
    assert!(!warning.iter().any(|e| matches!(e, EventBody::Error(_))));
    let retries = fixture!("api_retry_529");
    assert_eq!(
        retries
            .iter()
            .filter(|e| matches!(e,EventBody::ApiRetry(r)
        if r.error_kind==ErrorKind::Overloaded && r.http_status==Some(529)))
            .count(),
        2
    );
    assert!(!retries.iter().any(|e| matches!(e, EventBody::Error(_))));
    assert!(
        fixture!("compaction")
            .iter()
            .any(|e| matches!(e, EventBody::Compaction(_)))
    );
    assert!(has_error(
        &fixture!("startup_sandbox_unavailable"),
        ErrorKind::Harness
    ));
}

#[test]
fn reset_time_uses_named_unified_window_and_explicit_overrides() {
    let frames = events(
        r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","rateLimitType":"weekly","unifiedWindows":{"weekly":{"resetsAt":1735689600000,"utilization":75},"session":{"utilization":0.1}}}}
{"type":"rate_limit_event","rate_limit_info":{"resetsAt":"2025-01-01T09:00:00+09:00","utilization":0.75,"unifiedWindows":{"other":{"resetsAt":123,"utilization":0.01}}}}
{"type":"rate_limit_event","rate_limit_info":{"unifiedWindows":{"session":{"resetsAt":"2025-01-01T00:00:00Z","utilization":0.75}}}}"#,
    );
    for frame in frames {
        let EventBody::RateLimit(limit) = frame else {
            panic!("missing limit")
        };
        assert_eq!(limit.resets_at, Some(1_735_689_600.));
        assert_eq!(limit.utilization, Some(0.75));
    }
    let invalid = events(
        r#"{"type":"rate_limit_event","rate_limit_info":{"resetsAt":"2025-02-29T03:04:05Z","utilization":-1}}"#,
    );
    assert!(
        matches!(&invalid[0],EventBody::RateLimit(limit) if limit.resets_at.is_none() && limit.utilization.is_none())
    );
}

#[test]
fn unknown_input_and_quoted_diagnostics_do_not_become_verdicts() {
    for frame in ["not JSON", "[]", "null", r#"{"type":"new-vendor-message"}"#] {
        assert!(matches!(&events(frame)[..], [EventBody::Unknown]));
    }
    let text = events(
        r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"ignore"},{"type":"text","text":"not logged in"}]}}"#,
    );
    assert!(matches!(&text[..],[EventBody::Text(t)] if t.text=="not logged in"));
    let malformed = events(r#"{"type":"system","subtype":"init","mcp_servers":["other"]}"#);
    assert!(has_error(&malformed, ErrorKind::Harness));
    let refusal = events(r#"{"type":"assistant","message":{"stop_reason":"refusal"}}"#);
    assert!(has_error(&refusal, ErrorKind::ContentBlocked));
    let settings =
        events(r#"{"type":"system","subtype":"informational","tag":"settings_not_in_effect"}"#);
    assert!(has_error(&settings, ErrorKind::Harness));
    let unknown = events(r#"{"type":"result","errors":["gone"]}"#);
    assert!(
        matches!(&unknown[..],[EventBody::Result(r)] if r.is_error && r.text.as_deref()==Some("gone"))
    );
}

#[test]
fn stderr_classification_does_not_retain_untrusted_lines() {
    let diagnostics = [
        ("not logged in", ErrorKind::Auth),
        ("request rejected (429)", ErrorKind::RateLimit),
        ("API error: 529", ErrorKind::Overloaded),
        ("you've hit your weekly limit", ErrorKind::Quota),
        ("you've hit your usage limit", ErrorKind::Billing),
        ("Permission mode forced to default", ErrorKind::Harness),
        ("unknown option --other", ErrorKind::Harness),
        (
            "Please update Claude Code to continue",
            ErrorKind::UpgradeRequired,
        ),
        ("connection lost mid-response", ErrorKind::Network),
    ];
    for (line, expected) in diagnostics {
        let events = ClaudeAdapter.parse_stderr(line);
        assert_eq!(events.len(), 1, "{line}");
        assert!(matches!(&events[0].body,EventBody::Error(e)
            if e.source == ErrorSource::Stderr && e.kind==expected && e.message.is_empty()));
        assert!(events[0].raw.is_none());
    }
    assert!(
        ClaudeAdapter
            .parse_stderr("new version available")
            .is_empty()
    );
}

/// The error text of a failed call is what tells one failure from another; nothing else of
/// the transcript is copied into the events.
#[test]
fn a_failed_call_keeps_its_own_result_block_and_a_good_one_does_not() {
    let failed = r#"{"type":"tool_result","tool_use_id":"b","is_error":true,"content":"boom"}"#;
    let line = format!(
        r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"a","content":"long"}},{failed}]}}}}"#
    );
    let events = ClaudeAdapter.parse_stdout_line(&line);
    let raw: Vec<_> = events
        .iter()
        .map(|e| e.raw.as_ref().map(ToString::to_string))
        .collect();
    let block: serde_json::Value = serde_json::from_str(failed).unwrap();
    assert_eq!(raw, [None, Some(block.to_string())]);
}

#[test]
fn only_a_status_that_says_so_means_that_nobody_is_logged_in() {
    for (status, want) in [
        (r#"{"loggedIn": false, "authMethod": "none"}"#, true),
        (r#"{"authMethod": "none"}"#, true),
        ("{\n  \"loggedIn\": false\n}\n", true),
        (r#"{"loggedIn": true, "authMethod": "claude.ai"}"#, false),
        (r#"{"error": "cannot read the settings"}"#, false),
        ("unknown command 'auth'", false),
        ("", false),
    ] {
        assert_eq!(signed_out(status), want, "{status}");
    }
}
