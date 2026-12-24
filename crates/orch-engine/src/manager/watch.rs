//! Manager heartbeat watchdog (manager/watch.py, §2.1). Process inspection, signal
//! requests and both clocks are injected. This module never signals the host itself.
//!
//! Planned differences from the reference ([`is_our_manager`], departures GA-1 to GA-3 in
//! `tests/watch_parity.rs`):
//!
//! - The reference took any process of the user with the word `orch.manager` in its command
//!   line for the manager. Here only the launch forms count: an interpreter (`argv[0]` and
//!   the kernel short name), its options, then `-m orch.manager` and nothing more; or the
//!   Rust resident `orch __manager --resident-local REPO PYTHON`. A process that reused a
//!   stale lock's pid and only mentions the manager gets no signal.
//! - `ps` joins the arguments with spaces, so a launch whose path holds white space cannot be
//!   read back. It does not count and is never signalled (PORTING.md open question 5).

use std::fs::{Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use super::ports::Clock;
use crate::peercheck::ProcRow;
use crate::pystr::{decimal_value, py_split};
use crate::state::StatePaths;

pub const STALE_S: f64 = 180.0;
pub const GRACE_S: f64 = 15.0;
pub const MANAGER_MARK: &str = "orch.manager";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub kill: bool,
    pub pid: Option<i32>,
    pub reason: String,
}

/// A fresh lock wins over an earlier run's heartbeat during startup recovery.
#[must_use]
pub fn decide(
    now: f64,
    heartbeat_at: Option<f64>,
    started_at: Option<f64>,
    pid: Option<i32>,
    is_manager: bool,
    stale_s: f64,
) -> Decision {
    let last = heartbeat_at.into_iter().chain(started_at).reduce(f64::max);
    let (kill, reason) = if pid.is_none() || !is_manager {
        (false, "no live manager".into())
    } else if let Some(last) = last {
        let age = now - last;
        if age <= stale_s {
            (false, format!("heartbeat {age:.0}s old"))
        } else {
            (
                true,
                format!("heartbeat {age:.0}s old (limit {stale_s:.0}s)"),
            )
        }
    } else {
        (false, "no heartbeat yet".into())
    };
    Decision { kill, pid, reason }
}

// Bound the read even on a malformed file. TextIOWrapper reads 64 characters,
// with replacement for invalid UTF-8 and CRLF counted as a single newline.
fn read_state(path: &Path) -> Option<(Metadata, String)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut buf = Vec::new();
    file.take(64 * 4).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf)
        .replace("\r\n", "\n")
        .chars()
        .take(64)
        .collect();
    Some((meta, text))
}

fn mtime(sec: i64, nsec: i64) -> f64 {
    sec as f64 + nsec as f64 / 1e9
}

