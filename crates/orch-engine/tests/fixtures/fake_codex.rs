//! Standalone synthetic worker for the manager and the Codex adapter. Compile with rustc.

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process;

const USAGE: &str = r#"{"input_tokens":340,"cached_input_tokens":100,"output_tokens":25,"reasoning_output_tokens":8}"#;

fn write_rollout(thread: &str) -> io::Result<()> {
    let home = PathBuf::from(env::var_os("CODEX_HOME").expect("temporary fixture home"));
    let dir = home.join("sessions/2026/01/17");
    fs::create_dir_all(&dir)?;
    let mut log =
        fs::File::create_new(dir.join(format!("rollout-2026-01-17T00-00-00-{thread}.jsonl")))?;
    writeln!(
        log,
        r#"{{"type":"session_meta","payload":{{"id":"{thread}","model_provider":"openai"}}}}"#
    )?;
    let context = r#"{"type":"turn_context","payload":{"model":"test-model","approval_policy":"never","sandbox_policy":{"type":"workspace-write"},"effort":"high","auth_mode":"chatgpt"}}"#;
    writeln!(log, "{context}")?;
    writeln!(
        log,
        r#"{{"type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{USAGE}}}}}}}"#
    )
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args == ["login", "status"] {
        eprintln!("Logged in using ChatGPT");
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
    let report = if prompt.contains("FAKE_BLOCK") {
        fs::write("notes.txt", "blocked\n")?;
        r#"{"status":"blocked","blocked_reason":"missing_env","claims":{"done":"started notes","remaining":"finish notes","caution":"","ruled_out":[]}}"#
    } else {
        if !prompt.contains("FAKE_NO_CHANGE") {
            fs::write("notes.txt", "done\n")?;
        }
        r#"{"status":"done","claims":{"done":"reviewed notes","remaining":"","caution":"","ruled_out":[]}}"#
    };

    let thread = format!("019bd247-ad49-7000-a000-{:012x}", process::id());
    write_rollout(&thread)?;
    println!(r#"{{"type":"thread.started","thread_id":"{thread}"}}"#);
    println!(r#"{{"type":"turn.started"}}"#);
    // The CLI reports the final JSON object as a string in the message.
    let text = report.replace('"', "\\\"");
    println!(r#"{{"type":"item.completed","item":{{"type":"agent_message","text":"{text}"}}}}"#);
    println!(r#"{{"type":"turn.completed","usage":{USAGE}}}"#);
    Ok(())
}
