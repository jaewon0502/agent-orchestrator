//! The contract types: how events read and write as JSON, and that secrets stay out of
//! `Debug`.

use std::collections::BTreeMap;

use orch_harness::{
    Credential, ErrorEvent, ErrorKind, ErrorSource, Event, EventBody, HARNESSES, Launch,
    LaunchSpec, Role, Text, Usage, is_harness,
};
use serde_json::json;

#[test]
fn events_are_tagged_by_kind_and_ignore_raw_when_compared() {
    let e = Event::new("claude", EventBody::Text(Text { text: "hi".into() }))
        .with_raw(json!({"type": "assistant"}));
    let v = serde_json::to_value(&e).unwrap();
    assert_eq!(v["body"]["event"], "text");
    assert_eq!(v["body"]["text"], "hi");
    let back: Event = serde_json::from_value(v).unwrap();
    assert_eq!(
        back,
        Event::new("claude", EventBody::Text(Text { text: "hi".into() }))
    );
    let err = EventBody::Error(ErrorEvent {
        kind: ErrorKind::RateLimit,
        source: ErrorSource::Stream,
        http_status: Some(429),
        message: "slow down".into(),
    });
    let v = serde_json::to_value(&err).unwrap();
    assert_eq!(v["event"], "error");
    assert_eq!(v["kind"], "rate_limit");
    assert_eq!(serde_json::from_value::<EventBody>(v).unwrap(), err);
    let unknown: EventBody = serde_json::from_value(json!({"event": "unknown"})).unwrap();
    assert_eq!(unknown, EventBody::Unknown);
}

#[test]
fn unknown_fields_are_refused() {
    assert!(serde_json::from_value::<Usage>(json!({"input_tokens": 1, "extra": 2})).is_err());
    let e = ErrorEvent {
        kind: ErrorKind::UpgradeRequired,
        source: ErrorSource::Stderr,
        http_status: None,
        message: "no longer supported".into(),
    };
    let v = serde_json::to_value(&e).unwrap();
    assert_eq!(v["kind"], "upgrade_required");
    assert_eq!(v["source"], "stderr");
}

#[test]
fn secrets_never_show_in_debug() {
    let cred = Credential {
        kind: "claude_oauth_token".into(),
        value: Some("sk-secret-value".into()),
    };
    let spec = LaunchSpec::new(Role::R1, "/bin/claude", "/w", "opus", cred.clone());
    assert!(!format!("{cred:?}").contains("sk-secret-value"));
    assert!(!format!("{spec:?}").contains("sk-secret-value"));
    let mut env = BTreeMap::new();
    env.insert("CLAUDE_CODE_OAUTH_TOKEN".into(), "sk-secret-value".into());
    let launch = Launch::new(vec!["claude".into()], env, "/w");
    let shown = format!("{launch:?}");
    assert!(shown.contains("CLAUDE_CODE_OAUTH_TOKEN") && !shown.contains("sk-secret-value"));
}

#[test]
fn registry_lists_every_harness() {
    assert_eq!(HARNESSES, ["claude", "agy", "codex"]);
    assert!(is_harness("codex") && !is_harness("gemini"));
}