// Python accepts decimal digits in other scripts and a single underscore between digits.
fn number<T: std::str::FromStr>(text: &str) -> Option<T> {
    if text.is_ascii() && !text.contains('_') {
        return text.parse().ok();
    }
    let mut normalized = String::with_capacity(text.len());
    let mut after_separator = false;
    for c in text.chars() {
        if let Some(digit) = decimal_value(c) {
            normalized.push(char::from_digit(digit, 10)?);
            after_separator = false;
        } else if after_separator {
            return None;
        } else if c == '_' && normalized.ends_with(|c: char| c.is_ascii_digit()) {
            after_separator = true;
        } else {
            normalized.push(c);
        }
    }
    if after_separator {
        None
    } else {
        normalized.parse().ok()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Lock {
    pid: Option<i32>,
    dev: u64,
    ino: u64,
    sec: i64,
    nsec: i64,
}

impl Lock {
    fn read(path: &Path) -> Option<Self> {
        let (meta, text) = read_state(path)?;
        // Only positive, single-process Unix pids. Never target init.
        let pid = py_split(&text)
            .next()
            .and_then(number)
            .filter(|&pid| pid > 1);
        Some(Self {
            pid,
            dev: meta.dev(),
            ino: meta.ino(),
            sec: meta.mtime(),
            nsec: meta.mtime_nsec(),
        })
    }

    fn started(self) -> f64 {
        mtime(self.sec, self.nsec)
    }
}

#[must_use]
pub fn read_lock(path: &Path) -> (Option<i32>, Option<f64>) {
    Lock::read(path).map_or((None, None), |lock| (lock.pid, Some(lock.started())))
}

/// Use the file's own timestamp when a concurrent heartbeat write is incomplete.
#[must_use]
pub fn read_heartbeat(path: &Path) -> Option<f64> {
    let (meta, text) = read_state(path)?;
    let written = py_split(&text)
        .nth(1)
        .and_then(number::<f64>)
        .filter(|t| t.is_finite());
    Some(written.unwrap_or_else(|| mtime(meta.mtime(), meta.mtime_nsec())))
}

/// The Rust executable (`crates/orch`), as the last part of `argv[0]` and as the kernel's
/// short name for it.
const ORCH_EXE: &str = "orch";

/// `row` is `pid`'s, of `uid`, and runs a manager launch form exactly:
/// `PYTHON -m orch.manager` or `orch __manager --resident-local REPO PYTHON`. A reused pid
/// whose command line only mentions the manager does not count. `ps` joins the arguments
/// with spaces, so a launch whose path holds white space cannot be read back and does not
/// count either: nothing is signalled. The reference took any word `orch.manager`
/// (module docs).
#[must_use]
pub fn is_our_manager(pid: i32, uid: i64, row: &ProcRow) -> bool {
    if pid <= 1 || row.pid != i64::from(pid) || row.uid != uid {
        return false;
    }
    let argv: Vec<&str> = py_split(&row.args).collect();
    python_manager(&row.comm, &argv) || rust_manager(&row.comm, &argv)
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// `orch.launchd` starts `[python, "-m", "orch.manager"]`, and the module reads no
/// arguments. Interpreter options may come before `-m`. Both `argv[0]` and the kernel's
/// short name must name an interpreter, but they need not be the same name: macOS follows
/// links (`python3.14` for a virtual environment's `python`).
fn python_manager(comm: &str, argv: &[&str]) -> bool {
    let Some((exe, mut rest)) = argv.split_first() else {
        return false;
    };
    if !is_python(comm) || !is_python(file_name(exe)) {
        return false;
    }
    loop {
        rest = match rest {
            ["-m", module] => return *module == MANAGER_MARK,
            ["-X" | "-W", _value, tail @ ..] => tail,
            [option, tail @ ..] if python_option(option) => tail,
            _ => return false,
        };
    }
}

/// `python`, `python3`, `python3.14`, `python3.14t`, or `Python`, the name a macOS framework
/// build runs under.
fn is_python(name: &str) -> bool {
    name == "Python"
        || name.strip_prefix("python").is_some_and(|version| {
            let version = version.strip_suffix('t').unwrap_or(version);
            version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        })
}

/// Interpreter options that take no value.
const PYTHON_FLAGS: &[u8] = b"bBdEiIOPqRsSuv";

/// One word of options: `-X opt` or `-W arg` written together, or flags without a value
/// (`-I`, `-IB`). Anything else, `-c` and `--` included, is not the launch form.
fn python_option(word: &str) -> bool {
    match word.strip_prefix('-') {
        Some(option) if option.len() > 1 && option.starts_with(['X', 'W']) => true,
        Some(flags) => !flags.is_empty() && flags.bytes().all(|b| PYTHON_FLAGS.contains(&b)),
        None => false,
    }
}

/// The one resident form `orch` runs (`crates/orch/src/main.rs`): exactly a repository and
/// an absolute interpreter path after `__manager --resident-local`. Split words are never
/// empty. The binary under another file name does not count (macOS names a process after a
/// link's target).
fn rust_manager(comm: &str, argv: &[&str]) -> bool {
    matches!(argv, [exe, "__manager", "--resident-local", _repo, python]
        if comm == ORCH_EXE && file_name(exe) == ORCH_EXE && Path::new(python).is_absolute())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Term,
    Kill,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    Gone,
    Terminated,
    Killed,
    /// The original lock, manager identity or stale condition no longer holds.
    Changed,
}

pub trait Runtime: Clock {
    fn uid(&self) -> i64;
    /// A fresh live row. Return None if the process is gone or cannot be verified.
    fn process(&mut self, pid: i32) -> Option<ProcRow>;
    /// False if the process disappeared before delivery.
    fn signal(&mut self, pid: i32, signal: Signal) -> io::Result<bool>;
    fn monotonic(&self) -> f64;
    fn sleep(&mut self, seconds: f64);
}

/// How long a manager that looks stuck has to show that it is not.
pub const WAKE_S: f64 = 5.0;

/// Check once. Revalidate the manager and lock immediately before each request
/// so a replacement manager or a resumed heartbeat cancels escalation.
pub fn watch_once(
    paths: &StatePaths,
    runtime: &mut impl Runtime,
    grace_s: f64,
) -> io::Result<(Decision, Option<Stop>)> {
    let lock = Lock::read(&paths.manager_lock());
    let pid = lock.and_then(|l| l.pid);
    let ours = pid.is_some_and(|p| {
        runtime
            .process(p)
            .is_some_and(|r| is_our_manager(p, runtime.uid(), &r))
    });
    let decision = decide(
        runtime.now(),
        read_heartbeat(&paths.heartbeat()),
        lock.map(Lock::started),
        pid,
        ours,
        STALE_S,
    );
    let (Some(pid), Some(lock), true) = (pid, lock, decision.kill) else {
        return Ok((decision, None));
    };
    // Right after the machine woke the heartbeat is as old as the sleep was. A manager that
    // works writes it again before the first signal, which looks once more.
    runtime.sleep(WAKE_S);
    let stopped = stop_manager(paths, runtime, grace_s, pid, lock)?;
    Ok((decision, Some(stopped)))
}

fn stop_manager(
    paths: &StatePaths,
    runtime: &mut impl Runtime,
    grace_s: f64,
    pid: i32,
    lock: Lock,
) -> io::Result<Stop> {
    let mut deadline = None;
    loop {
        let (next, gone) = match deadline {
            None => (Signal::Term, Stop::Gone),
            Some(_) => (Signal::Kill, Stop::Terminated),
        };
        let Some(row) = runtime.process(pid) else {
            return Ok(gone);
        };
        if !is_our_manager(pid, runtime.uid(), &row) {
            return Ok(Stop::Changed);
        }
        if deadline.is_some_and(|end| runtime.monotonic() < end) {
            runtime.sleep(0.2);
            continue;
        }
        let hb = read_heartbeat(&paths.heartbeat());
        if Lock::read(&paths.manager_lock()) != Some(lock)
            || !decide(
                runtime.now(),
                hb,
                Some(lock.started()),
                Some(pid),
                true,
                STALE_S,
            )
            .kill
        {
            return Ok(Stop::Changed);
        }
        if !runtime.signal(pid, next)? {
            return Ok(gone);
        }
        if next == Signal::Kill {
            return Ok(Stop::Killed);
        }
        deadline = Some(runtime.monotonic() + grace_s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_our_manager_matches_python_and_rust_resident_invocations() {
        let row = |comm: &str, args: &str| ProcRow {
            pid: 42,
            ppid: 1,
            pgid: 42,
            uid: 501,
            tty: None,
            comm: comm.into(),
            args: args.into(),
            tpgid: None,
        };
        let python = row("python3", "python3 -m orch.manager");
        let resident = row(
            "orch",
            "/usr/local/bin/orch __manager --resident-local R1 /usr/bin/python3",
        );
        for manager in [&python, &resident] {
            assert!(is_our_manager(42, 501, manager), "{manager:?}");
            assert!(!is_our_manager(42, 502, manager), "{manager:?}");
            assert!(!is_our_manager(7, 501, manager), "{manager:?}");
        }
        assert!(!is_our_manager(
            42,
            501,
            &row("bash", "python3 -m orch.manager")
        ));
        assert!(!is_our_manager(42, 501, &row("orch", "orch status")));
        assert!(!is_our_manager(
            42,
            501,
            &row("orch", "orch __manager --other")
        ));
    }
}
