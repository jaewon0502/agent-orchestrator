//! The status probe and one worker share the same exclusive login-home lease.
use crate::{
    Failure, LaunchSpec, LoginLease, Report, RunFailure, launch::Prepared, output::Turn,
    rollout::Rollout,
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsFd;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

impl LaunchSpec<'_> {
    /// Check the selected home without a model call. Never expose the command's output.
    pub fn check_login(&self, timeout: Duration) -> Result<(), Failure> {
        let launch = self.prepare()?;
        login(&launch, deadline(timeout)?)
    }

    /// Run one bounded, non-interactive turn. Login, execution and cleanup share a deadline.
    pub fn run(&self, prompt: &str, timeout: Duration) -> Result<Report, Failure> {
        self.run_with_limits(prompt, timeout).map_err(|e| e.reason)
    }

    /// Keep the original refusal and its observed windows separate. The engine
    /// chooses the retry policy, including the fallback when no reset was reported.
    pub fn run_with_limits(&self, prompt: &str, timeout: Duration) -> Result<Report, RunFailure> {
        self.run_observed(prompt, timeout, |_| ())
    }

    /// Open a best-effort observation for the actual worker, never the login probe.
    /// The callback runs before the first stdin write. Its guard is released
    /// before reaping the child, while the system still reserves that PID.
    pub fn run_observed<G>(
        &self,
        prompt: &str,
        timeout: Duration,
        observe: impl FnOnce(u32) -> G,
    ) -> Result<Report, RunFailure> {
        self.run_with_lease(None, prompt, timeout, observe)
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
        self.run_with_lease(Some(lease), prompt, timeout, observe)
    }

    fn run_with_lease<G>(
        &self,
        lease: Option<LoginLease>,
        prompt: &str,
        timeout: Duration,
        observe: impl FnOnce(u32) -> G,
    ) -> Result<Report, RunFailure> {
        let until = deadline(timeout)?;
        if prompt.trim().is_empty() {
            return Err(Failure::InvalidLaunch.into());
        }
        let launch = self.prepare_with_lease(lease)?;
        login(&launch, until)?;
        let mut turn = Turn::default();
        let mut rollout = Rollout::default();
        let result = pump(
            launch.worker(),
            prompt.as_bytes(),
            until,
            observe,
            |data, eof| {
                // Empty non-final reads are periodic ticks, even before thread.started.
                if data.is_empty() && !eof {
                    launch.check_config()?;
                }
                turn.feed(data, eof)?;
                if let Some(id) = turn.thread_id() {
                    rollout.observe(&launch, id, eof)?;
                }
                Ok(())
            },
        );
        let (exit, stderr) = result?;
        launch.check_config()?;
        turn.finish(exit.success(), &stderr, rollout)
    }
}

fn deadline(timeout: Duration) -> Result<Instant, Failure> {
    Instant::now()
        .checked_add(timeout)
        .ok_or(Failure::InvalidLaunch)
}

fn login(launch: &Prepared<'_>, until: Instant) -> Result<(), Failure> {
    let mut stdout = Vec::new();
    let (status, stderr) = pump(
        launch.status(),
        &[],
        until,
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
        Ok(())
    } else {
        Err(Failure::LoginRequired)
    }
}

fn append(dest: &mut Vec<u8>, bytes: &[u8]) -> Result<(), Failure> {
    if dest.len() + bytes.len() > 64 * 1024 {
        return Err(Failure::OutputTooLarge);
    }
    dest.extend_from_slice(bytes);
    Ok(())
}

fn nonblocking(fd: &impl AsFd) -> Result<(), Failure> {
    let flags = fcntl_getfl(fd).map_err(|_| Failure::Io)?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK).map_err(|_| Failure::Io)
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

fn pump<G>(
    mut command: Command,
    mut input: &[u8],
    until: Instant,
    observe: impl FnOnce(u32) -> G,
    mut consume: impl FnMut(&[u8], bool) -> Result<(), Failure>,
) -> Result<(ExitStatus, Vec<u8>), Failure> {
    if Instant::now() >= until {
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
    worker.observation = Some(observe(worker.child.id()));
    let mut stdin = worker.child.stdin.take();
    let mut stdout = worker.child.stdout.take().ok_or(Failure::Io)?;
    let mut stderr = worker.child.stderr.take().ok_or(Failure::Io)?;
    nonblocking(stdin.as_ref().ok_or(Failure::Io)?)?;
    nonblocking(&stdout)?;
    nonblocking(&stderr)?;
    let mut diagnostics = Vec::new();
    let mut buf = [0u8; 32 * 1024];
    let (mut out_eof, mut err_eof) = (false, false);
    const OBSERVE_EVERY: Duration = Duration::from_millis(200);
    let mut last_tick = Instant::now();
    loop {
        let mut progress = false;
        if input.is_empty() {
            stdin.take();
        } else if let Some(pipe) = &mut stdin {
            match pipe.write(input) {
                Ok(n) => {
                    input = &input[n..];
                    progress = n > 0;
                }
                Err(e) if retry(&e) => {}
                Err(e) if e.kind() == ErrorKind::BrokenPipe => {
                    stdin.take();
                }
                Err(_) => return Err(Failure::Io),
            }
        }
        if !out_eof {
            match stdout.read(&mut buf) {
                Ok(0) => out_eof = true,
                Ok(n) => {
                    consume(&buf[..n], false)?;
                    progress = true;
                }
                Err(e) if retry(&e) => {}
                Err(_) => return Err(Failure::Io),
            }
        }
        if !err_eof {
            match stderr.read(&mut buf) {
                Ok(0) => err_eof = true,
                Ok(n) => {
                    // Drain the entire stream, retaining only the tail for classification.
                    let discard = (diagnostics.len() + n).saturating_sub(64 * 1024);
                    diagnostics.drain(..discard);
                    diagnostics.extend_from_slice(&buf[..n]);
                    progress = true;
                }
                Err(e) if retry(&e) => {}
                Err(_) => return Err(Failure::Io),
            }
        }
        worker.reap_if_done()?;
        if out_eof
            && err_eof
            && let Some(status) = worker.exit
        {
            if status.success() && !input.is_empty() {
                return Err(Failure::Io);
            }
            consume(&[], true)?;
            return Ok((status, diagnostics));
        }
        // A busy pipe must not postpone configuration checks or late rollout discovery.
        if last_tick.elapsed() >= OBSERVE_EVERY {
            consume(&[], false)?;
            last_tick = Instant::now();
        }
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Failure::Timeout);
        }
        if !progress {
            let mut fds = Vec::with_capacity(3);
            if let Some(pipe) = stdin.as_ref() {
                fds.push(PollFd::new(pipe, PollFlags::OUT));
            }
            if !out_eof {
                fds.push(PollFd::new(&stdout, PollFlags::IN));
            }
            if !err_eof {
                fds.push(PollFd::new(&stderr, PollFlags::IN));
            }
            let mut wait = remaining.min(OBSERVE_EVERY.saturating_sub(last_tick.elapsed()));
            if fds.is_empty() {
                wait = wait.min(Duration::from_millis(5));
            }
            let timeout = Timespec::try_from(wait).map_err(|_| Failure::Io)?;
            match poll(&mut fds, Some(&timeout)) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(_) => return Err(Failure::Io),
            }
        }
    }
}

fn retry(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}
