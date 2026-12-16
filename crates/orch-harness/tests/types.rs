//! The contract types: how events read and write as JSON, and that secrets stay out of
//! `Debug`.

use std::collections::BTreeMap;

use orch_harness::{
    AuthCheckPoint, AuthConcurrency, Capability, Credential, ErrorEvent, ErrorKind, ErrorSource,
    Event, EventBody, HARNESSES, Init, Launch, LaunchError, LaunchSpec, Problem, Role, Stdin, Text,
    ThinkingInOutput, Usage, WorkerAdapter, is_harness,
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

const MARKER: &str = "fake-marker-7f3c";

#[test]
fn login_home_never_shows_in_debug() {
    let cred = Credential {
        kind: "agy_os_login".into(),
        value: None,
    };
    let mut spec = LaunchSpec::new(Role::R1, "/bin/agy", "/w", "gemini", cred);
    spec.login_home = Some(format!("/Users/{MARKER}/.orch/agy-home-1").into());
    for shown in [format!("{spec:?}"), format!("{spec:#?}")] {
        assert!(!shown.contains(MARKER), "{shown}");
        assert!(
            shown.contains("login_home") && shown.contains("<hidden>"),
            "{shown}"
        );
    }
}

#[test]
fn raw_never_shows_in_event_debug_but_is_still_serialized() {
    let e = Event::new("claude", EventBody::Text(Text { text: "hi".into() }))
        .with_raw(json!({"type": "assistant", "message": MARKER}));
    for shown in [format!("{e:?}"), format!("{e:#?}")] {
        assert!(!shown.contains(MARKER), "{shown}");
        assert!(shown.contains("claude") && shown.contains("hi"), "{shown}");
    }
    let v = serde_json::to_value(&e).unwrap();
    assert_eq!(v["raw"]["message"], MARKER);
    let back: Event = serde_json::from_value(v).unwrap();
    assert_eq!(back.raw, e.raw);
}

#[test]
fn registry_lists_every_harness() {
    assert_eq!(HARNESSES, ["claude", "agy", "codex"]);
    assert!(is_harness("codex") && !is_harness("gemini"));
}

#[test]
fn stdin_values_are_snake_case_and_devnull_by_default() {
    for (stdin, wire) in [
        (Stdin::Devnull, "devnull"),
        (Stdin::Pipe, "pipe"),
        (Stdin::Prompt, "prompt"),
    ] {
        assert_eq!(serde_json::to_value(stdin).unwrap(), json!(wire));
        assert_eq!(serde_json::from_value::<Stdin>(json!(wire)).unwrap(), stdin);
    }
    assert!(serde_json::from_value::<Stdin>(json!("Prompt")).is_err());
    assert_eq!(Stdin::default(), Stdin::Devnull);
}

#[test]
fn thinking_statements_are_snake_case_and_unknown_by_default() {
    for (thinking, wire) in [
        (ThinkingInOutput::Included, "included"),
        (ThinkingInOutput::Excluded, "excluded"),
        (ThinkingInOutput::Unknown, "unknown"),
    ] {
        assert_eq!(serde_json::to_value(thinking).unwrap(), json!(wire));
        assert_eq!(
            serde_json::from_value::<ThinkingInOutput>(json!(wire)).unwrap(),
            thinking
        );
    }
    assert!(serde_json::from_value::<ThinkingInOutput>(json!("both")).is_err());
    assert_eq!(ThinkingInOutput::default(), ThinkingInOutput::Unknown);
}

#[test]
fn output_total_counts_reasoning_once() {
    use ThinkingInOutput::{Excluded, Included, Unknown};
    let usage = |output_tokens, thinking_tokens| Usage {
        input_tokens: 7,
        output_tokens,
        cache_read_tokens: 5,
        cache_write_tokens: 3,
        thinking_tokens,
    };
    for (output, thinking, statement, total) in [
        (10, 3, Included, Some(10)),
        (10, 3, Excluded, Some(13)),
        (10, 3, Unknown, Some(10)),
        (10, 0, Included, Some(10)),
        (10, 0, Excluded, Some(10)),
        (10, 10, Included, Some(10)),
        // More reasoning than output cannot be a part of it.
        (10, 11, Included, None),
        (10, 11, Excluded, Some(21)),
        (10, 11, Unknown, Some(10)),
        (u64::MAX, 1, Excluded, None),
        (u64::MAX, 1, Included, Some(u64::MAX)),
    ] {
        assert_eq!(
            usage(output, thinking).output_total(statement),
            total,
            "{output} {thinking} {statement:?}"
        );
    }
}

#[test]
fn usage_keeps_its_wire_shape() {
    let v = serde_json::to_value(Usage::default()).unwrap();
    let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "cache_read_tokens",
            "cache_write_tokens",
            "input_tokens",
            "output_tokens",
            "thinking_tokens"
        ]
    );
}

/// An adapter that states nothing about reasoning tokens.
struct Silent(Capability);

impl WorkerAdapter for Silent {
    fn harness(&self) -> &'static str {
        "test"
    }
    fn capability(&self) -> &Capability {
        &self.0
    }
    fn build_launch(&self, _spec: &LaunchSpec) -> Result<Launch, LaunchError> {
        Err(LaunchError("not used".into()))
    }
    fn precheck(&self, _launch: &Launch) -> Vec<Problem> {
        Vec::new()
    }
    fn parse_stdout_line(&self, _line: &str) -> Vec<Event> {
        Vec::new()
    }
    fn parse_stderr(&self, _text: &str) -> Vec<Event> {
        Vec::new()
    }
    fn check_init(&self, _init: &Init, _launch: &Launch) -> Vec<Problem> {
        Vec::new()
    }
    fn encode_user_message(&self, text: &str) -> String {
        text.to_owned()
    }
}

#[test]
fn an_adapter_that_states_nothing_is_unknown() {
    let adapter = Silent(Capability {
        harness: "test",
        auth_check_point: AuthCheckPoint::InitEvent,
        auth_concurrency: AuthConcurrency::Unknown,
        credential_delivery: "",
        serving_model_visible: false,
        limit_signals: &[],
        commander_tool_lock: "",
        halts_without_sandbox: None,
        cache_ttl_s: None,
        catalog_cmd: None,
        tested_versions: "",
        required_flags: &[],
        autoupdate_env: &[],
        workspace_rule_names: &[],
        workspace_rule_root_names: &[],
        text_chunks: false,
    });
    let dynamic: &dyn WorkerAdapter = &adapter;
    assert_eq!(dynamic.thinking_in_output(), ThinkingInOutput::Unknown);
    let usage = Usage {
        output_tokens: 10,
        thinking_tokens: 4,
        ..Usage::default()
    };
    assert_eq!(usage.output_total(dynamic.thinking_in_output()), Some(10));
}
