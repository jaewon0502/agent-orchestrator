//! What the engine asks of the operating system beyond files and git (DESIGN.md §27.11): the
//! background jobs, notifications and the secret store. Every system tool runs through
//! [`Commands`], so that a test records the call and starts nothing.

pub mod daemon;
pub mod notify;
pub mod process;
pub mod promote;
pub mod secrets;
pub mod setup_file;

use std::io::{self, Read as _, Seek as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// The most a system tool's answer is read.
const MAX_ANSWER: u64 = 1 << 20;

/// What a system tool answered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ran {
    /// It ended by itself, in time, with exit code 0.
    pub ok: bool,
    /// What it printed on either stream.
    pub text: String,
}

/// Runs the tools of the operating system.
pub trait Commands: Send + Sync {
    /// Run `argv` to its end, or end it with its children after `within`. `input` is all it
    /// can read: a secret goes there, never into `argv`, which any program may look at.
    fn run(&self, argv: &[&str], input: &str, within: Duration) -> Ran;

    /// The same for a tool that prints a secret: the answer never touches a disk, and what the
    /// tool complains about is left out. An answer longer than a pipe holds counts as none.
    fn secret(&self, argv: &[&str], within: Duration) -> Ran;

    /// Start `argv` in a session of its own and do not wait for it. Whether it started.
    fn leave(&self, argv: &[&str]) -> bool;
    /// Runs `argv` at this process's own terminal and waits as long as the person takes.
    fn ask(&self, argv: &[&str]) -> bool;
}

/// The real tools.
#[derive(Clone, Copy, Debug, Default)]
pub struct System;

impl Commands for System {
    fn run(&self, argv: &[&str], input: &str, within: Duration) -> Ran {
        let Some((program, args)) = argv.split_first() else {
            return Ran::default();
        };
        outcome(Command::new(program).args(args), input, within)
            .map(|(ok, bytes)| Ran {
                ok,
                text: String::from_utf8_lossy(&bytes).into_owned(),
            })
            .unwrap_or_default()
    }

    fn secret(&self, argv: &[&str], within: Duration) -> Ran {
        let Some((program, args)) = argv.split_first() else {
            return Ran::default();
        };
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        let mut printed = || {
            let mut child = command.spawn()?;
            let status = ended(&mut child, Instant::now() + within)?;
            let mut text = String::new();
            if let Some(pipe) = child.stdout.take() {
                pipe.take(MAX_ANSWER).read_to_string(&mut text)?;
            }
            let ok = status.success();
            Ok::<_, io::Error>(Ran { ok, text })
        };
        printed().unwrap_or_default()
    }

    fn ask(&self, argv: &[&str]) -> bool {
        argv.split_first().is_some_and(|(program, args)| {
            let status = Command::new(program).args(args).status();
            status.is_ok_and(|s| s.success())
        })
    }

    fn leave(&self, argv: &[&str]) -> bool {
        let Some((program, args)) = argv.split_first() else {
            return false;
        };
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: setsid is async-signal-safe and touches no memory of this process.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command.spawn().is_ok()
    }
}

/// Put `text` in the place of the file `path` with exactly `mode`. A link there is replaced,
/// never followed, and a reader sees the old text or all of the new one.
pub(crate) fn write_file(path: &Path, text: &str, mode: u32) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(text.as_bytes())?;
    file.as_file()
        .set_permissions(std::fs::Permissions::from_mode(mode))?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

/// Run `command` in a process group of its own with `input`, and give whether it succeeded and
/// what it printed on either stream. An error when it does not start or takes longer than
/// `limit`: its group is then ended.
pub(crate) fn outcome(
    command: &mut Command,
    input: &str,
    limit: Duration,
) -> io::Result<(bool, Vec<u8>)> {
    // A file, not a pipe: a long answer never blocks the tool, and a process it leaves behind
    // holds nothing open that is waited for.
    let mut out = tempfile::tempfile()?;
    command
        .stdin(if input.is_empty() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(out.try_clone()?)
        .stderr(out.try_clone()?)
        .process_group(0);
    let deadline = Instant::now() + limit;
    let mut child = loop {
        match command.spawn() {
            Ok(child) => break child,
            // Linux runs no file that is open for writing (ETXTBSY). A copy made just now can
            // still be open in a child that another thread forked and that has yet to exec.
            Err(e)
                if e.kind() == io::ErrorKind::ExecutableFileBusy && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e),
        }
    };
    if let Some(mut pipe) = child.stdin.take() {
        // Shorter than a pipe holds, so this never waits. A tool that reads none of it fails
        // by itself.
        let _ = pipe.write_all(input.as_bytes());
    }
    let status = ended(&mut child, deadline)?;
    let mut bytes = Vec::new();
    out.rewind()?;
    out.take(MAX_ANSWER).read_to_end(&mut bytes)?;
    Ok((status.success(), bytes))
}

