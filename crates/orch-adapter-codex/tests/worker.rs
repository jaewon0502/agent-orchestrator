//! Exercise the S0b interface through a trait object and synthetic inputs.
use orch_adapter_codex::CodexAdapter;
use orch_harness::{
    AuthCheckPoint, AuthConcurrency, Credential, ErrorKind, ErrorSource, EventBody, Init,
    LaunchSpec, McpServer, Role, Stdin, ThinkingInOutput, WorkerAdapter,
};
use serde_json::json;
use std::path::Path;

const ADAPTER: &dyn WorkerAdapter = &CodexAdapter;
const THREAD: &str = "019bd247-ad49-7000-a000-000000000001";

fn spec() -> LaunchSpec {
    let mut spec = LaunchSpec::new(
        Role::R1,
        "/managed/bin/worker",
        "/work",
        "test-model",
        Credential {
            kind: CodexAdapter::CREDENTIAL_KIND.into(),
            value: None,
        },
    );
    spec.home = "/attempt/home".into();
    spec.state_dir = "/attempt/state".into();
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
    assert_eq!(launch.stdin, Stdin::Prompt);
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
fn subscription_model_is_checked_at_build_and_precheck() {
    let mut request = spec();
    request.model = format!("A0._-/{}", "z".repeat(154));
    assert_eq!(request.model.len(), 160);
    let mut launch = ADAPTER.build_launch(&request).unwrap();
    let slot = launch.argv.iter().position(|a| a == "--model").unwrap() + 1;
    assert_eq!(launch.argv[slot], request.model);
    assert!(ADAPTER.precheck(&launch).is_empty());

    let over = format!("{}x", request.model);
    for invalid in [over.as_str(), "", "-x", "x:y", "x y", "xé"] {
        request.model = invalid.into();
        assert!(ADAPTER.build_launch(&request).is_err(), "{invalid:?}");
        launch.argv[slot] = invalid.into();
        let problems = ADAPTER.precheck(&launch);
        assert!(
            matches!(problems.as_slice(), [p] if p.code == "codex_command"),
            "{invalid:?}: {problems:?}"
        );
    }
}

#[test]
fn unsupported_features_cannot_be_silently_dropped() {
    let invalid: &[fn(&mut LaunchSpec)] = &[
        |s| s.role = Role::Commander,
        // No Codex setting is decided yet that locks R0's shell, write and web tools.
        |s| s.role = Role::R0,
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
        |s| s.json_schema = Some("[]".into()),
        |s| s.json_schema = Some("/attempt/schema.json".into()),
        |s| {
            s.json_schema = Some("{}".into());
            s.state_dir = "/work/state".into();
        },
        |s| {
            s.json_schema = Some("{}".into());
            s.state_dir = "/seats/one".into();
        },
        // The user's own Codex home must never become a managed login (text comparison).
        |s| {
            s.source_env.insert("HOME".into(), "/seats".into());
            s.login_home = Some("/seats".into());
        },
        |s| {
            s.source_env.insert("HOME".into(), "/Users/someone".into());
            s.login_home = Some("/Users/someone/.codex/".into());
        },
        |s| {
            s.source_env
                .insert("CODEX_HOME".into(), "/seats/one".into());
        },
    ];
    for change in invalid {
        let mut request = spec();
        change(&mut request);
        assert!(ADAPTER.build_launch(&request).is_err());
    }
    let mut other_user = spec();
    other_user
        .source_env
        .insert("HOME".into(), "/Users/someone".into());
    other_user
        .source_env
        .insert("CODEX_HOME".into(), "/Users/someone/.codex".into());
    assert!(ADAPTER.build_launch(&other_user).is_ok());
}

#[test]
fn exec_has_no_input_stream_and_takes_the_prompt_verbatim() {
    let mut streamed = spec();
    streamed.stream_input = true;
    assert!(ADAPTER.build_launch(&streamed).is_err());
    // Trait conformance only: one JSON line, newlines and quotes escaped.
    let text = "one\ntwo \"three\"\r\n";
    let line = ADAPTER.encode_user_message(text);
    assert_eq!(line.lines().count(), 1);
    assert!(!line.contains('\n') && !line.contains('\r'));
    assert_eq!(serde_json::from_str::<String>(&line).unwrap(), text);
    // The launch advertises the input mode while the prompt bytes stay in the spec.
    let request = spec();
    let launch = ADAPTER.build_launch(&request).unwrap();
    let prompt = request.prompt.as_deref().unwrap();
    assert_eq!(launch.stdin, Stdin::Prompt);
    assert!(!launch.argv.iter().any(|arg| arg.contains(prompt)));
    assert!(!format!("{launch:?}").contains("second line"));
    assert_ne!(ADAPTER.encode_user_message(prompt), prompt);
}

#[test]
fn apps_and_memories_are_disabled_per_invocation() {
    let launch = ADAPTER.build_launch(&spec()).unwrap();
    assert!(ADAPTER.precheck(&launch).is_empty());
    assert_eq!(
        launch.argv[1..],
        [
            "exec",
            "--json",
            "--strict-config",
            "--color",
            "never",
            "--sandbox",
            "workspace-write",
            "--model",
            "test-model",
            "-c",
            "model_reasoning_effort=\"high\"",
            "--disable",
            "apps",
            "--disable",
            "memories",
            "-",
        ]
    );
    assert!(ADAPTER.capability().required_flags.contains(&"--disable"));
    // The managed config on disk is not how these are turned off.
    assert!(!CodexAdapter::MANAGED_CONFIG.contains("[features]"));
    fn at(l: &orch_harness::Launch, feature: &str) -> usize {
        l.argv.iter().position(|a| a == feature).unwrap()
    }
    let changes: &[fn(&mut orch_harness::Launch)] = &[
        // Missing.
        |l| {
            let i = at(l, "apps");
            l.argv.drain(i - 1..=i);
        },
        |l| {
            let i = at(l, "memories");
            l.argv.drain(i - 1..=i);
        },
        // Replaced by another feature.
        |l| {
            let i = at(l, "memories");
            l.argv[i] = "web_search".into();
        },
        // Re-enabled afterwards, by flag or by config override.
        |l| {
            let i = l.argv.len() - 1;
            l.argv
                .splice(i..i, ["--enable".to_owned(), "apps".to_owned()]);
        },
        |l| {
            let i = l.argv.len() - 1;
            l.argv
                .splice(i..i, ["-c".to_owned(), "features.memories=true".to_owned()]);
        },
        // Duplicated.
        |l| {
            let i = l.argv.len() - 1;
            l.argv
                .splice(i..i, ["--disable".to_owned(), "apps".to_owned()]);
        },
    ];
    for change in changes {
        let mut changed = launch.clone();
        change(&mut changed);
        assert!(!ADAPTER.precheck(&changed).is_empty());
    }
}

#[test]
fn a_status_schema_is_written_by_the_caller_and_passed_to_exec() {
    let mut request = spec();
    request.json_schema = Some(r#"{ "type": "object", "required": ["status"] }"#.into());
    let launch = ADAPTER.build_launch(&request).unwrap();
    assert!(ADAPTER.precheck(&launch).is_empty());
    let path = Path::new("/attempt/state/codex-output-schema.json");
    let n = launch.argv.len();
    assert_eq!(
        launch.argv[n - 3..],
        ["--output-schema", path.to_str().unwrap(), "-"]
    );
    assert_eq!(launch.files.len(), 1);
    let written: serde_json::Value = serde_json::from_str(&launch.files[path]).unwrap();
    assert_eq!(written, json!({"type":"object","required":["status"]}));
    assert!(
        ADAPTER
            .capability()
            .required_flags
            .contains(&"--output-schema")
    );
    let changes: &[fn(&mut orch_harness::Launch)] = &[
        |l| l.files.clear(),
        |l| {
            let text = l.files.values().next().unwrap().clone();
            l.files.clear();
            l.files.insert("/attempt/state/other.json".into(), text);
        },
        |l| {
            l.files.values_mut().for_each(|text| text.push(' '));
        },
        |l| {
            l.files.values_mut().for_each(|text| *text = "[]".into());
        },
        |l| {
            l.files
                .insert("/seats/one/config.toml".into(), String::new());
        },
        |l| {
            let n = l.argv.len();
            l.argv.drain(n - 3..n - 1);
        },
    ];
    for change in changes {
        let mut changed = launch.clone();
        change(&mut changed);
        assert!(!ADAPTER.precheck(&changed).is_empty());
    }
    // Change the option, the file, or both together.
    let moved = |argv: &str, file: &str| {
        let mut changed = launch.clone();
        let text = changed.files.values().next().unwrap().clone();
        changed.files.clear();
        changed.files.insert(file.into(), text);
        let n = changed.argv.len();
        changed.argv[n - 2] = argv.into();
        changed
    };
    let name = "codex-output-schema.json";
    let current = path.to_str().unwrap();
    for (argv, file) in [
        // Same `Path`, different text.
        ("/attempt/state/./codex-output-schema.json", current),
        ("/attempt/state//codex-output-schema.json", current),
        (current, "/attempt/state/./codex-output-schema.json"),
        // A different file named in the option only.
        ("/attempt/other/codex-output-schema.json", current),
    ] {
        assert!(!ADAPTER.precheck(&moved(argv, file)).is_empty(), "{argv}");
    }
    // Both moved together onto, or inside, a protected path.
    for dir in [
        "/attempt/home",
        "/attempt/home/.codex",
        "/attempt/tmp",
        "/attempt/tmp/state",
        "/attempt/gitconfig",
        "/managed/bin/worker",
        "/work",
        "/work/.codex",
        "/seats/one",
        "/seats/one/sessions",
    ] {
        let to = format!("{dir}/{name}");
        assert!(!ADAPTER.precheck(&moved(&to, &to)).is_empty(), "{dir}");
    }
    // `Launch` has no `state_dir`; that the file stays under it is the caller's (#87) check.
    // `build_launch` still refuses a state directory on a protected path.
    for state_dir in ["/attempt/home/state", "/attempt/tmp", "/managed/bin/worker"] {
        let mut request = request.clone();
        request.state_dir = state_dir.into();
        assert!(ADAPTER.build_launch(&request).is_err(), "{state_dir}");
    }
}

#[test]
fn role_and_command_cannot_be_weakened_after_preparation() {
    let clean = ADAPTER.build_launch(&spec()).unwrap();
    let changes: &[fn(&mut orch_harness::Launch)] = &[
        |l| l.role = Some(Role::R0),
        |l| l.role = None,
        |l| l.argv.clear(),
        |l| l.argv.push("--ephemeral".into()),
        |l| l.argv.insert(1, "--profile".into()),
        |l| l.stdin = Stdin::Pipe,
        |l| l.stdin = Stdin::Devnull,
        |l| *l.argv.last_mut().unwrap() = "inline".into(),
        |l| {
            l.argv.pop();
        },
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
        // The contract's sandbox is a state. A mode string, even the requested one, is drift.
        Init {
            sandbox: Some("workspace-write".into()),
            ..init.clone()
        },
        Init {
            sandbox: Some("unavailable".into()),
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
    let enabled = Init {
        sandbox: Some("enabled".into()),
        ..init.clone()
    };
    assert!(ADAPTER.check_init(&enabled, &launch).is_empty());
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
    assert_eq!(ADAPTER.thinking_in_output(), ThinkingInOutput::Included);
    assert_eq!(usage.output_total(ADAPTER.thinking_in_output()), Some(10));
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
    for (item, is_error) in [
        (json!({"status":"declined"}), true),
        (json!({"status":"failed"}), true),
        (json!({"status":"in_progress"}), true),
        (json!({"status":"completed","exit_code":0}), false),
        (json!({"status":"completed"}), false),
    ] {
        let mut item = item;
        item["type"] = json!("command_execution");
        let EventBody::ToolResult(result) =
            one(&json!({"type":"item.completed","item":item}).to_string())
        else {
            panic!()
        };
        assert_eq!(result.is_error, is_error, "{item}");
    }
}

#[test]
fn tool_starts_preserve_the_activity_names_and_inputs_without_restarting_on_update() {
    // Activity consumes the command as a string and file changes as an array.
    let changes = json!([{"path": "src/lib.rs", "kind": "update"}]);
    for (kind, field, input) in [
        ("command_execution", "command", json!("pytest -q")),
        ("file_change", "changes", changes),
    ] {
        let mut item = json!({"type":kind, "id":"t1"});
        item[field] = input.clone();
        let mut line = json!({"type":"item.started", "item":item});
        let EventBody::ToolUse(tool) = one(&line.to_string()) else {
            panic!("expected tool start for {kind}");
        };
        assert_eq!(tool.id.as_deref(), Some("t1"));
        assert_eq!(tool.name, kind);
        assert_eq!(tool.input, input);

        line["type"] = json!("item.updated");
        assert_eq!(one(&line.to_string()), EventBody::Unknown);
    }
}

#[test]
fn malformed_tool_outcomes_cannot_count_as_success() {
    for kind in ["command_execution", "file_change"] {
        for (mut item, is_error) in [
            (json!({"status":"completed","exit_code":0}), false),
            (json!({"status":"completed"}), false),
            (json!({"exit_code":0}), false),
            (json!({"status":"completed","exit_code":null}), false),
            (json!({"status":"failed","exit_code":null}), true),
            (json!({"status":null,"exit_code":1}), true),
            (json!({"status":"completed","exit_code":"1"}), true),
            (json!({"status":"completed","exit_code":u64::MAX}), true),
            (json!({"status":"completed","exit_code":false}), true),
            (json!({"status":"completed","exit_code":0.5}), true),
            (json!({"status":true,"exit_code":0}), true),
            (json!({"status":1,"exit_code":0}), true),
        ] {
            item["type"] = json!(kind);
            item["id"] = json!("tool-1");
            let EventBody::ToolResult(result) =
                one(&json!({"type":"item.completed","item":item}).to_string())
            else {
                panic!("{item}")
            };
            assert_eq!(result.tool_use_id.as_deref(), Some("tool-1"));
            assert_eq!(result.is_error, is_error, "{item}");
        }
    }
}

#[test]
fn every_stdout_object_reaches_the_leak_scan_once() {
    let secret = "sk-example-not-a-real-secret";
    for line in [
        json!({"type":"thread.started","thread_id":THREAD}),
        json!({"type":"turn.started"}),
        json!({"type":"item.completed","item":{"type":"agent_message","text":secret}}),
        json!({"type":"item.updated","item":{"type":"agent_message","text":secret}}),
        json!({"type":"item.completed","item":{"type":"reasoning","text":secret}}),
        json!({"type":"item.started","item":{"type":"command_execution","command":secret}}),
        json!({"type":"item.completed","item":{"type":"command_execution","status":"completed","aggregated_output":secret}}),
        json!({"type":"item.completed","item":{"type":"todo_list","items":[{"text":secret}]}}),
        json!({"type":"turn.failed","error":{"message":secret}}),
        json!({"type":"error","status":503,"message":secret}),
        json!({"type":"future.event","n":secret}),
        json!({"type":"item.completed","item":{"type":"future_item","n":secret}}),
    ] {
        let events = ADAPTER.parse_stdout_line(&line.to_string());
        let raw: Vec<_> = events.iter().filter_map(|e| e.raw.as_ref()).collect();
        assert_eq!(raw, [&line], "{line}");
        assert!(events[0].raw.is_some(), "{line}");
    }
    let text = format!("not json {secret}");
    let events = ADAPTER.parse_stdout_line(&text);
    assert_eq!(events[0].raw, Some(json!(text)));
    assert!(ADAPTER.parse_stdout_line("  ").is_empty());
    // The one exception: an oversized line fails closed without a second large raw copy.
    let oversized = "x".repeat(4 * 1024 * 1024 + 1);
    let events = ADAPTER.parse_stdout_line(&oversized);
    assert_eq!(events.len(), 1);
    assert!(events[0].raw.is_none());
    assert!(matches!(&events[0].body, EventBody::Error(e) if e.kind == ErrorKind::Harness));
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
fn a_retry_notice_is_a_retry_whatever_refusal_it_quotes() {
    for (refusal, kind) in [
        (
            "unexpected status 401 Unauthorized: Unknown error",
            ErrorKind::Auth,
        ),
        (
            "unexpected status 404 Not Found: Model not found test-model",
            ErrorKind::ModelNotFound,
        ),
    ] {
        let notice = format!("Reconnecting... 1/5 ({refusal})");
        let EventBody::ApiRetry(retry) = one(&json!({"type":"error","message":notice}).to_string())
        else {
            panic!("{refusal}")
        };
        assert_eq!(retry.error_kind, kind, "{refusal}");
        let nested = json!({"type":"error","error":{"message":notice}}).to_string();
        assert!(
            matches!(one(&nested), EventBody::ApiRetry(r) if r.error_kind == kind),
            "{nested}"
        );
        // The same refusal without the notice is still an error.
        assert!(matches!(
            one(&json!({"type":"error","message":refusal}).to_string()),
            EventBody::Error(e) if e.kind == kind
        ));
    }
}

#[test]
fn thread_started_cannot_overwrite_a_reported_session_id() {
    for session_id in [json!("other"), json!(THREAD), json!(null)] {
        let line = json!({
            "type": "thread.started",
            "thread_id": THREAD,
            "session_id": session_id,
        });
        assert!(matches!(
            one(&line.to_string()),
            EventBody::Error(e) if e.kind == ErrorKind::Harness && e.source == ErrorSource::Stream
        ));
    }
}

#[test]
fn reasoning_is_included_even_when_it_accounts_for_the_entire_output() {
    for (reasoning, expected) in [(json!(null), 0), (json!(0), 0), (json!(7), 7)] {
        let line = json!({"type":"turn.completed","usage":{
            "input_tokens":4,"cached_input_tokens":4,
            "output_tokens":7,"reasoning_output_tokens":reasoning
        }});
        let EventBody::Result(result) = one(&line.to_string()) else {
            panic!("expected usage for {reasoning}");
        };
        let usage = result.usage.unwrap();
        assert_eq!(usage.input_tokens, 0);
        assert_eq!(usage.cache_read_tokens, 4);
        assert_eq!(usage.thinking_tokens, expected);
        assert_eq!(usage.output_total(ADAPTER.thinking_in_output()), Some(7));
    }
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
        r#"{"type":"turn.completed","usage":{"input_tokens":1,"cached_input_tokens":0,"output_tokens":2,"reasoning_output_tokens":3}}"#,
        r#"{"type":"item.completed","item":{"type":"agent_message","text":42}}"#,
        r#"{"type":"item.started","item":{"type":"mcp_tool_call"}}"#,
        // web_search = "disabled" in the managed config: a search means it did not apply.
        r#"{"type":"item.started","item":{"type":"web_search","query":"q"}}"#,
        r#"{"type":"item.completed","item":{"type":"web_search","query":"q"}}"#,
    ] {
        assert!(matches!(one(line), EventBody::Error(e) if e.kind == ErrorKind::Harness));
    }
    let future = ADAPTER.parse_stdout_line(r#"{"type":"future.event","n":1}"#);
    assert_eq!(future[0].body, EventBody::Unknown);
    assert_eq!(future[0].raw.as_ref().unwrap()["n"], 1);
}
