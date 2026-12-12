//! Exercise the S0b interface through a trait object and synthetic inputs.
use orch_adapter_codex::CodexAdapter;
use orch_harness::{
    AuthCheckPoint, AuthConcurrency, Credential, ErrorKind, ErrorSource, EventBody, Init,
    LaunchSpec, McpServer, Role, Stdin, WorkerAdapter,
};
use serde_json::json;
use std::path::Path;

const ADAPTER: &dyn WorkerAdapter = &CodexAdapter;
const THREAD: &str = "019bd247-ad49-7000-a000-000000000001";

fn spec() -> LaunchSpec {
    let mut spec = LaunchSpec::new(
        Role::R0,
        "/managed/bin/worker",
        "/work",
        "test-model",
        Credential {
            kind: CodexAdapter::CREDENTIAL_KIND.into(),
            value: None,
        },
    );
    spec.home = "/attempt/home".into();
    spec.tmpdir = "/attempt/tmp".into();
    spec.git_config_global = "/attempt/gitconfig".into();
    spec.login_home = Some("/seats/one".into());
    spec.effort = Some("high".into());
    spec.prompt = Some("private\nsecond line".into());
    spec.source_env
        .insert("CODEX_API_KEY".into(), "inherited".into());
    spec
}

fn one(line: &str) -> EventBody {
    let mut events = ADAPTER.parse_stdout_line(line);
    assert_eq!(events.len(), 1);
    let event = events.pop().unwrap();
    assert_eq!(event.harness, "codex");
    event.body
}

#[test]
fn worker_launch_pins_the_route_and_checks_the_managed_home() {
    assert!(orch_harness::is_harness(ADAPTER.harness()));
    let cap = ADAPTER.capability();
    assert_eq!(cap.auth_concurrency, AuthConcurrency::PerHome);
    assert_eq!(cap.auth_check_point, AuthCheckPoint::PrestartOnly);
    assert!(!cap.serving_model_visible);
    let launch = ADAPTER.build_launch(&spec()).unwrap();
    assert!(ADAPTER.precheck(&launch).is_empty());
    assert_eq!(launch.stdin, Stdin::Pipe);
    assert_eq!(launch.argv.last().unwrap(), "-");
    assert!(!format!("{launch:?}").contains("private"));
    assert!(!launch.env.contains_key("CODEX_API_KEY"));
    assert_eq!(launch.env["CODEX_HOME"], "/seats/one");
    assert!(launch.files.is_empty());
    assert_eq!(launch.home_lock, spec().login_home);
    let config = Path::new("/seats/one/config.toml");
    assert_eq!(launch.env["GIT_CONFIG_GLOBAL"], "/attempt/gitconfig");
    assert_eq!(launch.home_files[0], config);
    for guidance in ["AGENTS.md", "AGENTS.override.md"] {
        let path = Path::new("/seats/one").join(guidance);
        assert!(launch.home_files.contains(&path));
        assert!(ADAPTER.check_home_file(&launch, &path, None).is_empty());
        assert!(!ADAPTER.check_home_file(&launch, &path, Some("")).is_empty());
    }
    let managed = CodexAdapter::MANAGED_CONFIG;
    assert!(
        ADAPTER
            .check_home_file(&launch, config, Some(managed))
            .is_empty()
    );
    for contents in [None, Some(""), Some(&format!("{managed}\n"))] {
        assert!(
            !ADAPTER
                .check_home_file(&launch, config, contents)
                .is_empty()
        );
    }
    assert!(
        !ADAPTER
            .check_home_file(&launch, Path::new("/other/config.toml"), Some(managed))
            .is_empty()
    );
}

