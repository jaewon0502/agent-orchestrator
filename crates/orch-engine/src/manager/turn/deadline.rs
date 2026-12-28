//! A turn's own deadline (DESIGN.md §2.1, §7.3). The manager keeps the time limit of each
//! turn, but a manager that crashed or hangs keeps nothing. So a small process of the orch
//! binary stands between the two: it leads the CLI's process group, hands on the signals the
//! manager sends it and ends the group by itself when its later deadline passes or the
//! manager is gone. It touches neither the prompt nor the output.

use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, PipeReader, Read, Write};
use std::os::fd::{AsRawFd, IntoRawFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::gitops::check_attempt_id;
use crate::manager::self_check;

/// The hidden subcommand of the orch binary that calls [`run`].
pub const COMMAND: &str = "__worker";

/// SIGINT to the CLI, SIGTERM to its group: the waits after each, as everywhere (§7.3).
const GRACES: [Duration; 2] = [Duration::from_secs(30), Duration::from_secs(10)];
/// The manager stops a late turn first, and both graces fit in here.
const MARGIN: Duration = Duration::from_secs(120);
/// How often the manager is looked for.
const TICK: Duration = Duration::from_secs(1);
/// The status of a turn whose CLI did not start, as `env` and `docker` end when they fail
/// themselves: nothing ran, so nothing says that the CLI, its login or the task is at fault.
pub(super) const NOT_STARTED: u8 = 125;

/// The file that says what became of a turn, and how one ended that no manager ended.
const REPORT: &str = "selfdeadline.json";
const DEADLINE: &str = "deadline";
const PARENT_GONE: &str = "parent_gone";

static ORCH: OnceLock<PathBuf> = OnceLock::new();

/// Start every later turn of this process under `orch`, the orch binary.
pub fn install(orch: PathBuf) {
    let _ = ORCH.set(orch);
}

/// The binary of [`install`].
pub(in crate::manager) fn orch() -> Option<&'static Path> {
    ORCH.get().map(PathBuf::as_path)
}

/// The same turn, `left` before the manager ends it, under its own deadline. Without
/// [`install`] it stays as it is.
///
/// # Errors
/// The command has no directory of its own.
pub fn wrap(turn: Command, left: Duration) -> io::Result<Command> {
    let Some(orch) = ORCH.get() else {
        return Ok(turn);
    };
    let dir = turn
        .get_current_dir()
        .ok_or(io::ErrorKind::InvalidInput)?
        .to_owned();
    let mut own = Command::new(orch);
    own.arg(COMMAND)
        .args([left + MARGIN, GRACES[0], GRACES[1]].map(|d| d.as_millis().to_string()))
        .arg(std::process::id().to_string())
        .arg(reports(&dir).unwrap_or_default())
        .arg(turn.get_program())
        .args(turn.get_args())
        .current_dir(dir)
        // A turn's environment is exactly what its adapter allows.
        .env_clear()
        .envs(
            turn.get_envs()
                .filter_map(|(key, value)| Some((key, value?))),
        );
    Ok(own)
}

/// How the turn in `worktree` ended with no manager to see it, as its deadline process
/// reported. None when that one did not live to say so.
pub(in crate::manager) fn ended_by(worktree: &Path) -> Option<&'static str> {
    let report = fs::read(reports(worktree)?.join(REPORT)).ok()?;
    let report: Value = serde_json::from_slice(&report).ok()?;
    match report["reason"].as_str()? {
        DEADLINE => Some("the worker was ended at its own deadline"),
        PARENT_GONE => Some("the worker ended after its manager was gone"),
        _ => None,
    }
}

/// Remove the report on the turn in `worktree`, whose end is recorded. The folder goes with
/// it, unless something else is in there.
pub(in crate::manager) fn forget(worktree: &Path) {
    if let Some(dir) = reports(worktree) {
        for file in [REPORT, self_check::FILE] {
            let _ = fs::remove_file(dir.join(file));
        }
        let _ = fs::remove_dir(dir);
    }
}

