//! The status probe and one worker share the same exclusive login-home lease.
use crate::{
    Failure, LaunchSpec, LoginLease, Report, RunFailure, UntrustedText,
    launch::{Admission, Prepared, Role},
    output::Turn,
    rollout::Rollout,
};
use orch_harness::{Event, WorkerAdapter};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, kill_process, kill_process_group, waitid,
};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

type TurnSupervisor = fn(Command, Duration) -> std::io::Result<Command>;
static TURN_SUPERVISOR: OnceLock<TurnSupervisor> = OnceLock::new();

/// Install the host's process wrapper before starting any turns. The wrapper
/// receives the prepared command and the time left after login. The worker must
/// stay in the wrapper's process group so shutdown signals reach both of them.
/// Login probes are never wrapped. A wrapper that cannot start the command ends
/// with status 125, which reports [`RunFailure::not_started`]. Returns false if
/// the host already installed a wrapper.
#[must_use]
pub fn install_turn_supervisor(supervisor: TurnSupervisor) -> bool {
    TURN_SUPERVISOR.set(supervisor).is_ok()
}

/// Cooperative cancellation shared between the engine and one run. A cancelled run is
/// stopped like a timed-out one (see [`Stop`]) and reports [`Failure::Timeout`]: the
/// caller that cancelled knows the cause. The adapter checks the flag at least every
/// 200 ms.
#[derive(Clone, Debug, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// How a worker is stopped when its deadline passes or it is cancelled (DESIGN.md §7.3):
/// SIGINT to the CLI so it can end the turn and flush its rollout, then SIGTERM to the
/// whole process group, then SIGKILL. Output is drained throughout so a full pipe never
/// blocks the shutdown. The grace periods run after the deadline, so a stopped run
/// returns within `timeout + interrupt_grace + term_grace` plus reaping. A zero grace
/// skips that signal. A failure the adapter detects itself (drift, malformed or oversized
/// output, I/O) stops the worker at once (§7.2): no SIGINT, but the group still gets
/// SIGTERM and `term_grace` before SIGKILL, as every runner does (§7.3, owner decision
/// 2026-12-14). A stopped login probe is killed at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stop {
    pub interrupt_grace: Duration,
    pub term_grace: Duration,
}

impl Stop {
    pub const IMMEDIATE: Self = Self {
        interrupt_grace: Duration::ZERO,
        term_grace: Duration::ZERO,
    };
}

impl Default for Stop {
    fn default() -> Self {
        Self {
            interrupt_grace: Duration::from_secs(30),
            term_grace: Duration::from_secs(10),
        }
    }
}

/// What a planning turn is asked, and the inline JSON schema of its answer.
#[derive(Clone, Copy)]
pub struct PlanTurn<'a> {
    pub prompt: &'a str,
    pub schema: &'a str,
}

