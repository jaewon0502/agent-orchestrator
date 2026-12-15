//! A synthetic verifier, including the standalone login probe. Built with rustc.

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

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

    let home = PathBuf::from(env::var_os("CODEX_HOME").expect("temporary fixture"));
    let (mut log, thread) = rollout::start(&home, SystemTime::now())?;
    let model = if prompt.contains("DRIFT") {
        "other"
    } else {
        "test-critic"
    };
    writeln!(
        log,
        r#"{{"type":"turn_context","payload":{{"model":"{model}","approval_policy":"never","sandbox_policy":{{"type":"read-only"}},"effort":"high","auth_mode":"chatgpt"}}}}"#
    )?;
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
    println!(r#"{{"type":"item.completed","item":{{"type":"agent_message","text":"{text}"}}}}"#);
    println!(r#"{{"type":"turn.completed"}}"#);
    Ok(())
}