/// `attempts/<id>` beside a worker's `worktrees/<id>`. A review's snapshot has none.
pub(in crate::manager) fn reports(dir: &Path) -> Option<PathBuf> {
    let id = dir.file_name()?.to_str()?;
    check_attempt_id(id).ok()?;
    let trees = dir.parent()?;
    (trees.file_name()? == "worktrees").then(|| trees.with_file_name("attempts").join(id))
}

pub(in crate::manager) fn private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

/// `orch __worker <deadline> <grace> <grace> <manager> <reports> <cli> [args]`, times in ms.
pub fn run(args: &[OsString]) -> ExitCode {
    let Some((turn, cli, args)) = Turn::parse(args) else {
        return ExitCode::from(2);
    };
    let Ok((mut child, mut signals)) = turn.start(Command::new(cli).args(args)) else {
        return ExitCode::from(NOT_STARTED);
    };
    turn.keep(&mut child, &mut signals).unwrap_or_else(|_| {
        // The CLI ran, so this end may not read as one that never did.
        end_group();
        let _ = child.kill();
        ExitCode::from(128 + libc::SIGKILL as u8)
    })
}

struct Turn {
    until: Instant,
    graces: [Duration; 2],
    manager: libc::pid_t,
    reports: Option<PathBuf>,
}

impl Turn {
    fn parse(args: &[OsString]) -> Option<(Self, &OsStr, &[OsString])> {
        let [limit, first, second, manager, reports, cli, args @ ..] = args else {
            return None;
        };
        let ms = |arg: &OsString| arg.to_str()?.parse().ok().map(Duration::from_millis);
        let turn = Self {
            // Not wall time: a Mac that slept did not use up the turn.
            until: Instant::now().checked_add(ms(limit)?)?,
            graces: [ms(first)?, ms(second)?],
            manager: manager.to_str()?.parse().ok()?,
            reports: (!reports.is_empty()).then(|| reports.into()),
        };
        Some((turn, cli, args))
    }

    fn orphaned(&self) -> bool {
        // SAFETY: getppid cannot fail.
        unsafe { libc::getppid() != self.manager }
    }

    fn start(&self, cli: &mut Command) -> io::Result<(Child, Signals)> {
        let signals = Signals::catch()?;
        if self.orphaned() {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok((cli.spawn()?, signals))
    }

    fn keep(&self, child: &mut Child, signals: &mut Signals) -> io::Result<ExitCode> {
        // The pipes are the CLI's alone, so that each ends when the CLI closes it.
        let null = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/null")?;
        for fd in 0..=2 {
            // SAFETY: both descriptors are open, and nothing here uses the old ones again.
            unsafe { libc::dup2(null.as_raw_fd(), fd) };
        }
        self.report(child, "running", None);
        let reason = loop {
            if let Some(status) = child.try_wait()? {
                if self.orphaned() {
                    self.report(child, PARENT_GONE, Some(status));
                    end_group();
                } else if let Some(dir) = &self.reports {
                    // The manager took the result: only a turn it lost leaves a report.
                    let _ = fs::remove_dir_all(dir);
                }
                return Ok(same_end(status));
            }
            if self.orphaned() {
                break PARENT_GONE;
            }
            let left = self.until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break DEADLINE;
            }
            for signal in signals.wait(left.min(TICK)) {
                if signal != libc::SIGCHLD {
                    send(child, signal);
                }
            }
        };
        let status = self.stop(child, signals);
        self.report(child, reason, status);
        end_group();
        let _ = child.kill();
        Ok(same_end(child.wait()?))
    }