impl LaunchSpec<'_> {
    /// Check the selected home without a model call. Never expose the command's output.
    pub fn check_login(&self, timeout: Duration) -> Result<(), Failure> {
        let launch = self.prepare()?;
        login(&launch, deadline(timeout)?, &Cancel::default())
    }

    /// Run one bounded, non-interactive turn. Login and execution share a deadline;
    /// a late worker is stopped as in [`Stop::default`].
    pub fn run(&self, prompt: &str, timeout: Duration) -> Result<Report, Failure> {
        self.run_with_limits(prompt, timeout).map_err(|e| e.reason)
    }

    /// Keep the original refusal and its observed windows separate. The engine
    /// chooses the retry policy, including the fallback when no reset was reported.
    pub fn run_with_limits(&self, prompt: &str, timeout: Duration) -> Result<Report, RunFailure> {
        self.run_observed(prompt, timeout, |_| ())
    }

    /// Open a best-effort observation for the actual worker, never the login probe.
    /// The callback receives the worker's PID, which is also its process group id, and
    /// runs before the first stdin write. Its guard is released after the group was
    /// killed but before reaping the leader, while the system still reserves that PID.
    /// The login lease is released only after reaping.
    pub fn run_observed<G>(
        &self,
        prompt: &str,
        timeout: Duration,
        observe: impl FnOnce(u32) -> G,
    ) -> Result<Report, RunFailure> {
        self.run_controlled(
            prompt,
            timeout,
            &Cancel::default(),
            Stop::default(),
            observe,
        )
        .map(Report::into_legacy)
    }

    /// Consume an admission reservation. No second lock is acquired and a
    /// different login directory is rejected before writing settings.
    pub fn run_reserved<G>(
        &self,
        lease: LoginLease,
        prompt: &str,
        timeout: Duration,
        observe: impl FnOnce(u32) -> G,
    ) -> Result<Report, RunFailure> {
        self.run_reserved_controlled(
            lease,
            prompt,
            timeout,
            &Cancel::default(),
            Stop::default(),
            observe,
        )
        .map(Report::into_legacy)
    }

    /// Run a reserved R1 worker with the same feature restrictions as the harness.
    /// Only inline JSON objects are accepted. The worker receives its own private
    /// schema file after the login probe, and the prompt once on stdin followed by EOF.
    pub fn run_reserved_worker<G>(
        &self,
        lease: LoginLease,
        prompt: &str,
        timeout: Duration,
        schema: &str,
        observe: impl FnOnce(u32) -> G,
    ) -> Result<Report, RunFailure> {
        self.run_with_lease(
            Admission::Structured {
                lease,
                schema,
                role: Role::WorkspaceWrite,
            },
            prompt,
            timeout,
            &Cancel::default(),
            Stop::default(),
            observe,
        )
        .map(Report::into_legacy)
    }

    /// [`Self::run_observed`] with a cancellation handle and an explicit stop policy.
    /// `orch stop` and replacement cancel through `cancel`; the observed process group
    /// id lets the engine record the attempt and clean up orphans after a restart.
    /// A cancellation or deadline seen by the time `observe` returns stops the worker
    /// before any prompt byte is written. A stop whose graces cannot be counted down
    /// from the deadline is refused as [`Failure::InvalidLaunch`] before anything starts.
    pub fn run_controlled<G>(
        &self,
        prompt: &str,
        timeout: Duration,
        cancel: &Cancel,
        stop: Stop,
        observe: impl FnOnce(u32) -> G,
    ) -> Result<Report<UntrustedText>, RunFailure> {
        self.run_with_lease(
            Admission::Standalone(None),
            prompt,
            timeout,
            cancel,
            stop,
            observe,
        )
    }

    /// Apply the same stop policy while holding a reservation from admission.
    /// The lease is consumed even if the launch is refused or already cancelled.
    pub fn run_reserved_controlled<G>(
        &self,
        lease: LoginLease,
        prompt: &str,
        timeout: Duration,
        cancel: &Cancel,
        stop: Stop,
        observe: impl FnOnce(u32) -> G,
    ) -> Result<Report<UntrustedText>, RunFailure> {
        self.run_with_lease(
            Admission::Standalone(Some(lease)),
            prompt,
            timeout,
            cancel,
            stop,
            observe,
        )
    }

    /// Run a reserved planning turn: read-only as a reviewer, but the answer follows
    /// `plan.schema` instead of being free text. The schema file, the disabled features and
    /// the temporary directory are those of [`Self::run_reserved_worker`], the cancellation
    /// and the stop policy those of [`Self::run_reserved_controlled`]. A schema that is not
    /// an inline JSON object, or a role other than [`Role::ReadOnly`], is refused as
    /// [`Failure::InvalidLaunch`] before anything starts. The caller still has to check the
    /// answer: this adapter passes the schema on and does not validate against it.
    pub fn run_reserved_plan<G>(
        &self,
        lease: LoginLease,
        plan: PlanTurn<'_>,
        timeout: Duration,
        cancel: &Cancel,
        stop: Stop,
        observe: impl FnOnce(u32) -> G,
    ) -> Result<Report<UntrustedText>, RunFailure> {
        self.run_with_lease(
            Admission::Structured {
                lease,
                schema: plan.schema,
                role: Role::ReadOnly,
            },
            plan.prompt,
            timeout,
            cancel,
            stop,
            observe,
        )
    }

    fn run_with_lease<G>(
        &self,
        admission: Admission<'_>,
        prompt: &str,
        timeout: Duration,
        cancel: &Cancel,
        stop: Stop,
        observe: impl FnOnce(u32) -> G,
    ) -> Result<Report<UntrustedText>, RunFailure> {
        let silent = &mut |_: &str| ();
        self.run_heard(admission, (prompt, silent), timeout, cancel, stop, observe)
    }

    /// [`Self::run_reserved_controlled`] that also passes on what the worker prints while it
    /// is still running: the activity line and the log of a card come from it.
    pub fn run_reserved_live<G>(
        &self,
        lease: LoginLease,
        turn: LiveTurn<'_>,
        timeout: Duration,
        cancel: &Cancel,
        stop: Stop,
        observe: impl FnOnce(u32) -> G,
    ) -> Result<Report<UntrustedText>, RunFailure> {
        let admission = Admission::Standalone(Some(lease));
        let LiveTurn { prompt, heard } = turn;
        let tell = &mut |line: &str| heard(line, crate::CodexAdapter.parse_stdout_line(line));
        self.run_heard(admission, (prompt, tell), timeout, cancel, stop, observe)
    }

    fn run_heard<G>(
        &self,
        admission: Admission<'_>,
        (prompt, heard): (&str, &mut dyn FnMut(&str)),
        timeout: Duration,
        cancel: &Cancel,
        stop: Stop,
        observe: impl FnOnce(u32) -> G,
    ) -> Result<Report<UntrustedText>, RunFailure> {
        let until = deadline(timeout)?;
        until
            .checked_add(stop.interrupt_grace)
            .and_then(|t| t.checked_add(stop.term_grace))
            .ok_or(Failure::InvalidLaunch)?;
        if prompt.trim().is_empty() {
            return Err(Failure::InvalidLaunch.into());
        }
        if cancel.is_cancelled() || Instant::now() >= until {
            return Err(Failure::Timeout.into());
        }
        let launch = self.prepare_with_lease(admission)?;
        login(&launch, until, cancel)?;
        // Keep the directory alive until pump has stopped and reaped the group.
        let (mut command, _schema_dir) = launch.worker()?;
        if let Some(&supervise) = TURN_SUPERVISOR.get() {
            let remaining = until.saturating_duration_since(Instant::now());
            command = wrap_turn(command, remaining, cancel, supervise)?;
        }
        let mut turn = Turn::default();
        let mut rollout = Rollout::starting_now();
        let control = Control {
            until,
            cancel,
            stop,
            stderr_policy: StderrPolicy::Tail,
        };
        let result = pump(command, prompt.as_bytes(), control, observe, |data, eof| {
            // Empty non-final reads are periodic ticks, even before thread.started.
            if data.is_empty() && !eof {
                launch.check_config()?;
            }
            turn.feed_heard(data, eof, heard)?;
            if let Some(id) = turn.thread_id() {
                rollout.observe(&launch, id, false)?;
            }
            Ok(())
        });
        let (exit, stderr) = result.map_err(|reason| turn.refusal(reason))?;
        // Stdout EOF ends the event stream, but the worker can still append to its log.
        if let Some(id) = turn.thread_id() {
            rollout
                .observe(&launch, id, true)
                .map_err(|reason| turn.refusal(reason))?;
        }
        launch
            .check_config()
            .map_err(|reason| turn.refusal(reason))?;
        let not_started = turn.thread_id().is_none() && exit.code() == Some(NOT_STARTED);
        turn.finish(exit.success(), &stderr, rollout)
            .map_err(|refusal| RunFailure {
                killed: refusal.reason == Failure::TaskFailed && killed(exit),
                not_started,
                ..refusal
            })
    }
}

