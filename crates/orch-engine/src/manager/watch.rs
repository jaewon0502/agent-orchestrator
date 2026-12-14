//! Manager heartbeat watchdog (manager/watch.py, §2.1). Process inspection, signal
//! requests and both clocks are injected. This module never signals the host itself.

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

#[must_use]
pub fn is_our_manager(pid: i32, uid: i64, row: &ProcRow) -> bool {
    if pid <= 1 || row.pid != i64::from(pid) || row.uid != uid {
        return false;
    }
    let mut has_rust_subcmd = false;
    let mut has_resident_flag = false;
    for arg in py_split(&row.args) {
        if arg == MANAGER_MARK {
            return true;
        }
        if arg == "__manager" {
            has_rust_subcmd = true;
        } else if arg == "--resident-local" {
            has_resident_flag = true;
        }
    }
    has_rust_subcmd && has_resident_flag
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
        let row = |args: &str| ProcRow {
            pid: 42,
            ppid: 1,
            pgid: 42,
            uid: 501,
            tty: None,
            comm: "orch".into(),
            args: args.into(),
            tpgid: None,
        };
        assert!(is_our_manager(42, 501, &row("python3 -m orch.manager")));
        assert!(is_our_manager(
            42,
            501,
            &row("/usr/local/bin/orch __manager --resident-local R1 /usr/bin/python3")
        ));
        assert!(!is_our_manager(42, 501, &row("orch status")));
        assert!(!is_our_manager(42, 501, &row("orch __manager --other")));
        assert!(!is_our_manager(
            42,
            502,
            &row("orch __manager --resident-local")
        ));
    }
}
