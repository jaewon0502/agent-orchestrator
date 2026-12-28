//! Bounded, duplex supervision for a pinned CLI and its process group.

use std::io::{self, Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use crate::manager::ports::WorkerFailure::{
    self, Drift, OutputCap, SensitiveOutput, Timeout, Transient,
};

const POLL: Duration = Duration::from_millis(200);
const MAX_INPUT: usize = 8 << 20;
const MAX_LINE: usize = 4 << 20;
const MAX_OUTPUT: usize = 64 << 20;
const STDERR_TAIL: usize = 256 << 10;
const STDERR_LINE: usize = 4 << 10;

type Result<T> = std::result::Result<T, WorkerFailure>;

mod sys {
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};
    use std::time::Duration;

    use super::{Result, Transient};

    pub(super) fn session(command: &mut Command) {
        // SAFETY: only async-signal-safe system calls run between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::getpgrp() != libc::getpid() && libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    pub(super) fn nonblocking(pipe: &impl AsRawFd) -> Result<()> {
        let fd = pipe.as_raw_fd();
        // SAFETY: pipe owns this descriptor for both calls.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
                return Err(Transient);
            }
        }
        Ok(())
    }

    pub(super) fn wait_io(child: &Child, remaining: Duration) -> Result<()> {
        fn item(pipe: &Option<impl AsRawFd>, events: i16) -> libc::pollfd {
            libc::pollfd {
                fd: pipe.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events,
                revents: 0,
            }
        }
        let mut fds = [
            item(&child.stdin, libc::POLLOUT),
            item(&child.stdout, libc::POLLIN),
            item(&child.stderr, libc::POLLIN),
        ];
        let cap = if fds.iter().all(|fd| fd.fd < 0) {
            Duration::from_millis(5)
        } else {
            super::POLL
        };
        let wait = remaining.min(cap).as_millis().max(1) as i32;
        // SAFETY: poll borrows exactly the three valid entries above.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 3, wait) };
        if n < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(Transient);
        }
        Ok(())
    }

    pub(super) fn exited(pid: u32) -> Result<bool> {
        // SAFETY: waitid fills this initialized buffer for our own child. WNOWAIT
        // keeps the leader PID reserved through the final group signal.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let status = unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                &raw mut info,
                libc::WNOHANG | libc::WEXITED | libc::WNOWAIT,
            )
        };
        if status < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(Transient);
        }
        Ok(status == 0 && info.si_signo != 0)
    }

    pub(super) fn signal(pid: u32, sig: i32) {
        let id = pid as libc::pid_t;
        // SAFETY: the unreaped leader started a new session with pgid == pid.
        // Only SIGINT is addressed to the leader alone (§7.3).
        unsafe {
            libc::kill(if sig == libc::SIGINT { id } else { -id }, sig);
        }
    }
}

/// Takes the stdout of a CLI that is being stopped.
type Late<'a> = dyn FnMut(&[u8]) + 'a;

struct Group<G> {
    child: Child,
    observation: Option<G>,
    reaped: bool,
}

