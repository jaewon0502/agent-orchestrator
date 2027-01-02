//! Standalone synthetic worker for the manager and the Codex adapter. Compile with rustc.

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::time::SystemTime;

#[path = "../coupling_rollout.rs"]
mod rollout;

const USAGE: &str = r#"{"input_tokens":340,"cached_input_tokens":100,"output_tokens":25,"reasoning_output_tokens":8}"#;

// Without turn_context the adapter refuses the turn only after reading turn.completed.
fn write_rollout(context: bool, sandbox: &str) -> io::Result<String> {
    let home = PathBuf::from(env::var_os("CODEX_HOME").expect("temporary fixture home"));
    let (mut log, thread) = rollout::start(&home, SystemTime::now())?;
    if context {
        let context = format!(
            r#"{{"type":"turn_context","payload":{{"model":"test-model","approval_policy":"never","sandbox_policy":{{"type":"{sandbox}"}},"effort":"high","auth_mode":"chatgpt"}}}}"#
        );
        writeln!(log, "{context}")?;
    }
    writeln!(
        log,
        r#"{{"type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{USAGE}}}}}}}"#
    )?;
    Ok(thread)
}

/// The turn that `ran` these commands, each with its exit code, and ended with `report`.
fn tell(thread: &str, ran: &[(&str, i32)], report: &str) {
    println!(r#"{{"type":"thread.started","thread_id":"{thread}"}}"#);
    println!(r#"{{"type":"turn.started"}}"#);
    for (n, (command, code)) in ran.iter().enumerate() {
        let item = format!(r#""id":"item_{n}","type":"command_execution","command":{command:?}"#);
        println!(r#"{{"type":"item.started","item":{{{item},"status":"in_progress"}}}}"#);
        let status = if *code == 0 { "completed" } else { "failed" };
        println!(
            r#"{{"type":"item.completed","item":{{{item},"status":"{status}","exit_code":{code}}}}}"#
        );
    }
    // The CLI reports the final JSON object as a string in the message.
    let text = report.replace('"', "\\\"");
    println!(r#"{{"type":"item.completed","item":{{"type":"agent_message","text":"{text}"}}}}"#);
    println!(r#"{{"type":"turn.completed","usage":{USAGE}}}"#);
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args == ["login", "status"] {
        let home = PathBuf::from(env::var_os("CODEX_HOME").expect("temporary fixture home"));
        if home.join("logged-out").exists() {
            eprintln!("Not logged in");
            process::exit(1);
        }
        eprintln!("Logged in using ChatGPT");
        return Ok(());
    }

    // A planning call is read-only and answers the schema it was given, here with the schema.
    if let Some(at) = args.iter().position(|a| a == "--output-schema") {
        assert!(args.windows(2).any(|w| w == ["--sandbox", "read-only"]));
        let mut prompt = String::new();
        io::stdin().read_to_string(&mut prompt)?;
        assert_eq!(prompt, "Plan the goal");
        let schema = fs::read_to_string(&args[at + 1])?;
        tell(&write_rollout(true, "read-only")?, &[], &schema);
        return Ok(());
    }

    assert!(
        args == [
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
            r#"model_reasoning_effort="high""#,
            "--disable",
            "apps",
            "--disable",
            "memories",
            "-",
        ]
    );
    assert!(Path::new(".git").exists());
    assert!(!Path::new("AGENTS.md").exists());
    let mut prompt = String::new();
    io::stdin().read_to_string(&mut prompt)?;
    for expected in ["Task card C00001", r#""status":"done""#, "notes.txt"] {
        assert!(prompt.contains(expected));
    }

    if prompt.contains("FAKE_LOGIN_REQUIRED") {
        eprintln!("Not logged in");
        process::exit(1);
    }
    if prompt.contains("FAKE_LOOP") {
        // The same failing command again and again: only a rule of the watch ends this turn.
        fs::write("notes.txt", "draft\n")?;
        let thread = write_rollout(true, "workspace-write")?;
        println!(r#"{{"type":"thread.started","thread_id":"{thread}"}}"#);
        println!(r#"{{"type":"turn.started"}}"#);
        for n in 1..500 {
            let item = format!(r#""id":"item_{n}","type":"command_execution","command":"make""#);
            println!(r#"{{"type":"item.started","item":{{{item},"status":"in_progress"}}}}"#);
            println!(
                r#"{{"type":"item.completed","item":{{{item},"status":"failed","exit_code":2,"aggregated_output":"failed in {n} s"}}}}"#
            );
            io::stdout().flush()?;
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    let mut ran = Vec::new();
    if prompt.contains("FAKE_CHECK") {
        let command = prompt.lines().find(|l| l.contains(" __check "));
        let command = command.expect("the check of the worker");
        // The shell of a Codex worker has no TMPDIR, and its sandbox closes the folder that the
        // system then names. A missing one stands in for that here.
        let check = || {
            process::Command::new("/bin/sh")
                .args(["-c", command])
                .env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .env("TMPDIR", "/missing")
                .output()
        };
        fs::write("other.txt", "not mine\n")?;
        let found = check()?;
        assert_eq!(found.status.code(), Some(1), "{found:?}");
        assert_eq!(found.stdout, b"outside_owns other.txt\n");
        fs::remove_file("other.txt")?;
        assert!(check()?.status.success());
        ran = vec![(command, 1), (command, 0)];
    }
    let report = if prompt.contains("FAKE_BLOCK") {
        fs::write("notes.txt", "blocked\n")?;
        r#"{"status":"blocked","blocked_reason":"missing_env","claims":{"done":"started notes","remaining":"finish notes","caution":"","ruled_out":[]}}"#
    } else {
        if !prompt.contains("FAKE_NO_CHANGE") {
            fs::write("notes.txt", "done\n")?;
        }
        r#"{"status":"done","claims":{"done":"reviewed notes","remaining":"","caution":"","ruled_out":[]}}"#
    };

    let context = !prompt.contains("FAKE_NO_CONTEXT");
    tell(&write_rollout(context, "workspace-write")?, &ran, report);
    Ok(())
}