/// Wait for `child`, which leads a process group. An error when it takes longer than `deadline`:
/// its group is then ended.
fn ended(child: &mut Child, deadline: Instant) -> io::Result<ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                if let Ok(group) = i32::try_from(child.id()) {
                    // SAFETY: the child leads this group and was not reaped, so the id is its.
                    unsafe { libc::killpg(group, libc::SIGKILL) };
                }
                let _ = child.wait();
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::{Mutex, PoisonError};

    type Answer = dyn Fn(&[&str]) -> Ran + Send + Sync;

    /// Records every call and answers as `answer` says. Nothing is started.
    pub(crate) struct Recorded {
        pub(crate) calls: Mutex<Vec<(Vec<String>, String)>>,
        answer: Box<Answer>,
    }

    impl Recorded {
        pub(crate) fn new(answer: impl Fn(&[&str]) -> Ran + Send + Sync + 'static) -> Self {
            Self {
                calls: Mutex::default(),
                answer: Box::new(answer),
            }
        }

        /// The calls since the last look, each as its words joined with spaces.
        pub(crate) fn taken(&self) -> Vec<String> {
            let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *calls)
                .into_iter()
                .map(|(argv, _)| argv.join(" "))
                .collect()
        }

        fn record(&self, argv: &[&str], input: &str) {
            self.calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((argv.iter().map(|a| (*a).to_owned()).collect(), input.into()));
        }
    }

    impl Commands for Recorded {
        fn run(&self, argv: &[&str], input: &str, _within: Duration) -> Ran {
            self.record(argv, input);
            (self.answer)(argv)
        }

        fn secret(&self, argv: &[&str], within: Duration) -> Ran {
            self.run(argv, "", within)
        }

        fn leave(&self, argv: &[&str]) -> bool {
            self.record(argv, "");
            (self.answer)(argv).ok
        }

        fn ask(&self, argv: &[&str]) -> bool {
            self.record(argv, "");
            (self.answer)(argv).ok
        }
    }

    pub(crate) fn ok(text: &str) -> Ran {
        Ran {
            ok: true,
            text: text.into(),
        }
    }

    #[test]
    fn a_tool_reads_its_input_and_one_that_hangs_is_ended() {
        let long = Duration::from_secs(20);
        let ran = System.run(&["/bin/cat"], "one line\n", long);
        assert_eq!(ran, ok("one line\n"));
        let failed = System.run(&["/bin/sh", "-c", "echo no; exit 3"], "", long);
        assert_eq!((failed.ok, failed.text.as_str()), (false, "no\n"));
        let begun = Instant::now();
        let hung = System.run(&["/bin/sleep", "60"], "", Duration::from_millis(200));
        assert_eq!(hung, Ran::default());
        assert!(begun.elapsed() < long);
        assert_eq!(System.run(&["/nonexistent/tool"], "", long), Ran::default());
    }

    #[test]
    fn a_secret_is_read_without_what_the_tool_complains_about() {
        let long = Duration::from_secs(20);
        let said = System.secret(&["/bin/sh", "-c", "echo kept; echo aside >&2"], long);
        assert_eq!(said, ok("kept\n"));
        let failed = System.secret(&["/bin/sh", "-c", "exit 44"], long);
        assert_eq!(failed, Ran::default());
        let hung = System.secret(&["/bin/sleep", "60"], Duration::from_millis(200));
        assert_eq!(hung, Ran::default());
    }
}