impl<G> Group<G> {
    fn wait_for_exit(&mut self, grace: Duration, stderr: &mut Stderr, late: &mut Late<'_>) {
        let start = Instant::now();
        while start.elapsed() < grace && sys::exited(self.child.id()) == Ok(false) {
            // Leave space for the CLI's final response to the interrupt and keep
            // stderr diagnostics (such as AGY_ERROR) for post-timeout classification.
            let mut buf = [0; 8192];
            if let Ok(n) = read(&mut self.child.stdout, &mut buf) {
                late(&buf[..n]);
            }
            if let Ok(n) = read(&mut self.child.stderr, &mut buf)
                && n > 0
            {
                stderr.push(&buf[..n]);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn stop(&mut self, interrupt: bool, stderr: &mut Stderr, late: &mut Late<'_>) {
        if interrupt {
            sys::signal(self.child.id(), libc::SIGINT);
            self.child.stdin.take();
            self.wait_for_exit(Duration::from_secs(30), stderr, late);
        }
        if sys::exited(self.child.id()) == Ok(false) {
            sys::signal(self.child.id(), libc::SIGTERM);
            self.wait_for_exit(Duration::from_secs(10), stderr, late);
        }
    }

    // Drift (a judge tool outside its rules, changed launch files, an
    // unexpected init or stream) and a secret on stdout get no grace: the
    // CLI must not keep editing the tree or printing. The failure stands
    // even if the group outlives SIGKILL: the reap's Transient would turn a
    // timeout's task strike or a login, limit or billing refusal into a
    // retry that counts nothing. Keeping such a seat out of use is a
    // follow-up for supervise().
    fn fail(
        &mut self,
        failure: WorkerFailure,
        stderr: &mut Stderr,
        late: &mut Late<'_>,
    ) -> WorkerFailure {
        let grace = !failure.is_drift() && failure != SensitiveOutput;
        if grace {
            self.stop(failure == Timeout, stderr, late);
        }
        let _ = self.reap();
        // The last line can still be in the pipe of a CLI that has exited.
        if grace {
            drain(&mut self.child.stdout, late);
        }
        drain(&mut self.child.stderr, |bytes| stderr.push(bytes));
        failure
    }

    fn reap(&mut self) -> Result<ExitStatus> {
        sys::signal(self.child.id(), libc::SIGKILL);
        self.observation.take();
        self.reaped = true;
        let status = self.child.wait().map_err(|_| Transient)?;
        // A descendant can take a moment to release a login or workspace.
        // After reaping, only probe the group. Never signal a recycled PID.
        let wait = Instant::now();
        while !crate::manager::runtime::group_gone(i64::from(self.child.id())) {
            if wait.elapsed() >= Duration::from_secs(5) {
                return Err(Transient);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(status)
    }
}

impl<G> Drop for Group<G> {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.reap();
        }
    }
}

fn retry(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
    )
}

fn read(pipe: &mut Option<impl Read>, buf: &mut [u8]) -> Result<usize> {
    if let Some(pipe) = pipe {
        match pipe.read(buf) {
            Ok(0) => {}
            Ok(n) => return Ok(n),
            Err(e) if retry(&e) => return Ok(0),
            Err(_) => return Err(Transient),
        }
    }
    pipe.take();
    Ok(0)
}

/// Takes what an ended CLI left in `pipe`. That is bounded, as a descendant that left the
/// group can hold the pipe and go on writing.
fn drain(pipe: &mut Option<impl Read>, mut take: impl FnMut(&[u8])) {
    let mut buf = [0; 8192];
    let mut drained = 0;
    while drained < STDERR_TAIL
        && let Ok(n) = read(pipe, &mut buf)
        && n > 0
    {
        take(&buf[..n]);
        drained += n;
    }
}

fn pipes(child: &Child) -> Result<()> {
    if let Some(stdin) = child.stdin.as_ref() {
        sys::nonblocking(stdin)?;
    }
    sys::nonblocking(child.stdout.as_ref().ok_or(Transient)?)?;
    sys::nonblocking(child.stderr.as_ref().ok_or(Transient)?)
}

#[derive(Default)]
struct Lines(Vec<u8>);

impl Lines {
    fn feed(&mut self, bytes: &[u8], mut emit: impl FnMut(&str) -> Result<()>) -> Result<()> {
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            let line = part.strip_suffix(b"\n");
            let next = line.unwrap_or(part);
            if self.0.len() + next.len() > MAX_LINE {
                return Err(OutputCap);
            }
            self.0.extend_from_slice(next);
            if line.is_some() {
                let taken = std::str::from_utf8(&self.0)
                    .map_err(|_| Drift)
                    .and_then(|line| emit(line.trim_end_matches('\r')));
                // A refused line is not the start of the next one.
                self.0.clear();
                taken?;
            }
        }
        Ok(())
    }
}

// The diagnostic tail and its unterminated line. A read scans its own
// bytes and at most STDERR_LINE before them, never the whole tail again.
#[derive(Default)]
struct Stderr {
    tail: Vec<u8>,
    line: Vec<u8>,
}

impl Stderr {
    fn push(&mut self, bytes: &[u8]) {
        self.tail.extend_from_slice(bytes);
        if self.tail.len() > 2 * STDERR_TAIL {
            self.tail.drain(..self.tail.len() - STDERR_TAIL);
        }
    }

    fn feed(&mut self, bytes: &[u8], mut scan: impl FnMut(&str) -> Result<()>) -> Result<()> {
        self.push(bytes);
        // A login prompt can wait without a newline, so scan a line as it
        // grows and once more when it ends.
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            let line = part.strip_suffix(b"\n");
            self.line.extend_from_slice(line.unwrap_or(part));
            scan(&String::from_utf8_lossy(&self.line))?;
            let keep = if line.is_some() { 0 } else { STDERR_LINE };
            self.line.drain(..self.line.len().saturating_sub(keep));
        }
        Ok(())
    }

