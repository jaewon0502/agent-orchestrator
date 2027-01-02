//! A turn's own deadline (DESIGN.md §2.1, §7.3): the hidden subcommand of the real orch binary
//! between a manager and a CLI, with shell scripts for the CLI.
#![cfg(unix)]

use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use orch_engine::manager::turn::deadline;
use serde_json::Value;

/// The installation's folders of attempt A1, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("orch-deadline-{name}-{}", std::process::id()));
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root.join("worktrees/A1"))
            .unwrap();
        Self(root)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A `/bin/sh` script in the place of A1's CLI, its wrapper leading a group of its own.
fn turn(root: &Path, limit_ms: u64, grace_ms: u64, script: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_orch"));
    cmd.arg(deadline::COMMAND)
        .args([limit_ms, grace_ms, grace_ms].map(|ms| ms.to_string()))
        .arg(std::process::id().to_string())
        .arg(root.join("attempts/A1"))
        .args(["/bin/sh", "-c", script])
        .current_dir(root.join("worktrees/A1"))
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    cmd
}

fn until<T>(what: &str, mut found: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = found() {
            return value;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "waited for {what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn report(root: &Path) -> Option<Value> {
    let text = std::fs::read(root.join("attempts/A1/selfdeadline.json")).ok()?;
    Some(serde_json::from_slice(&text).unwrap())
}

fn marked(root: &Path, name: &str) {
    until(name, || root.join(name).exists().then_some(()));
}

fn signal(pid: i32, signal: i32) -> bool {
    // SAFETY: a plain signal to a process or a group that this test started.
    unsafe { libc::kill(pid, signal) == 0 }
}

fn pid(child: &Child) -> i32 {
    i32::try_from(child.id()).unwrap()
}

#[test]
fn a_turn_under_a_living_manager_reads_as_the_cli_alone() {
    let root = Scratch::new("plain");
    let mut child = turn(
        &root.0,
        60_000,
        60_000,
        "read line; echo \"got $line in $PWD\"; echo trouble >&2; exit 7",
    )
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    let running = until("the report", || report(&root.0));
    assert_eq!(running["version"], 2);
    assert_eq!(running["reason"], "running");
    assert_eq!(running["wrapper_pid"], child.id());
    assert_ne!(running["child_pid"], child.id());
    for (path, mode) in [
        ("attempts", 0o700),
        ("attempts/A1", 0o700),
        ("attempts/A1/selfdeadline.json", 0o600),
    ] {
        let found = root.0.join(path).metadata().unwrap().permissions().mode();
        assert_eq!(found & 0o777, mode, "{path}");
    }
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"the prompt\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let said = String::from_utf8(out.stdout).unwrap();
    assert!(said.starts_with("got the prompt in "), "{said}");
    assert!(said.trim_end().ends_with("worktrees/A1"), "{said}");
    assert_eq!(out.stderr, b"trouble\n");
    assert_eq!(out.status.code(), Some(7));
    // The manager saw this end: nothing is left to tell it.
    assert!(!root.0.join("attempts/A1").exists());
}

#[test]
fn the_managers_stop_reaches_the_cli() {
    let root = Scratch::new("stop");
    let ready = root.0.join("ready");
    let script = format!(
        "trap 'exit 3' INT; : > '{}'; while :; do sleep 0.05; done",
        ready.display()
    );
    // The first step of a stop goes to the leader alone, which is the wrapper.
    let mut child = turn(&root.0, 60_000, 60_000, &script).spawn().unwrap();
    marked(&root.0, "ready");
    // The shell of macOS loses a signal that comes just as it starts the next `sleep`, so one
    // that ends nothing within a second is sent again.
    let ended = until("the end of the turn", || {
        assert!(signal(pid(&child), libc::SIGINT));
        (0..100).find_map(|_| {
            std::thread::sleep(Duration::from_millis(10));
            child.try_wait().unwrap()
        })
    });
    assert_eq!(ended.code(), Some(3));

    // An end by a signal is that signal for the manager too.
    let mut child = turn(&root.0, 60_000, 60_000, "sleep 60").spawn().unwrap();
    until("the report", || report(&root.0));
    assert!(signal(-pid(&child), libc::SIGTERM));
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
}

#[test]
fn a_turn_ends_at_its_own_deadline() {
    let root = Scratch::new("late");
    let mut child = turn(&root.0, 300, 60_000, "exec sleep 60").spawn().unwrap();
    // The end takes the whole group with it, this process included.
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    let ended = report(&root.0).unwrap();
    assert_eq!(ended["reason"], "deadline");
    assert_eq!(ended["signal"], libc::SIGINT);
    assert_eq!(ended["child_exit"], Value::Null);
}

#[test]
fn a_turn_does_not_outlive_its_manager() {
    const MANAGER: &str = "ORCH_DEADLINE_TEST_MANAGER";
    // Run again as the manager: start the turn and die at once.
    if let Some(root) = std::env::var_os(MANAGER).map(PathBuf::from) {
        // It ignores what a CLI should end on, and so does what it started.
        let script = format!(
            "trap '' INT TERM; sleep 600 & : > '{}'; while :; do sleep 1; done",
            root.join("ready").display()
        );
        let child = turn(&root, 600_000, 300, &script)
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        marked(&root, "ready");
        std::fs::write(root.join("group"), child.id().to_string()).unwrap();
        std::process::exit(0);
    }
    let root = Scratch::new("orphan");
    let manager = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_turn_does_not_outlive_its_manager"])
        .env(MANAGER, &root.0)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(manager.success());
    let group: i32 = std::fs::read_to_string(root.0.join("group"))
        .unwrap()
        .parse()
        .unwrap();
    until("the end of the group", || {
        (!signal(-group, 0)).then_some(())
    });
    // The next manager puts this into the reason of the attempt it recovers.
    let ended = report(&root.0).unwrap();
    assert_eq!(ended["version"], 2);
    assert_eq!(ended["reason"], "parent_gone");
    assert_eq!(ended["wrapper_pid"], group);
    assert_eq!(ended["child_exit"], Value::Null);
}

#[test]
fn a_cli_that_does_not_start_is_not_taken_for_a_task_failure() {
    let root = Scratch::new("missing");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_orch"));
    cmd.arg(deadline::COMMAND)
        .args(["1000", "1000", "1000"])
        .arg(std::process::id().to_string())
        .args(["", "/nonexistent/cli"])
        .current_dir(&root.0)
        .process_group(0);
    // Every adapter reads this status as a CLI that never ran.
    assert_eq!(cmd.status().unwrap().code(), Some(125));
}