/// A prompt, and who hears the worker's lines while it runs.
pub struct LiveTurn<'a> {
    pub prompt: &'a str,
    /// Called once for each JSON line the runner accepted, in order and without its line end,
    /// with what `CodexAdapter` reads in it. A line the runner refuses ends the turn unheard.
    /// The text is untrusted: scan and sanitize it before it is stored or shown. The call
    /// holds up the turn's pipes, deadline and cancellation, so it must only hand the line on.
    pub heard: &'a mut dyn FnMut(&str, Vec<Event>),
}

fn wrap_turn(
    command: Command,
    remaining: Duration,
    cancel: &Cancel,
    supervise: TurnSupervisor,
) -> Result<Command, Failure> {
    if remaining.is_zero() || cancel.is_cancelled() {
        return Err(Failure::Timeout);
    }
    let mut wrapped = supervise(command, remaining).map_err(|_| Failure::Io)?;
    // The observer and shutdown path must address the wrapper's group.
    wrapped.process_group(0);
    Ok(wrapped)
}

fn deadline(timeout: Duration) -> Result<Instant, Failure> {
    Instant::now()
        .checked_add(timeout)
        .ok_or(Failure::InvalidLaunch)
}

fn login(launch: &Prepared<'_>, until: Instant, cancel: &Cancel) -> Result<(), Failure> {
    let mut stdout = Vec::new();
    let control = Control {
        until,
        cancel,
        // The probe holds no turn or rollout worth flushing.
        stop: Stop::IMMEDIATE,
        stderr_policy: StderrPolicy::Complete,
    };
    let (status, stderr) = pump(
        launch.status(),
        &[],
        control,
        |_| (),
        |bytes, eof| {
            if bytes.is_empty() && !eof {
                // Keep observing a silent login probe.
                launch.check_launch()
            } else {
                append(&mut stdout, bytes)
            }
        },
    )?;
    // Wait for process exit even when it printed a valid status earlier.
    launch.check_launch()?;
    // Either stream can report the route. Never prefer one over a conflicting report.
    let streams = [stdout.trim_ascii(), stderr.trim_ascii()];
    let expected = b"Logged in using ChatGPT".as_slice();
    if status.success()
        && streams.contains(&expected)
        && streams.iter().all(|s| s.is_empty() || *s == expected)
    {
        return Ok(());
    }
    // The probe also ends with an error for trouble that says nothing of the login.
    let signed_out = streams
        .iter()
        .flat_map(|s| s.split(|b| *b == b'\n'))
        .any(|line| line.trim_ascii() == b"Not logged in");
    Err(if status.success() || signed_out {
        Failure::LoginRequired
    } else {
        Failure::Transient
    })
}