    fn text(&self) -> String {
        let tail = &self.tail[self.tail.len().saturating_sub(STDERR_TAIL)..];
        String::from_utf8_lossy(tail).into_owned()
    }
}

/// The exit and the stderr of a CLI, or what ended it before and the stderr until then.
pub(super) type Ended = std::result::Result<(ExitStatus, String), (WorkerFailure, String)>;

/// [`run_turn`] without what a CLI prints while it is being stopped.
pub(super) fn run<G>(
    cmd: &mut Command,
    input: &[u8],
    timeout: Duration,
    observe: impl FnOnce(u32) -> G,
    mut on_line: impl FnMut(&str) -> Result<()>,
    on_stderr: impl FnMut(&str) -> Result<()>,
    on_tick: impl FnMut() -> Result<()>,
) -> Ended {
    let on_line = |line: &str, late| if late { Ok(()) } else { on_line(line) };
    run_turn(cmd, input, timeout, observe, on_line, on_stderr, on_tick)
}

// A command supplies only its trusted executable, arguments, directory and
// allowlisted environment. No command or stream content enters diagnostics.
// `on_line` also gets the lines of a CLI that is being stopped, marked as late: what it
// says to them changes nothing about how the turn ended.
pub(super) fn run_turn<G>(
    cmd: &mut Command,
    mut input: &[u8],
    timeout: Duration,
    observe: impl FnOnce(u32) -> G,
    mut on_line: impl FnMut(&str, bool) -> Result<()>,
    mut on_stderr: impl FnMut(&str) -> Result<()>,
    mut on_tick: impl FnMut() -> Result<()>,
) -> Ended {
    let start = Instant::now();
    if input.len() > MAX_INPUT {
        return Err((Drift, String::new()));
    }
    if let Err(e) = on_tick() {
        return Err((e, String::new()));
    }
    if start.elapsed() >= timeout {
        return Err((Timeout, String::new()));
    }
    sys::session(cmd);
    let stdin = if input.is_empty() {
        Stdio::null()
    } else {
        Stdio::piped()
    };
    let child = cmd
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| (Transient, String::new()))?;
    let mut group = Group {
        child,
        observation: None,
        reaped: false,
    };
    let child = &mut group.child;
    group.observation = Some(observe(child.id()));
    let mut stderr = Stderr::default();
    if let Err(failure) = pipes(child) {
        return Err((group.fail(failure, &mut stderr, &mut |_| ()), stderr.text()));
    }

    let mut lines = Lines::default();
    let mut remaining = MAX_OUTPUT;
    let mut tick = start;
    let mut draining = None;
    let mut buf = [0; 32 * 1024];
    let result = (|| loop {
        if start.elapsed() >= timeout {
            return Err(Timeout);
        }
        if tick.elapsed() >= POLL {
            on_tick()?;
            tick = Instant::now();
        }
        if !input.is_empty()
            && let Some(pipe) = &mut child.stdin
        {
            match pipe.write(input) {
                Ok(n) => input = &input[n..],
                Err(e) if retry(&e) => {}
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                    child.stdin.take();
                }
                Err(_) => return Err(Transient),
            }
        }
        if input.is_empty() {
            child.stdin.take();
        }
        let n = read(&mut child.stderr, &mut buf)?;
        remaining = remaining.checked_sub(n).ok_or(OutputCap)?;
        stderr.feed(&buf[..n], &mut on_stderr)?;
        let n = read(&mut child.stdout, &mut buf)?;
        remaining = remaining.checked_sub(n).ok_or(OutputCap)?;
        lines.feed(&buf[..n], |line| on_line(line, false))?;
        if child.stdout.is_none() && !lines.0.is_empty() {
            lines.feed(b"\n", |line| on_line(line, false))?;
        }
        if draining.is_none() && sys::exited(child.id())? {
            // Descendants may keep the pipes open after a successful turn.
            sys::signal(child.id(), libc::SIGKILL);
            draining = Some(Instant::now());
        }
        if let Some(at) = draining {
            if child.stdout.is_none() && child.stderr.is_none() {
                return Ok(());
            }
            if at.elapsed() >= Duration::from_secs(2) {
                return Err(Transient);
            }
        }
        let wait = timeout
            .saturating_sub(start.elapsed())
            .min(POLL.saturating_sub(tick.elapsed()));
        sys::wait_io(child, wait)?;
    })();
    if let Err(failure) = result {
        let failure = group.fail(failure, &mut stderr, &mut |bytes| {
            // The caps hold here too: past one, nothing more is read as a line.
            remaining = remaining.saturating_sub(bytes.len());
            if remaining > 0
                && lines
                    .feed(bytes, |line| on_line(line, true).or(Ok(())))
                    .is_err()
            {
                remaining = 0;
            }
        });
        return Err((failure, stderr.text()));
    }
    let status = group.reap().map_err(|e| (e, stderr.text()))?;
    if status.success() && !input.is_empty() {
        return Err((Transient, stderr.text()));
    }
    Ok((status, stderr.text()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::ports::WorkerFailure::LoginRequired;
    use std::cell::Cell;

    fn fake(script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.env_clear().args(["-c", script]);
        cmd
    }

    #[test]
    fn drains_a_large_prompt_and_final_unterminated_line_while_observed() {
        struct Observation<'a>(&'a Cell<bool>);
        impl Drop for Observation<'_> {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }
        let active = Cell::new(false);
        let mut sizes = Vec::new();
        let input = vec![b'p'; 1 << 20];
        let (status, tail) = run(
            &mut fake(r"printf 'one\r\n'; /bin/cat; printf done >&2"),
            &input,
            Duration::from_secs(10),
            |_| {
                active.set(true);
                Observation(&active)
            },
            |s| {
                assert!(active.get());
                sizes.push(s.len());
                Ok(())
            },
            |_| Ok(()),
            || Ok(()),
        )
        .unwrap();
        assert!(status.success());
        assert_eq!(sizes, [3, input.len()]);
        assert_eq!(tail, "done");
        assert!(!active.get());
    }

    #[test]
    fn login_prompt_without_newline_aborts_before_deadline() {
        let mut pid = 0;
        let outcome = run(
            &mut fake(
                "printf 'Please visit' >&2; /bin/sleep 0.05; printf ' to log in' >&2; exec /bin/sleep 60",
            ),
            &[],
            Duration::from_secs(10),
            |id| pid = id,
            |_| Ok(()),
            |s| {
                if s.contains("visit to log in") {
                    Err(LoginRequired)
                } else {
                    Ok(())
                }
            },
            || Ok(()),
        );
        assert!(matches!(outcome, Err((LoginRequired, _))));
        assert!(crate::manager::runtime::group_gone(i64::from(pid)));
    }

    #[test]
    fn init_refusal_stops_before_another_line_in_the_same_read() {
        let mut seen = 0;
        let outcome = run(
            &mut fake(r"printf 'init\ndone\n'; exec /bin/sleep 60"),
            &[],
            Duration::from_secs(10),
            |_| (),
            |_| {
                seen += 1;
                Err(Drift)
            },
            |_| Ok(()),
            || Ok(()),
        );
        assert!(matches!(outcome, Err((Drift, _))));
        assert_eq!(seen, 1);
    }

    #[test]
    fn retains_only_the_stderr_tail_and_passes_through_a_failed_exit() {
        let input = vec![b'a'; STDERR_TAIL + 1];
        let (status, tail) = run(
            &mut fake("/bin/cat >&2; printf final >&2; exit 3"),
            &input,
            Duration::from_secs(10),
            |_| (),
            |_| panic!("diagnostics entered the event stream"),
            |s| {
                assert!(s.len() <= STDERR_TAIL);
                Ok(())
            },
            || Ok(()),
        )
        .unwrap();
        assert_eq!(status.code(), Some(3));
        assert_eq!(tail.len(), STDERR_TAIL);
        assert!(tail.ends_with("final"));
    }

    #[test]
    fn stop_during_a_blocked_stdin_write_reaps_the_silent_child() {
        let pid = Cell::new(0);
        let outcome = run(
            &mut fake("exec /bin/sleep 60"),
            &vec![b'a'; 2 << 20],
            Duration::from_secs(10),
            |id| pid.set(id),
            |_| Ok(()),
            |_| Ok(()),
            || {
                if pid.get() == 0 {
                    Ok(())
                } else {
                    Err(Transient)
                }
            },
        );
        assert!(matches!(outcome, Err((Transient, _))));
        assert!(crate::manager::runtime::group_gone(i64::from(pid.get())));
    }

    #[test]
    fn timed_out_leader_is_reaped_and_cannot_return_success() {
        let mut pid = 0;
        let outcome = run(
            &mut fake("exec /bin/sleep 60"),
            &[],
            Duration::from_millis(300),
            |id| pid = id,
            |_| Ok(()),
            |_| Ok(()),
            || Ok(()),
        );
        assert!(matches!(outcome, Err((Timeout, _))));
        assert!(crate::manager::runtime::group_gone(i64::from(pid)));
    }

    #[test]
    fn timeout_retains_stderr_from_before_and_after_sigint() {
        let outcome = run(
            &mut fake(
                "trap 'printf \"after-int\\n\" >&2; exit 1' INT; printf 'before-int\\n' >&2; while true; do /bin/sleep 0.05; done",
            ),
            &[],
            Duration::from_millis(250),
            |_| (),
            |_| Ok(()),
            |_| Ok(()),
            || Ok(()),
        );
        let (failure, tail) = outcome.unwrap_err();
        assert_eq!(failure, Timeout);
        assert!(
            tail.contains("before-int"),
            "missing pre-int stderr: {tail:?}"
        );
        assert!(
            tail.contains("after-int"),
            "missing post-int stderr: {tail:?}"
        );
    }

    #[test]
    fn what_a_cli_says_to_the_interrupt_is_heard_as_late() {
        let mut heard = Vec::new();
        let outcome = run_turn(
            &mut fake(
                "trap 'printf \"ult\\nlast\\n\"; exit 1' INT; printf 'init\\nres'; while true; do /bin/sleep 0.05; done",
            ),
            &[],
            Duration::from_millis(500),
            |_| (),
            |line, late| {
                heard.push((line.to_owned(), late));
                // A refusal of a late line does not hide the next one.
                if late { Err(Drift) } else { Ok(()) }
            },
            |_| Ok(()),
            || Ok(()),
        );
        assert_eq!(outcome.unwrap_err().0, Timeout);
        let lines = [("init", false), ("result", true), ("last", true)];
        assert_eq!(heard, lines.map(|(line, late)| (line.to_owned(), late)));
    }

    #[test]
    fn what_never_stops_writing_to_the_pipe_does_not_keep_the_turn() {
        struct Endless;
        impl Read for Endless {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                Ok(buf.len())
            }
        }
        let mut taken = 0;
        drain(&mut Some(Endless), |bytes| {
            taken += bytes.len();
            assert!(taken <= STDERR_TAIL, "the end of the turn has to wait");
        });
        assert_eq!(taken, STDERR_TAIL);
    }

    #[test]
    fn a_descendant_holding_the_pipes_cannot_outlive_the_turn() {
        let mut pid = 0;
        let outcome = run(
            &mut fake("/bin/sleep 60 & printf done"),
            &[],
            Duration::from_secs(10),
            |id| pid = id,
            |_| Ok(()),
            |_| Ok(()),
            || Ok(()),
        );
        assert!(outcome.is_ok_and(|(status, _)| status.success()));
        assert!(crate::manager::runtime::group_gone(i64::from(pid)));
    }

    #[test]
    fn a_violation_kills_the_group_without_grace() {
        let dir = tempfile::tempdir().unwrap();
        for failure in [Drift, SensitiveOutput] {
            let marker = dir.path().join(format!("{failure:?}"));
            let mut pid = 0;
            let outcome = run(
                // The CLI ignores SIGTERM and keeps editing after the line.
                &mut fake(&format!(
                    "trap '' TERM; printf 'line\\n'; /bin/sleep 1; : > '{}'; exec /bin/sleep 60",
                    marker.display()
                )),
                &[],
                Duration::from_secs(30),
                |id| pid = id,
                |_| Err(failure),
                |_| Ok(()),
                || Ok(()),
            );
            assert_eq!(outcome.map(|_| ()).map_err(|(e, _)| e), Err(failure));
            assert!(!marker.exists(), "{failure:?}");
            assert!(crate::manager::runtime::group_gone(i64::from(pid)));
        }
    }

    #[test]
    fn a_group_that_outlives_the_kill_keeps_the_turn_failure() {
        // A child leaves the group and never reaps its exited child, so the
        // group cannot be confirmed gone. It outlasts every grace of the stop (45 s)
        // and the turn: ended by itself, its id could be another process's by then.
        const STRAY: &str = "import os, time
if os.fork() == 0:
    if os.fork() == 0:
        os._exit(0)
    os.setsid()
    print(os.getpid(), flush=True)
    os.closerange(0, 3)
    time.sleep(600)
    os._exit(0)
time.sleep(60)";
        let ends = |failure| {
            let mut cmd = fake(&format!("exec python3 -c '{STRAY}'"));
            cmd.env("PATH", std::env::var_os("PATH").unwrap_or_default());
            let stray = Cell::new(0);
            let outcome = run(
                &mut cmd,
                &[],
                Duration::from_secs(if failure == Timeout { 5 } else { 30 }),
                |_| (),
                |line| {
                    stray.set(line.parse().unwrap());
                    if failure == Timeout {
                        Ok(())
                    } else {
                        Err(failure)
                    }
                },
                |_| Ok(()),
                || Ok(()),
            );
            assert!(stray.get() > 1);
            // SAFETY: plain syscall on the session leader this test started.
            unsafe {
                libc::kill(stray.get(), libc::SIGKILL);
            }
            assert_eq!(
                outcome.map(|_| ()).map_err(|(e, _)| e),
                Err(failure),
                "{failure:?}"
            );
        };
        // Each waits out the grace of its stop, so they wait together.
        std::thread::scope(|s| {
            for failure in [LoginRequired, Timeout, SensitiveOutput] {
                s.spawn(move || ends(failure));
            }
        });
    }

    #[test]
    fn stderr_is_scanned_once_not_again_on_every_read() {
        let input = b"0123456789abcde\n".repeat(STDERR_TAIL * 4 / 16);
        let mut scanned = 0;
        let (status, tail) = run(
            &mut fake("/bin/cat >&2"),
            &input,
            Duration::from_secs(10),
            |_| (),
            |_| Ok(()),
            |s| {
                scanned += s.len();
                Ok(())
            },
            || Ok(()),
        )
        .unwrap();
        assert!(status.success());
        assert!(scanned <= 2 * input.len(), "{scanned}");
        assert_eq!(tail.len(), STDERR_TAIL);
    }

    #[test]
    fn oversized_data_never_becomes_a_partial_event() {
        let mut lines = Lines::default();
        lines
            .feed(&vec![b'a'; MAX_LINE], |_| panic!("partial line"))
            .unwrap();
        assert_eq!(
            lines.feed(b"!\n", |_| panic!("oversized line")),
            Err(OutputCap)
        );
        let oversized = run(
            &mut fake("exit 0"),
            &vec![0; MAX_INPUT + 1],
            Duration::from_secs(10),
            |_| panic!("invalid input reached launch"),
            |_| Ok(()),
            |_| Ok(()),
            || Ok(()),
        );
        assert!(matches!(oversized, Err((Drift, _))));
    }

    #[test]
    fn large_well_formed_output_is_not_cli_drift() {
        // One well-formed line over MAX_LINE (a large tool result echoed by stream-json),
        // and many short lines over MAX_OUTPUT in total (a long turn). Both are runaway
        // turns, not protocol violations, so neither may be classified as harness drift.
        let mut drift = Vec::new();
        for (what, script) in [
            (
                "one 5 MiB line",
                r"/usr/bin/head -c 5242880 /dev/zero | /usr/bin/tr '\0' 'a'; printf '\n'",
            ),
            (
                "70 MiB of short lines",
                r#"/usr/bin/yes '{"type":"assistant"}' | /usr/bin/head -c 73400320"#,
            ),
        ] {
            let mut lines = 0_usize;
            let outcome = run(
                &mut fake(script),
                &[],
                Duration::from_secs(120),
                |_| (),
                |_| {
                    lines += 1;
                    Ok(())
                },
                |_| Ok(()),
                || Ok(()),
            );
            let failure = outcome.map(|(status, _)| status.code()).map_err(|(e, _)| e);
            if failure == Err(Drift) {
                drift.push(format!("{what} (lines seen: {lines})"));
            }
        }
        assert!(
            drift.is_empty(),
            "large well-formed output was classified as CLI drift: {drift:?}"
        );
    }
}
