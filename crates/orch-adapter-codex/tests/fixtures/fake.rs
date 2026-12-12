//! Standalone synthetic CLI compiled by tests/process.rs. No network, login or CLI dependency.
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::exit;

fn main() {
    let args: Vec<_> = env::args().skip(1).collect();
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
        if let Ok(change) = fs::read_to_string(home.join("probe-change")) {
            match change.as_str() {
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
                "change-after-output" => {
                    println!("Logged in using ChatGPT");
                    std::io::stdout().flush().unwrap();
                    fs::write(home.join("config.toml"), "# changed after output").unwrap();
                    return;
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

    if home.join("probe-change").exists() {
        fs::write(home.join("worker-ran"), "").unwrap();
    }
    let mut mode = String::new();
    std::io::stdin().read_to_string(&mut mode).unwrap();
    let sandbox = if mode == "judge" {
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
        mode == "judge"
    );
    assert!(args.windows(2).any(|p| p == ["--sandbox", sandbox]));
    assert!(args.windows(2).any(|p| p == ["--model", "test-model"]));
    assert!(
        args.windows(2)
            .any(|p| p == ["-c", "model_reasoning_effort=\"high\""])
    );

    if mode == "timeout" {
        std::thread::sleep(std::time::Duration::from_secs(30));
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
    if mode != "missing" {
        let dir = home.join("sessions/2026/01/17");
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
        let context = format!(
            r#"{{"type":"turn_context","payload":{{"model":"{model}","approval_policy":"never","sandbox_policy":{{"type":"{sandbox}"}},"effort":"high"}}}}"#
        );
        let count = r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":340,"cached_input_tokens":100,"output_tokens":25,"reasoning_output_tokens":8}},"rate_limits":{"primary":{"used_percent":45.5,"window_minutes":300,"resets_at":1900000000},"secondary":null}}}"#;
        let context = match mode.as_str() {
            "api" | "late-api" | "late-api-diagnostics" => {
                context.replace("\"payload\":{", "\"payload\":{\"auth_mode\":\"api\",")
            }
            "tier" => context.replace("\"payload\":{", "\"payload\":{\"service_tier\":\"fast\","),
            "partial" => {
                context.replace("\"payload\":{", "\"payload\":{\"auth_mode\":\"chatgpt\",")
            }
            _ => context,
        };
        let count = if mode == "partial" {
            r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":340,"cached_input_tokens":100,"output_tokens":25,"reasoning_output_tokens":null}},"rate_limits":{"primary":{"used_percent":10,"window_minutes":null},"secondary":{"used_percent":102,"window_minutes":10080}}}}"#
        } else {
            count
        };
        let mut events = if mode == "limit-no-context" {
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
        if mode == "limit-observed" || mode == "limit-no-context" {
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
    println!(
        r#"{{"type":"item.completed","item":{{"type":"agent_message","text":"완료 · UsageLimitReached"}}}}"#
    );
    if mode != "incomplete" {
        println!(
            r#"{{"type":"turn.completed","usage":{{"input_tokens":12,"cached_input_tokens":0,"output_tokens":2}}}}"#
        );
    }
    if mode == "failed" {
        exit(1);
    }
}