const OUTPUT_LIMIT: usize = 64 * 1024;

/// The status of a turn supervisor that could not start the CLI.
const NOT_STARTED: i32 = 125;

/// By a SIGKILL, also one that a turn supervisor passes on as its exit status.
fn killed(exit: ExitStatus) -> bool {
    let signal = Signal::KILL.as_raw();
    exit.signal() == Some(signal) || exit.code() == Some(128 + signal)
}

fn append(dest: &mut Vec<u8>, bytes: &[u8]) -> Result<(), Failure> {
    if dest.len() + bytes.len() > OUTPUT_LIMIT {
        return Err(Failure::OutputTooLarge);
    }
    dest.extend_from_slice(bytes);
    Ok(())
}

fn nonblocking(fd: &impl AsFd) -> Result<(), Failure> {
    let flags = fcntl_getfl(fd).map_err(|_| Failure::Io)?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK).map_err(|_| Failure::Io)
}

const OBSERVE_EVERY: Duration = Duration::from_millis(200);
const IDLE_FIRST: Duration = Duration::from_millis(1);
/// After the leader exits (its group is killed then), how long a descendant that left the
/// group may keep the pipes open before the output counts as ended: `orch.proc`'s
/// `POST_EXIT_EOF_WAIT` plus `DRAIN_TIMEOUT`, where the reference reports `pipe_leak`.
const POST_EXIT_WAIT: Duration = Duration::from_secs(3);

/// With nothing left to poll, back off towards the observation period.
fn next_idle(idle: Duration) -> Duration {
    (idle * 2).min(OBSERVE_EVERY)
}

