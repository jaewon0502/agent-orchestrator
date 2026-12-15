//! `Git.stream` of `src/orch/gitops.py`: git with stdout read as it comes (`cat-file
//! --batch`, `fast-import`, `archive`), under the same environment and safety options as
//! [`Git::run`], and a timer that kills the process group at the timeout.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use super::runner::{Git, GitError, GitNote, absolute, kill_group, new_session, returncode};

/// How much of stderr a successful stream hands to `stderr_sink` (warnings).
const SINK_BYTES: u64 = 1 << 20;

/// Options of one [`Git::stream`].
#[derive(Clone, Debug, Default)]
pub struct Stream<'a> {
    pub git_dir: Option<&'a Path>,
    pub work_tree: Option<&'a Path>,
    pub index_file: Option<&'a Path>,
    /// Give the body a pipe to git's stdin; otherwise stdin is `/dev/null`.
    pub stdin: bool,
    /// The runner's own timeout when `None`.
    pub timeout: Option<Duration>,
    /// The body may stop reading early: git is then killed and its exit status ignored.
    pub partial: bool,
    /// More `-c` options, after the safety ones.
    pub config: &'a [&'a str],
}

/// The pipes of a running git, handed to the body of [`Git::stream`].
pub struct GitPipe {
    pub argv: Vec<OsString>,
    stdin: Option<BufWriter<ChildStdin>>,
    stdout: BufReader<ChildStdout>,
}

impl GitPipe {
    /// git's stdin, buffered; flush before waiting for an answer.
    ///
    /// # Errors
    /// The stream was opened without `stdin`.
    pub fn stdin(&mut self) -> io::Result<&mut BufWriter<ChildStdin>> {
        self.stdin
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "stdin is not a pipe"))
    }

    /// git's stdout.
    pub fn stdout(&mut self) -> &mut BufReader<ChildStdout> {
        &mut self.stdout
    }

    /// A [`GitError`] about this command, for a body that read something it cannot use.
    #[must_use]
    pub fn error(&self, stderr: &[u8], note: &str) -> GitError {
        GitError::new(
            self.argv.clone(),
            -1,
            stderr,
            Some(GitNote::Other(note.to_owned())),
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Watch {
    Running,
    Done,
    Fired,
}

impl Git {
    /// Runs git and hands its pipes to `body`.
    ///
    /// stderr goes to an unnamed file next to `git_dir` (it can name an attempt's files),
    /// not to the shared temporary directory. When `body` returns, stdin is closed; git is
    /// killed when the body failed or `opts.partial` is set, and otherwise stdout is read to
    /// its end so git can finish. Past the timeout the process group is killed and the
    /// result is a timeout [`GitError`], whatever the body returned. Without `partial`, a
    /// non-zero exit status is an error with stderr's tail. After a clean run the first MiB
    /// of stderr is added to `stderr_sink`.
    ///
    /// # Errors
    /// The body's own error, or a [`GitError`] converted into its type.
    pub fn stream<S, T, E>(
        &self,
        args: &[S],
        opts: &Stream<'_>,
        stderr_sink: Option<&mut Vec<u8>>,
        body: impl FnOnce(&mut GitPipe) -> Result<T, E>,
    ) -> Result<T, E>
    where
        S: AsRef<OsStr>,
        E: From<GitError>,
    {
        let argv = self.argv(args, opts.git_dir, opts.work_tree, opts.config);
        let limit = opts.timeout.unwrap_or(self.timeout);
        let spawn_err = |e: &io::Error| {
            GitError::new(
                argv.clone(),
                -1,
                e.to_string().as_bytes(),
                Some(GitNote::SpawnFailed),
            )
        };
        let err_dir = opts.git_dir.map(|d| {
            let a = absolute(d);
            a.parent().map_or(a.clone(), Path::to_path_buf)
        });
        let mut err_file = match &err_dir {
            Some(d) => tempfile::tempfile_in(d),
            None => tempfile::tempfile(),
        }
        .map_err(|e| E::from(spawn_err(&e)))?;
        let err_out = err_file.try_clone().map_err(|e| E::from(spawn_err(&e)))?;

        let env = self.env(opts.index_file, &[]);
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .current_dir("/")
            .stdin(if opts.stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::from(err_out));
        new_session(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| E::from(spawn_err(&e)))?;
        let pid = child.id();

        let watch = Arc::new((Mutex::new(Watch::Running), Condvar::new()));
        let timer = {
            let watch = Arc::clone(&watch);
            thread::spawn(move || {
                let (lock, cv) = &*watch;
                let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                let (mut state, _) = cv
                    .wait_timeout_while(guard, limit, |s| *s == Watch::Running)
                    .unwrap_or_else(PoisonError::into_inner);
                if *state == Watch::Running {
                    *state = Watch::Fired;
                    kill_group(pid);
                }
            })
        };

        let mut pipe = GitPipe {
            argv: argv.clone(),
            stdin: child.stdin.take().map(BufWriter::new),
            stdout: BufReader::new(child.stdout.take().expect("stdout is piped")),
        };
        let outcome = body(&mut pipe);
        let clean = outcome.is_ok();
        if let Some(mut stdin) = pipe.stdin.take() {
            let _ = io::Write::flush(&mut stdin);
            drop(stdin);
        }
        if !clean || opts.partial {
            kill_group(pid);
        } else {
            // Let git finish writing (tar padding, say) before waiting.
            let _ = io::copy(&mut pipe.stdout, &mut io::sink());
        }
        // Wait without reaping, so the timer can never signal a reused pid.
        wait_exited(pid);
        {
            let (lock, cv) = &*watch;
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            if *state == Watch::Running {
                *state = Watch::Done;
            }
            cv.notify_all();
        }
        let _ = timer.join();
        let status = child.wait();
        drop(pipe);
        let fired = *watch.0.lock().unwrap_or_else(PoisonError::into_inner) == Watch::Fired;
        if fired {
            return Err(E::from(GitError::new(
                argv,
                -9,
                b"",
                Some(GitNote::TimedOut(limit)),
            )));
        }
        let value = outcome?;
        let rc = status.map_or(-1, returncode);
        if !opts.partial && rc != 0 {
            return Err(E::from(GitError::new(
                argv,
                rc,
                &read_all(&mut err_file),
                None,
            )));
        }
        if let Some(sink) = stderr_sink {
            let _ = err_file.seek(SeekFrom::Start(0));
            let _ = (&mut err_file).take(SINK_BYTES).read_to_end(sink);
        }
        Ok(value)
    }
}

fn read_all(f: &mut File) -> Vec<u8> {
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(0)).is_ok() {
        let _ = f.read_to_end(&mut buf);
    }
    buf
}

/// Blocks until the child has exited, leaving it a zombie (its pid stays taken).
pub(super) fn wait_exited(pid: u32) {
    // `id_t` is an unsigned 32-bit pid on every platform the engine builds for.
    let id: libc::id_t = pid;
    loop {
        // SAFETY: an all-zero siginfo_t is a valid value to hand to waitid, which fills it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: plain syscall on our own child; WNOWAIT leaves it to Child::wait to reap.
        let r = unsafe {
            libc::waitid(
                libc::P_PID,
                id,
                &raw mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if r == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return;
        }
    }
}