#[test]
fn unsupported_features_cannot_be_silently_dropped() {
    let invalid: &[fn(&mut LaunchSpec)] = &[
        |s| s.role = Role::Commander,
        |s| s.credential.kind = "api".into(),
        |s| s.credential.value = Some("unexpected".into()),
        |s| s.stream_input = true,
        |s| s.prompt = None,
        |s| s.prompt = Some("  ".into()),
        |s| s.model = "--bad".into(),
        |s| s.effort = Some("high\"".into()),
        |s| s.effort = None,
        |s| s.login_home = None,
        |s| s.login_home = Some("/work/seat".into()),
        |s| s.login_home = Some("/work/../seat".into()),
        |s| s.login_home = Some(s.home.clone()),
        |s| s.home = s.workdir.clone(),
        |s| s.tmpdir = "relative".into(),
        |s| s.git_config_global = "/work/.gitconfig".into(),
        |s| s.exe = "/work/bin/worker".into(),
        |s| s.tools = Some(Vec::new()),
        |s| s.write_deny.push("tests/**".into()),
        |s| {
            s.extra_settings
                .insert("service_tier".into(), json!("fast"));
        },
        |s| {
            s.mcp_servers.insert("other".into(), json!({}));
        },
        |s| s.json_schema = Some("{}".into()),
    ];
    for change in invalid {
        let mut request = spec();
        change(&mut request);
        assert!(ADAPTER.build_launch(&request).is_err());
    }
    let line = ADAPTER.encode_user_message("one\ntwo");
    assert_eq!(line.lines().count(), 1);
    assert_eq!(serde_json::from_str::<String>(&line).unwrap(), "one\ntwo");
}

#[test]
fn role_and_command_cannot_be_weakened_after_preparation() {
    let clean = ADAPTER.build_launch(&spec()).unwrap();
    let changes: &[fn(&mut orch_harness::Launch)] = &[
        |l| l.role = Some(Role::R1),
        |l| l.role = None,
        |l| l.argv.clear(),
        |l| l.argv.push("--ephemeral".into()),
        |l| l.argv.insert(1, "--profile".into()),
        |l| l.stdin = Stdin::Devnull,
        |l| {
            l.env.insert("CODEX_API_KEY".into(), "unexpected".into());
        },
        |l| {
            l.env.insert("CODEX_HOME".into(), "/seats/two".into());
        },
        |l| l.home_lock = None,
        |l| l.home_files.clear(),
        |l| l.link_guard.clear(),
        |l| l.watched_files.clear(),
        |l| l.home_scrub.push("/seats/one".into()),
        |l| {
            l.files
                .insert("/seats/one/config.toml".into(), String::new());
        },
    ];
    for change in changes {
        let mut launch = clean.clone();
        change(&mut launch);
        assert!(!ADAPTER.precheck(&launch).is_empty());
    }
}

#[test]
fn init_reports_only_observed_facts_and_checks_for_drift() {
    let body = one(&json!({"type":"thread.started", "thread_id":THREAD}).to_string());
    let EventBody::Init(init) = body else {
        panic!("expected init")
    };
    assert_eq!(
        init,
        Init {
            session_id: Some(THREAD.into()),
            ..Init::default()
        }
    );
    let mut launch = ADAPTER.build_launch(&spec()).unwrap();
    assert!(ADAPTER.check_init(&init, &launch).is_empty());
    let EventBody::Init(reported) = one(&json!({
        "type":"thread.started", "thread_id": THREAD, "auth_source":"api", "model":"other"
    })
    .to_string()) else {
        panic!("expected init")
    };
    assert!(!ADAPTER.check_init(&reported, &launch).is_empty());
    for drift in [
        Init {
            model: Some("other".into()),
            ..init.clone()
        },
        Init {
            auth_source: Some("api".into()),
            ..init.clone()
        },
        Init {
            sandbox: Some("workspace-write".into()),
            ..init.clone()
        },
        Init {
            mcp_servers: vec![McpServer {
                name: "foreign".into(),
                status: None,
            }],
            ..init.clone()
        },
        Init {
            cwd: Some("/other".into()),
            ..init.clone()
        },
        Init::default(),
    ] {
        assert!(!ADAPTER.check_init(&drift, &launch).is_empty());
    }
    let version = Init {
        cli_version: Some("9.9.9".into()),
        ..init
    };
    assert!(!ADAPTER.check_init(&version, &launch).is_empty());
    launch.allowed_cli_versions.insert("9.9.9".into());
    assert!(ADAPTER.check_init(&version, &launch).is_empty());
}