#[derive(Clone, Copy)]
enum StderrPolicy {
    /// Login evidence must be complete on both streams to rule out conflicting routes.
    Complete,
    /// Workers can produce verbose diagnostics. Drain everything and retain just the tail.
    Tail,
}

struct Control<'a> {
    until: Instant,
    cancel: &'a Cancel,
    stop: Stop,
    stderr_policy: StderrPolicy,
}

struct Worker<G> {
    child: Child,
    exit: Option<ExitStatus>,
    observation: Option<G>,
}

impl<G> Worker<G> {
    fn reap_if_done(&mut self) -> Result<(), Failure> {
        if self.exit.is_some() {
            return Ok(());
        }
        let pid = Pid::from_child(&self.child);
        let flags = WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT | WaitIdOptions::EXITED;
        match waitid(WaitId::Pid(pid), flags) {
            Ok(Some(_)) => {
                // The unreaped leader still owns its PID, so the group cannot have been reused.
                let _ = kill_process_group(pid, Signal::KILL);
                self.observation = None;
                self.exit = Some(self.child.wait().map_err(|_| Failure::Io)?);
            }
            Ok(None) | Err(rustix::io::Errno::INTR) => {}
            Err(_) => return Err(Failure::Io),
        }
        Ok(())
    }

    /// SIGINT, then group SIGTERM, each followed by its grace while output is drained.
    /// Returning with the leader still alive leaves SIGKILL and reaping to `Drop`.
    fn stop(&mut self, io: &mut Streams<'_>, stop: Stop) {
        io.stdin = None;
        io.input = &[];
        let pid = Pid::from_child(&self.child);
        for (grace, group) in [(stop.interrupt_grace, false), (stop.term_grace, true)] {
            if self.exit.is_some() {
                return;
            }
            if grace.is_zero() {
                continue;
            }
            // A grace no clock can count down would never end: go straight to SIGKILL.
            let Some(until) = Instant::now().checked_add(grace) else {
                return;
            };
            // Safe to signal: an unreaped leader keeps its PID and group id.
            let _ = if group {
                kill_process_group(pid, Signal::TERM)
            } else {
                kill_process(pid, Signal::INT)
            };
            let mut idle = IDLE_FIRST;
            loop {
                let Ok(progress) = io.transfer(&mut |_, _| Ok(())) else {
                    return;
                };
                if self.reap_if_done().is_err() {
                    return;
                }
                let remaining = until.saturating_duration_since(Instant::now());
                if self.exit.is_some() || remaining.is_zero() {
                    break;
                }
                if progress {
                    idle = IDLE_FIRST;
                } else {
                    match io.wait(remaining.min(OBSERVE_EVERY), idle) {
                        Ok(next) => idle = next,
                        Err(_) => return,
                    }
                }
            }
        }
    }
}

impl<G> Drop for Worker<G> {
    fn drop(&mut self) {
        if self.exit.is_some() {
            return;
        }
        let _ = kill_process_group(Pid::from_child(&self.child), Signal::KILL);
        let _ = self.child.kill();
        self.observation = None;
        let _ = self.child.wait();
    }
}

struct Streams<'a> {
    stdin: Option<ChildStdin>,
    input: &'a [u8],
    stdout: ChildStdout,
    stderr: ChildStderr,
    stderr_policy: StderrPolicy,
    out_eof: bool,
    err_eof: bool,
    diagnostics: Vec<u8>,
    buf: Box<[u8; 32 * 1024]>,
}

