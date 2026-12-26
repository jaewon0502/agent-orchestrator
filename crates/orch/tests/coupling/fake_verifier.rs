//! A synthetic verifier, including the standalone login probe. Built with rustc.

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[path = "../../../orch-engine/tests/coupling_rollout.rs"]
mod rollout;

fn main() -> io::Result<()> {
    let argv: Vec<_> = env::args().skip(1).collect();
    if argv == ["login", "status"] {
        eprintln!("Logged in using ChatGPT");
        return Ok(());
    }
    assert!(
        argv == [
            "exec",
            "--json",
            "--strict-config",
            "--color",
            "never",
            "--sandbox",
            "read-only",
            "--model",
            "test-critic",
            "-c",
            r#"model_reasoning_effort="high""#,
            "--skip-git-repo-check",
            "--disable",
            "apps",
            "--disable",
            "memories",
            "-",
        ]
    );
    for name in [
        ".git",
        "AGENTS.md",
        "nested/AgEntS.md",
        ".codex",
        "shortcut",
    ] {
        assert!(Path::new(name).symlink_metadata().is_err());
    }
    assert_eq!(fs::read_to_string("notes.txt")?, "new notes\n");
    assert_eq!(
        fs::metadata("notes.txt")?.permissions().mode() & 0o777,
        0o444
    );

    let mut prompt = String::new();
    io::stdin().read_to_string(&mut prompt)?;
    for expected in [
        "from=goal",
        "from=diff",
        "from=check_summary",
        "│ +new notes",
        "passed",
    ] {
        assert!(prompt.contains(expected));
    }
    for hidden in [
        "test-critic",
        "hidden-attempt",
        "hidden-slug",
        "hidden-lineage",
    ] {
        assert!(!prompt.contains(hidden));
    }

    // NOT_STARTED stands for a deadline process that could not start this CLI.
    if prompt.contains("NOT_STARTED") {
        std::process::exit(125);
    }
    let home = PathBuf::from(env::var_os("CODEX_HOME").expect("temporary fixture"));
    let (mut log, thread) = rollout::start(&home, SystemTime::now())?;
    let model = if prompt.contains("DRIFT") {
        "other"
    } else {
        "test-critic"
    };
    // NO_CONTEXT stands for a rollout without turn_context. Nothing in the stream shows
    // it, so the adapter refuses the run only at the end, after reading turn.completed.
    if !prompt.contains("NO_CONTEXT") {
        writeln!(
            log,
            r#"{{"type":"turn_context","payload":{{"model":"{model}","approval_policy":"never","sandbox_policy":{{"type":"read-only"}},"effort":"high","auth_mode":"chatgpt"}}}}"#
        )?;
    }
    let report = if prompt.contains("FAIL_CASE") {
        r#"{"verdict":"FAIL","findings":[{"text":"Missing edge case","path":"notes.txt","severity":"high"}],"repro_tests":["assert False"]}"#
    } else if prompt.contains("INVALID") {
        r#"{"verdict":"PASS","findings":[{"text":"Blocking issue","severity":"high"}],"repro_tests":[]}"#
    } else {
        r#"{"verdict":"PASS","findings":[],"repro_tests":[]}"#
    };
    let text = report.replace('"', "\\\"");
    println!(r#"{{"type":"thread.started","thread_id":"{thread}"}}"#);
    println!(r#"{{"type":"turn.started"}}"#);
    // SLOW stands for a review long enough to be seen running.
    if prompt.contains("SLOW") {
        std::thread::sleep(Duration::from_millis(500));
    }
    // SILENT stands for a CLI that started its turn and failed without an answer.
    if prompt.contains("SILENT") {
        std::process::exit(1);
    }
    println!(r#"{{"type":"item.completed","item":{{"type":"agent_message","text":"{text}"}}}}"#);
    // The CLI's totals are inclusive: 120 input tokens, 20 of them cached, and 30 output
    // tokens, 5 of them reasoning. NO_USAGE stands for a CLI that reports none. MAX_USAGE
    // and HUGE_USAGE report the largest input the ledger's i64 columns hold and one past it.
    let input = if prompt.contains("HUGE_USAGE") {
        Some(1_u64 << 63)
    } else if prompt.contains("MAX_USAGE") {
        Some((1_u64 << 63) - 1)
    } else {
        None
    };
    if prompt.contains("NO_USAGE") {
        println!(r#"{{"type":"turn.completed"}}"#);
    } else if let Some(input) = input {
        println!(
            r#"{{"type":"turn.completed","usage":{{"input_tokens":{input},"cached_input_tokens":0,"output_tokens":30,"reasoning_output_tokens":5}}}}"#
        );
    } else {
        println!(
            r#"{{"type":"turn.completed","usage":{{"input_tokens":120,"cached_input_tokens":20,"output_tokens":30,"reasoning_output_tokens":5}}}}"#
        );
    }
    Ok(())
}
