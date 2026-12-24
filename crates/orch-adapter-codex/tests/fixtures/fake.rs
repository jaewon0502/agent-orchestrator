//! Standalone synthetic CLI compiled by tests/process.rs. No network, login or CLI dependency.
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::exit;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

unsafe extern "C" {
    fn signal(signum: i32, handler: usize) -> usize;
}

const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;
static INTERRUPTED: AtomicBool = AtomicBool::new(false);
static TERMINATED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_interrupt(_: i32) {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

extern "C" fn on_terminate(_: i32) {
    TERMINATED.store(true, Ordering::SeqCst);
}

/// Record each stop signal in the login home. `graceful` ends its turn on SIGINT;
/// `stubborn` keeps running (with a lingering child) until SIGKILL. With `drift` the
/// managed settings change only once both handlers are in place.
fn wait_for_signals(home: &Path, stubborn: bool, drift: bool) {
    let interrupt: extern "C" fn(i32) = on_interrupt;
    let terminate: extern "C" fn(i32) = on_terminate;
    unsafe {
        signal(SIGINT, interrupt as usize);
        if stubborn {
            signal(SIGTERM, terminate as usize);
        }
    }
    fs::write(home.join("armed"), "").unwrap();
    if stubborn {
        let child = std::process::Command::new(env::current_exe().unwrap())
            .arg("--linger")
            .spawn()
            .unwrap();
        fs::write(home.join("grandchild"), child.id().to_string()).unwrap();
    }
    if drift {
        fs::write(home.join("config.toml"), "# changed").unwrap();
    }
    let start = Instant::now();
    let (mut interrupted, mut terminated) = (false, false);
    while start.elapsed() < Duration::from_secs(30) {
        if !interrupted && INTERRUPTED.load(Ordering::SeqCst) {
            interrupted = true;
            fs::write(home.join("interrupted"), "").unwrap();
            if !stubborn {
                exit(130);
            }
        }
        if !terminated && TERMINATED.load(Ordering::SeqCst) {
            terminated = true;
            fs::write(home.join("terminated"), "").unwrap();
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Today's UTC date folder; the adapter allows a day of slack for local time.
fn today() -> String {
    let days = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        / 86_400;
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}/{m:02}/{d:02}")
}

// A managed worker must see the restricted command and private schema even
// before stdin is released by the manager's process-group observer.
fn check_managed_worker(home: &Path, args: &[String], plan: bool) {
    let path = args[args.len() - 2].as_str();
    let (sandbox, outside_git) = if plan {
        ("read-only", Some("--skip-git-repo-check"))
    } else {
        ("workspace-write", None)
    };
    let mut expected = vec![
        "exec",
        "--json",
        "--strict-config",
        "--color",
        "never",
        "--sandbox",
        sandbox,
        "--model",
        "test-model",
        "-c",
        "model_reasoning_effort=\"high\"",
    ];
    expected.extend(outside_git);
    expected.extend([
        "--disable",
        "apps",
        "--disable",
        "memories",
        "--disable",
        "multi_agent",
        "--output-schema",
        path,
        "-",
    ]);
    assert!(args == expected);
    let file = Path::new(path);
    let dir = file.parent().unwrap();
    assert!(file.is_absolute() && file.file_name().unwrap() == "codex-output-schema.json");
    for root in [
        home.to_owned(),
        env::current_dir().unwrap(),
        PathBuf::from(env::var_os("HOME").unwrap()),
        PathBuf::from(env::var_os("TMPDIR").unwrap()),
    ] {
        assert!(
            !dir.canonicalize()
                .unwrap()
                .starts_with(root.canonicalize().unwrap())
        );
    }
    let parent = dir.symlink_metadata().unwrap();
    let meta = file.symlink_metadata().unwrap();
    assert!(parent.is_dir() && parent.mode() & 0o777 == 0o700);
    assert!(meta.is_file() && meta.mode() & 0o777 == 0o600 && meta.nlink() == 1);
    assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    assert_eq!(
        fs::read_to_string(file).unwrap(),
        r#"{"additionalProperties":false,"properties":{"status":{"enum":["done","blocked"],"type":"string"}},"required":["status"],"type":"object"}"#
    );
    fs::write(home.join("schema-path"), path).unwrap();
    fs::write(home.join("schema-ready"), "").unwrap();
}

fn main() {
    let args: Vec<_> = env::args().skip(1).collect();
    if args == ["--fixture-ready"] {
        return;
    }
    if args == ["--finish-rollout"] {
        // Stdout now points at the partial log instead of the adapter's pipe.
        std::thread::sleep(Duration::from_millis(350));
        println!("}}");
        return;
    }
    if args == ["--linger"] {
        std::thread::sleep(std::time::Duration::from_secs(30));
        return;
    }
    let home = PathBuf::from(env::var_os("CODEX_HOME").unwrap());
    assert_ne!(home.as_os_str(), env::var_os("HOME").unwrap());
    assert!(env::vars_os().all(|(k, _)| matches!(
        k.to_str().unwrap(),
        "CODEX_HOME"
            | "HOME"
            | "TMPDIR"
            | "PATH"
            | "LANG"
            | "GIT_CONFIG_NOSYSTEM"
            | "GIT_CONFIG_GLOBAL"
            | "GIT_TERMINAL_PROMPT"
            | "__CF_USER_TEXT_ENCODING"
    )));
    let config = fs::read_to_string(home.join("config.toml")).unwrap();
    for setting in [
        "forced_login_method = \"chatgpt\"",
        "mcp_servers = {}",
        "inherit = \"none\"",
        "approval_policy = \"never\"",
        "service_tier = \"default\"",
    ] {
        assert!(config.contains(setting));
    }
    if args == ["login", "status"] {
        if home.join("expect-prompt").exists() {
            fs::write(home.join("probe-ran"), "").unwrap();
        }
        if let Ok(change) = fs::read_to_string(home.join("probe-change")) {
            match change.as_str() {
                "wait-for-cancel" => {
                    fs::write(home.join("probe-ready"), "").unwrap();
                    std::thread::sleep(Duration::from_secs(30));
                }
                "replace-program" => {
                    let program = env::current_exe().unwrap();
                    let original = program.with_extension("original");
                    fs::rename(&program, &original).unwrap();
                    fs::copy(original, program).unwrap();
                }
                "replace-workdir" => {
                    let work = home.parent().unwrap().join("example repo");
                    fs::rename(&work, work.with_extension("original")).unwrap();
                    fs::create_dir(work).unwrap();
                }
                "conflict" | "both" => {
                    println!("Logged in using ChatGPT");
                    if change == "conflict" {
                        eprintln!("Logged in with an API key");
                        return;
                    }
                }
                "padded" | "padded-conflict" => {
                    println!("Logged in using ChatGPT");
                    if change == "padded-conflict" {
                        eprintln!("Logged in with an API key");
                    }
                    std::io::stderr().write_all(&[b' '; 64 * 1024]).unwrap();
                    return;
                }
                "change-after-output" => {
                    println!("Logged in using ChatGPT");
                    std::io::stdout().flush().unwrap();
                    fs::write(home.join("config.toml"), "# changed after output").unwrap();
                    return;
                }
                "signed-out" | "broken" => {
                    eprintln!("WARNING: something else");
                    eprintln!(
                        "{}",
                        if change == "broken" {
                            "Error loading configuration"
                        } else {
                            "Not logged in"
                        }
                    );
                    exit(1);
                }
                "reject-after-change" | "hang-after-change" => {
                    fs::write(home.join("config.toml"), "# changed during login").unwrap();
                    if change == "hang-after-change" {
                        std::thread::sleep(std::time::Duration::from_secs(30));
                    }
                    exit(1);
                }
                _ => panic!("unexpected probe change"),
            }
        }
        if home.join("other-route").exists() {
            eprintln!("Logged in with an API key");
        } else {
            eprintln!("Logged in using ChatGPT");
        }
        return;
    }

    let expected_prompt = fs::read_to_string(home.join("expect-prompt")).ok();
    let plan = home.join("expect-plan").exists();
    if expected_prompt.is_some() {
        check_managed_worker(&home, &args, plan);
    }
    if home.join("probe-change").exists() {
        fs::write(home.join("worker-ran"), "").unwrap();
    }
    if home.join("record-stdin").exists() {
        // Survive SIGINT, then record every byte that reached stdin before it closed.
        let interrupt: extern "C" fn(i32) = on_interrupt;
        unsafe {
            signal(SIGINT, interrupt as usize);
        }
        fs::write(home.join("armed"), "").unwrap();
        let mut received = Vec::new();
        std::io::stdin().read_to_end(&mut received).unwrap();
        fs::write(home.join("received"), received).unwrap();
        return;
    }
    let mut mode = String::new();
    std::io::stdin().read_to_string(&mut mode).unwrap();
    let read_only = mode == "judge" || plan;
    let sandbox = if read_only {
        "read-only"
    } else {
        "workspace-write"
    };
    assert_eq!(args[0], "exec");
    for flag in ["--json", "--strict-config", "--model", "--sandbox"] {
        assert!(args.iter().any(|a| a == flag));
    }
    assert!(!args.iter().any(|a| a == "--ephemeral" || a == &mode));
    assert_eq!(args.last().unwrap(), "-");
    assert_eq!(
        args.iter().any(|a| a == "--skip-git-repo-check"),
        read_only
    );
    assert!(args.windows(2).any(|p| p == ["--sandbox", sandbox]));
    assert!(args.windows(2).any(|p| p == ["--model", "test-model"]));
    assert!(
        args.windows(2)
            .any(|p| p == ["-c", "model_reasoning_effort=\"high\""])
    );

    let schema = args.windows(2).find(|pair| pair[0] == "--output-schema");
    if let Some(prompt) = expected_prompt {
        assert_eq!(mode, prompt);
        fs::write(home.join("prompt-eof"), "").unwrap();
    } else if let Some(pair) = schema {
        assert_eq!(mode, "build\n한글");
        assert_eq!(
            fs::read_to_string(&pair[1]).unwrap(),
            r#"{"type":"object"}"#
        );
        for feature in ["apps", "memories", "multi_agent"] {
            assert!(args.windows(2).any(|p| p == ["--disable", feature]));
        }
    }
    if mode == "timeout" {
        std::thread::sleep(std::time::Duration::from_secs(30));
    }
    if matches!(mode.as_str(), "graceful" | "stubborn" | "drift-stubborn") {
        wait_for_signals(&home, mode != "graceful", mode == "drift-stubborn");
        return;
    }
    if mode == "not-started" {
        exit(125);
    }
    if mode == "auth" {
        eprintln!("Not logged in");
        exit(1);
    }
    if mode == "malformed" {
        println!("not json");
        return;
    }
    if matches!(mode.as_str(), "drift" | "drift-silent" | "drift-stdout") {
        fs::write(home.join("config.toml"), "# changed").unwrap();
        if mode == "drift-silent" {
            std::thread::sleep(std::time::Duration::from_secs(30));
        } else if mode == "drift-stdout" {
            // Keep stdout active before the first thread ID becomes available.
            for _ in 0..3000 {
                println!();
                std::io::stdout().flush().unwrap();
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        return;
    }
    if mode == "limit" {
        println!(r#"{{"type":"turn.failed","error":{{"message":"UsageLimitReached"}}}}"#);
        exit(1);
    }
    if mode == "background" {
        // Inherit both pipes. The adapter must reap this group even on normal exit.
        let _child = std::process::Command::new(env::current_exe().unwrap())
            .arg("--linger")
            .spawn()
            .unwrap();
    }
    if mode == "escaped" {
        // Leaves the worker's process group with both pipes: a group kill cannot reach it.
        let child = std::process::Command::new(env::current_exe().unwrap())
            .arg("--linger")
            .process_group(0)
            .spawn()
            .unwrap();
        fs::write(home.join("escaped"), child.id().to_string()).unwrap();
    }
    if mode == "verbose" {
        eprintln!("{}", "warning\n".repeat(32_768));
    }
    let thread = format!("019bd247-ad49-7000-a000-{:012x}", std::process::id());
    let late = matches!(mode.as_str(), "late-api" | "late-api-diagnostics");
    if late {
        println!(r#"{{"type":"thread.started","thread_id":"{thread}"}}"#);
        std::io::stdout().flush().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(350));
    }
    let mut delayed_log = None;
    if mode != "missing" {
        let dir = home.join("sessions").join(today());
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join(format!("rollout-2026-01-17T00-00-00-{thread}.jsonl"));
        let provider = if mode == "provider" {
            "other"
        } else {
            "openai"
        };
        let model = if mode == "model" {
            "unexpected"
        } else {
            "test-model"
        };
        let meta = format!(
            r#"{{"type":"session_meta","payload":{{"id":"{thread}","model_provider":"{provider}"}}}}"#
        );
        // A CLI that ran with more rights than its command line gave it.
        let sandbox = if mode == "wrote" {
            "workspace-write"
        } else {
            sandbox
        };
        let context = format!(
            r#"{{"type":"turn_context","payload":{{"model":"{model}","approval_policy":"never","sandbox_policy":{{"type":"{sandbox}"}},"effort":"high"}}}}"#
        );
        let count = r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":340,"cached_input_tokens":100,"output_tokens":25,"reasoning_output_tokens":8}},"rate_limits":{"primary":{"used_percent":45.5,"window_minutes":300,"resets_at":1900000000},"secondary":null}}}"#;
        let context = match mode.as_str() {
            "api" | "late-api" | "late-api-diagnostics" => {
                context.replace("\"payload\":{", "\"payload\":{\"auth_mode\":\"api\",")
            }
            "tier" => context.replace("\"payload\":{", "\"payload\":{\"service_tier\":\"fast\","),
            "partial" | "terminal" => {
                context.replace("\"payload\":{", "\"payload\":{\"auth_mode\":\"chatgpt\",")
            }
            _ => context,
        };
        let count = if mode == "partial" {
            r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":340,"cached_input_tokens":100,"output_tokens":25,"reasoning_output_tokens":null}},"rate_limits":{"primary":{"used_percent":10,"window_minutes":null},"secondary":{"used_percent":102,"window_minutes":10080}}}}"#
        } else {
            count
        };
        let mut events = if matches!(
            mode.as_str(),
            "limit-no-context" | "no-context" | "no-context-no-usage"
        ) {
            format!("{meta}\n")
        } else {
            format!("{meta}\n{context}\n")
        };
        if let Some(tier) = mode.strip_prefix("thread-") {
            let settings = match tier {
                "malformed" => "null".to_owned(),
                _ => format!(r#"{{"service_tier":"{tier}"}}"#),
            };
            events.push_str(&format!(
                r#"{{"type":"event_msg","payload":{{"type":"thread_settings_applied","thread_settings":{settings}}}}}"#
            ));
            events.push('\n');
        }
        if mode == "late-rollout" {
            fs::write(
                &log,
                format!("{events}{}", count.strip_suffix('}').unwrap()),
            )
            .unwrap();
            delayed_log = Some(fs::OpenOptions::new().append(true).open(log).unwrap());
        } else if mode == "limit-observed" || mode == "limit-no-context" {
            let full = count.replace("45.5", "100");
            fs::write(log, format!("{events}{full}\n")).unwrap();
        } else {
            fs::write(log, format!("{events}{count}\n")).unwrap();
        }
    }
    if late {
        // No more stdout. Diagnostics can keep the poll loop continuously ready.
        if mode == "late-api-diagnostics" {
            for _ in 0..3000 {
                eprintln!("still running");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        } else {
            std::thread::sleep(std::time::Duration::from_secs(30));
        }
        return;
    }
    println!(r#"{{"type":"thread.started","thread_id":"{thread}"}}"#);
    println!(r#"{{"type":"turn.started"}}"#);
    if mode == "live" {
        // Go on only once the caller has heard of this tool: never, if lines come at the end.
        println!(
            r#"{{"type":"item.started","item":{{"id":"item_0","type":"command_execution","command":"cargo test"}}}}"#
        );
        std::io::stdout().flush().unwrap();
        while !home.join("heard").exists() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    if matches!(mode.as_str(), "web-search" | "web-search-eof") {
        // Item shape of `codex exec --json`; the managed config disables this tool.
        let event = r#"{"type":"item.started","item":{"id":"item_0","type":"web_search","query":"example"}}"#;
        if mode == "web-search-eof" {
            print!("{event}");
            std::io::stdout().flush().unwrap();
            // Close just the stdout pipe, leaving the worker and stderr alive.
            let err = std::process::Command::new(env::current_exe().unwrap())
                .arg("--linger")
                .stdout(std::process::Stdio::null())
                .exec();
            panic!("could not linger: {err}");
        }
        println!("{event}");
    }
    if matches!(mode.as_str(), "limit-observed" | "limit-no-context") {
        println!(r#"{{"type":"turn.failed","error":{{"message":"UsageLimitReached"}}}}"#);
        exit(1);
    }
    if mode == "retry" || mode.starts_with("retry-") {
        println!(r#"{{"type":"error","message":"Reconnecting... stream disconnected"}}"#);
        match mode.as_str() {
            "retry" => eprintln!("earlier attempt: unauthorized"),
            "retry-auth" => eprintln!("unauthorized"),
            "retry-limit" => eprintln!("UsageLimitReached"),
            "retry-old-limit" => eprintln!("UsageLimitReached\nworker exited\n"),
            "retry-limit-then-auth" => eprintln!("UsageLimitReached\nunauthorized\n"),
            "retry-terminal" => {
                println!(r#"{{"type":"turn.failed","error":{{"message":"stream disconnected"}}}}"#);
                eprintln!("UsageLimitReached");
            }
            _ => eprintln!("worker exited"),
        }
        if mode != "retry" {
            exit(1);
        }
    }
    if mode == "terminal" {
        println!(r#"{{"type":"turn.failed","error":{{"message":"stream disconnected"}}}}"#);
    }
    if mode == "killed" {
        let own = std::process::id().to_string();
        let _ = std::process::Command::new("/bin/kill").args(["-9", &own]).status();
    }
    if mode == "killed-status" {
        exit(137);
    }
    if mode == "started-then-125" {
        exit(125);
    }
    if mode == "old-limit" || mode == "limit-then-auth" {
        eprintln!("UsageLimitReached");
        if mode == "limit-then-auth" {
            eprintln!("unauthorized\n");
        } else {
            eprintln!("worker exited\n");
        }
        exit(1);
    }
    if mode == "empty-text" {
        println!(r#"{{"type":"item.completed","item":{{"type":"agent_message","text":""}}}}"#);
    } else if schema.is_some() {
        println!(
            r#"{{"type":"item.completed","item":{{"type":"agent_message","text":"{{\"status\":\"done\"}}"}}}}"#
        );
    } else {
        println!(
            r#"{{"type":"item.completed","item":{{"type":"agent_message","text":"완료 · UsageLimitReached"}}}}"#
        );
    }
    if mode == "bad-usage" {
        println!(
            r#"{{"type":"turn.completed","usage":{{"input_tokens":1,"cached_input_tokens":2,"output_tokens":2}}}}"#
        );
    } else if mode == "failed-counts" {
        println!(
            r#"{{"type":"turn.completed","usage":{{"input_tokens":12,"cached_input_tokens":5,"output_tokens":2,"reasoning_output_tokens":1}}}}"#
        );
    } else if mode == "no-context-no-usage" {
        println!(r#"{{"type":"turn.completed"}}"#);
    } else if mode != "incomplete" {
        println!(
            r#"{{"type":"turn.completed","usage":{{"input_tokens":12,"cached_input_tokens":0,"output_tokens":2}}}}"#
        );
    }
    if let Some(log) = delayed_log {
        std::io::stdout().flush().unwrap();
        let err = std::process::Command::new(env::current_exe().unwrap())
            .arg("--finish-rollout")
            .stdout(log)
            .exec();
        panic!("could not finish the rollout: {err}");
    }
    if mode == "drift-after-completion" {
        std::io::stdout().flush().unwrap();
        fs::write(home.join("config.toml"), "# changed after completion").unwrap();
    }
    if mode == "duplicate-completion" {
        println!(r#"{{"type":"turn.completed"}}"#);
    }
    if mode == "timeout-after-completion" {
        std::io::stdout().flush().unwrap();
        std::thread::sleep(std::time::Duration::from_secs(30));
    }
    if matches!(mode.as_str(), "failed" | "failed-counts") {
        exit(1);
    }
}