impl Streams<'_> {
    fn closed(&self) -> bool {
        self.out_eof && self.err_eof
    }

    /// One non-blocking pass over every open pipe. Returns whether anything moved.
    fn transfer(
        &mut self,
        consume: &mut impl FnMut(&[u8], bool) -> Result<(), Failure>,
    ) -> Result<bool, Failure> {
        let mut progress = false;
        if self.input.is_empty() {
            self.stdin.take();
        } else if let Some(pipe) = &mut self.stdin {
            match pipe.write(self.input) {
                Ok(n) => {
                    self.input = &self.input[n..];
                    progress = n > 0;
                }
                Err(e) if retry(&e) => {}
                Err(e) if e.kind() == ErrorKind::BrokenPipe => {
                    self.stdin.take();
                }
                Err(_) => return Err(Failure::Io),
            }
        }
        if !self.out_eof {
            match self.stdout.read(&mut self.buf[..]) {
                Ok(0) => {
                    self.out_eof = true;
                    // A final JSON event need not end in a newline. The worker may
                    // keep running with stderr open after closing this pipe.
                    consume(&[], true)?;
                }
                Ok(n) => {
                    consume(&self.buf[..n], false)?;
                    progress = true;
                }
                Err(e) if retry(&e) => {}
                Err(_) => return Err(Failure::Io),
            }
        }
        if !self.err_eof {
            match self.stderr.read(&mut self.buf[..]) {
                Ok(0) => self.err_eof = true,
                Ok(n) => {
                    if let StderrPolicy::Tail = self.stderr_policy {
                        let discard = (self.diagnostics.len() + n).saturating_sub(OUTPUT_LIMIT);
                        self.diagnostics.drain(..discard);
                    }
                    append(&mut self.diagnostics, &self.buf[..n])?;
                    progress = true;
                }
                Err(e) if retry(&e) => {}
                Err(_) => return Err(Failure::Io),
            }
        }
        Ok(progress)
    }

    /// Sleep until a pipe is ready or `max` passes. Once both outputs are closed there is
    /// nothing to poll for the exit, so sleep `idle` and return the next, longer period.
    fn wait(&self, max: Duration, idle: Duration) -> Result<Duration, Failure> {
        let mut fds = Vec::with_capacity(3);
        if let Some(pipe) = self.stdin.as_ref() {
            fds.push(PollFd::new(pipe, PollFlags::OUT));
        }
        if !self.out_eof {
            fds.push(PollFd::new(&self.stdout, PollFlags::IN));
        }
        if !self.err_eof {
            fds.push(PollFd::new(&self.stderr, PollFlags::IN));
        }
        let (wait, next) = if fds.is_empty() {
            (max.min(idle), next_idle(idle))
        } else {
            (max, IDLE_FIRST)
        };
        let timeout = Timespec::try_from(wait).map_err(|_| Failure::Io)?;
        match poll(&mut fds, Some(&timeout)) {
            Ok(_) | Err(rustix::io::Errno::INTR) => Ok(next),
            Err(_) => Err(Failure::Io),
        }
    }
}

fn pump<G>(
    mut command: Command,
    input: &[u8],
    control: Control<'_>,
    observe: impl FnOnce(u32) -> G,
    mut consume: impl FnMut(&[u8], bool) -> Result<(), Failure>,
) -> Result<(ExitStatus, Vec<u8>), Failure> {
    if Instant::now() >= control.until || control.cancel.is_cancelled() {
        return Err(Failure::Timeout);
    }
    let child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| Failure::Io)?;
    let mut worker = Worker {
        child,
        exit: None,
        observation: None,
    };
    // `process_group(0)` makes the leader's PID the group id.
    worker.observation = Some(observe(worker.child.id()));
    let mut io = Streams {
        stdin: worker.child.stdin.take(),
        input,
        stdout: worker.child.stdout.take().ok_or(Failure::Io)?,
        stderr: worker.child.stderr.take().ok_or(Failure::Io)?,
        stderr_policy: control.stderr_policy,
        out_eof: false,
        err_eof: false,
        diagnostics: Vec::new(),
        buf: Box::new([0; 32 * 1024]),
    };
    match drive(&mut worker, &mut io, &control, &mut consume) {
        Ok(done) => Ok(done),
        Err(Halt::Stopped) => {
            worker.stop(&mut io, control.stop);
            Err(Failure::Timeout)
        }
        Err(Halt::Failed(reason)) => {
            let immediate = Stop {
                interrupt_grace: Duration::ZERO,
                term_grace: control.stop.term_grace,
            };
            worker.stop(&mut io, immediate);
            Err(reason)
        }
    }
}