    /// The manager's own sequence, up to its last step.
    fn stop(&self, child: &mut Child, signals: &mut Signals) -> Option<ExitStatus> {
        for (signal, grace) in [libc::SIGINT, libc::SIGTERM].into_iter().zip(self.graces) {
            if signal == libc::SIGINT || !signal_group(signal) {
                send(child, signal);
            }
            let start = Instant::now();
            loop {
                if let Ok(Some(status)) = child.try_wait() {
                    return Some(status);
                }
                let left = grace.saturating_sub(start.elapsed());
                if left.is_zero() {
                    break;
                }
                // Its own SIGTERM, and a manager that also stops the group now.
                signals.wait(left);
            }
        }
        None
    }

    /// What became of a turn its manager may not see end. Advisory: a turn does not fail
    /// because this cannot be written. Version 1 is the Python manager's.
    fn report(&self, child: &Child, reason: &str, status: Option<ExitStatus>) {
        let Some(dir) = &self.reports else { return };
        let write = || -> io::Result<()> {
            private_dir(dir)?;
            let next = dir.join("selfdeadline.next");
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&next)?
                .write_all(
                    json!({
                        "version": 2,
                        "reason": reason,
                        "wrapper_pid": std::process::id(),
                        "child_pid": child.id(),
                        "child_exit": status.and_then(|s| s.code()),
                        "signal": status.and_then(|s| s.signal()),
                    })
                    .to_string()
                    .as_bytes(),
                )?;
            fs::rename(next, dir.join(REPORT))
        };
        let _ = write();
    }
}

fn send(child: &Child, signal: i32) {
    // SAFETY: a plain signal to our own child, which was not reaped yet.
    unsafe { libc::kill(child.id() as libc::pid_t, signal) };
}

/// False when this process does not lead its group, which then is not the turn's alone.
fn signal_group(signal: i32) -> bool {
    // SAFETY: these calls take no pointer. 0 is the caller's own group.
    unsafe { libc::getpgrp() == libc::getpid() && libc::kill(0, signal) == 0 }
}

/// What the CLI started may still run. This process ends with it.
fn end_group() {
    signal_group(libc::SIGKILL);
}

/// Ends as the CLI did, so that the manager reads its result and not this process's.
fn same_end(status: ExitStatus) -> ExitCode {
    let Some(signal) = status.signal() else {
        return ExitCode::from(status.code().unwrap_or(1) as u8);
    };
    if [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGKILL].contains(&signal) {
        // SAFETY: restores the default action and signals this process.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    }
    ExitCode::from(128 + signal as u8)
}

static CAUGHT: AtomicI32 = AtomicI32::new(-1);

extern "C" fn caught(signal: i32) {
    let byte = signal as u8;
    // SAFETY: write is async-signal-safe, and the pipe stays open for the whole process.
    unsafe { libc::write(CAUGHT.load(Ordering::Relaxed), (&raw const byte).cast(), 1) };
}

/// The signals this process was sent, in order, from the moment it catches them.
struct Signals(PipeReader);

impl Signals {
    fn catch() -> io::Result<Self> {
        let (read, write) = io::pipe()?;
        for fd in [read.as_raw_fd(), write.as_raw_fd()] {
            // SAFETY: both ends are open. A full pipe must not block the handler.
            if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        CAUGHT.store(write.into_raw_fd(), Ordering::Relaxed);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGCHLD] {
            // SAFETY: the handler is permanent and async-signal-safe.
            let old = unsafe { libc::signal(signal, caught as *const () as libc::sighandler_t) };
            if old == libc::SIG_ERR {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(Self(read))
    }

    /// Those that came, or none after `limit`.
    fn wait(&mut self, limit: Duration) -> Vec<i32> {
        let mut pipe = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // At least 1 ms, so that a wait that is almost over does not spin.
        let ms = i32::try_from(limit.as_millis()).unwrap_or(i32::MAX).max(1);
        // SAFETY: poll borrows exactly the one entry above.
        unsafe { libc::poll(&raw mut pipe, 1, ms) };
        let mut bytes = [0; 64];
        let n = self.0.read(&mut bytes).unwrap_or(0);
        bytes[..n].iter().map(|&signal| i32::from(signal)).collect()
    }
}