#[test]
fn model_text_cannot_forge_errors_and_usage_does_not_claim_a_served_model() {
    let EventBody::Text(text) = one(
        r#"{"type":"item.completed","item":{"type":"agent_message","text":"UsageLimitReached"}}"#,
    ) else {
        panic!()
    };
    assert_eq!(text.text, "UsageLimitReached");
    let EventBody::Result(result) = one(
        r#"{"type":"turn.completed","usage":{"input_tokens":42,"cached_input_tokens":12,"output_tokens":10,"reasoning_output_tokens":3}}"#,
    ) else {
        panic!()
    };
    let usage = result.usage.unwrap();
    assert_eq!(
        (
            usage.input_tokens,
            usage.cache_read_tokens,
            usage.output_tokens,
            usage.thinking_tokens
        ),
        (30, 12, 10, 3)
    );
    assert!(result.served_models.is_empty());
    assert!(!result.is_error);
    let EventBody::ToolUse(tool) = one(
        r#"{"type":"item.started","item":{"type":"command_execution","id":"i","command":"echo unauthorized"}}"#,
    ) else {
        panic!()
    };
    assert_eq!(tool.id.as_deref(), Some("i"));
    let EventBody::ToolResult(result) = one(
        r#"{"type":"item.completed","item":{"type":"command_execution","id":"i","exit_code":1}}"#,
    ) else {
        panic!()
    };
    assert_eq!(result.tool_use_id, tool.id);
    assert!(result.is_error);
}

#[test]
fn a_retry_is_distinct_from_a_terminal_refusal() {
    let EventBody::ApiRetry(retry) = one(r#"{"type":"error","http_status":529}"#) else {
        panic!()
    };
    assert_eq!(retry.http_status, Some(529));
    assert_eq!(retry.error_kind, ErrorKind::Overloaded);
    for (error, expected) in [
        (json!({"status":"429"}), ErrorKind::RateLimit),
        (json!({"status":401}), ErrorKind::Auth),
        (json!({"status":503}), ErrorKind::Server),
        (json!({"code":"model_not_found"}), ErrorKind::ModelNotFound),
        (json!({"status":400,"code":"429"}), ErrorKind::RateLimit),
        (
            json!({"code":"rate_limit_exceeded","message":"UsageLimitReached"}),
            ErrorKind::Quota,
        ),
        (json!({"code":"billing_error"}), ErrorKind::Billing),
        (json!({"message":"unauthorized"}), ErrorKind::Auth),
        (json!({"message":"stream disconnected"}), ErrorKind::Network),
        (json!({"message":"server_error"}), ErrorKind::Server),
    ] {
        let events =
            ADAPTER.parse_stdout_line(&json!({"type":"turn.failed","error":error}).to_string());
        assert_eq!(events.len(), 2);
        assert!(
            matches!(&events[0].body, EventBody::Error(e) if e.kind == expected && e.source == ErrorSource::Stream)
        );
        assert!(matches!(&events[1].body, EventBody::Result(r) if r.is_error));
    }
    let diag =
        ADAPTER.parse_stderr("UsageLimitReached\nunauthorized: example sensitive diagnostic\n\n");
    assert!(
        matches!(&diag[0].body, EventBody::Error(e) if e.kind == ErrorKind::Auth && e.source == ErrorSource::Stderr && e.message.is_empty())
    );
    assert!(diag[0].raw.is_none());
    assert!(
        ADAPTER
            .parse_stderr("UsageLimitReached\nother failure")
            .is_empty()
    );
    assert!(ADAPTER.login_prompt("Please run codex login"));
}

#[test]
fn malformed_known_messages_and_unexpected_mcp_fail_closed() {
    for line in [
        "null",
        "[]",
        "not-json",
        "{}",
        r#"{"type":"thread.started","thread_id":"bad"}"#,
        r#"{"type":"turn.completed","usage":{"input_tokens":-1}}"#,
        r#"{"type":"turn.completed","usage":{"input_tokens":1,"cached_input_tokens":2,"output_tokens":0}}"#,
        r#"{"type":"item.completed","item":{"type":"agent_message","text":42}}"#,
        r#"{"type":"item.started","item":{"type":"mcp_tool_call"}}"#,
    ] {
        assert!(matches!(one(line), EventBody::Error(e) if e.kind == ErrorKind::Harness));
    }
    let future = ADAPTER.parse_stdout_line(r#"{"type":"future.event","n":1}"#);
    assert_eq!(future[0].body, EventBody::Unknown);
    assert_eq!(future[0].raw.as_ref().unwrap()["n"], 1);
}