/// Why `drive` returned before the worker finished on its own.
enum Halt {
    /// Deadline or cancellation: the caller's full stop sequence.
    Stopped,
    /// A failure the adapter detected: stopped at once, without SIGINT.
    Failed(Failure),
}

impl From<Failure> for Halt {
    fn from(reason: Failure) -> Self {
        Self::Failed(reason)
    }
}

fn drive<G>(
    worker: &mut Worker<G>,
    io: &mut Streams<'_>,
    control: &Control<'_>,
    consume: &mut impl FnMut(&[u8], bool) -> Result<(), Failure>,
) -> Result<(ExitStatus, Vec<u8>), Halt> {
    nonblocking(io.stdin.as_ref().ok_or(Failure::Io)?)?;
    nonblocking(&io.stdout)?;
    nonblocking(&io.stderr)?;
    let mut last_tick = Instant::now();
    let mut idle = IDLE_FIRST;
    let mut exited_at = None;
    loop {
        // Checked before every write, the first one included: the observer may have
        // cancelled or used up the deadline, and a stopped run never succeeds.
        let remaining = control.until.saturating_duration_since(Instant::now());
        if remaining.is_zero() || control.cancel.is_cancelled() {
            return Err(Halt::Stopped);
        }
        let progress = io.transfer(consume)?;
        worker.reap_if_done()?;
        if let Some(status) = worker.exit {
            let exited: &mut Instant = exited_at.get_or_insert_with(Instant::now);
            if !io.closed() && exited.elapsed() >= POST_EXIT_WAIT {
                // Only an escaped descendant can still hold the pipes: stop reading them.
                if !io.out_eof {
                    io.out_eof = true;
                    consume(&[], true)?;
                }
                io.err_eof = true;
            }
            if io.closed() {
                if status.success() && !io.input.is_empty() {
                    return Err(Failure::Io.into());
                }
                return Ok((status, std::mem::take(&mut io.diagnostics)));
            }
        }
        // A busy pipe must not postpone configuration checks or late rollout discovery.
        if last_tick.elapsed() >= OBSERVE_EVERY {
            consume(&[], false)?;
            last_tick = Instant::now();
        }
        let mut remaining = control.until.saturating_duration_since(Instant::now());
        if let Some(exited) = exited_at {
            remaining = remaining.min(POST_EXIT_WAIT.saturating_sub(exited.elapsed()));
        }
        if progress {
            idle = IDLE_FIRST;
        } else {
            let wait = remaining.min(OBSERVE_EVERY.saturating_sub(last_tick.elapsed()));
            idle = io.wait(wait, idle)?;
        }
    }
}

fn retry(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_supervisor_call_when_login_used_the_deadline_or_the_turn_was_cancelled() {
        let cancelled = Cancel::new();
        cancelled.cancel();
        for (remaining, cancel) in [
            (Duration::ZERO, Cancel::new()),
            (Duration::from_secs(1), cancelled),
        ] {
            let result = wrap_turn(Command::new("fake-worker"), remaining, &cancel, |_, _| {
                panic!("supervisor called for a stopped turn")
            });
            assert!(matches!(result, Err(Failure::Timeout)));
        }
    }

    #[test]
    fn a_worker_with_closed_outputs_is_polled_with_growing_idle_periods() {
        let mut idle = IDLE_FIRST;
        let (mut wakeups, mut slept) = (0, Duration::ZERO);
        while slept < Duration::from_secs(10) {
            slept += idle;
            idle = next_idle(idle);
            wakeups += 1;
        }
        assert_eq!(idle, OBSERVE_EVERY);
        // A fixed 5 ms period wakes 2000 times in the same span.
        assert!(wakeups < 60, "{wakeups}");
    }

    #[test]
    fn the_default_stop_interrupts_first_and_waits_the_design_grace() {
        let stop = Stop::default();
        assert_eq!(stop.interrupt_grace, Duration::from_secs(30));
        assert_eq!(stop.term_grace, Duration::from_secs(10));
        assert_eq!(Stop::IMMEDIATE.interrupt_grace, Duration::ZERO);
        assert_eq!(Stop::IMMEDIATE.term_grace, Duration::ZERO);
    }
}
