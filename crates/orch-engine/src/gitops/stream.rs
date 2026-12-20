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

use super::runner::{
    Git, GitError, GitNote, STDERR_TAIL_CHARS, absolute, kill_group, new_session, returncode,
    wait_exited,
};

/// How much of stderr a successful stream hands to `stderr_sink` (warnings).
const SINK_BYTES: u64 = 1 << 20;

/// Bytes of stderr a failed stream reads back, from the end: enough that its [`GitError`] keeps
/// the same last [`STDERR_TAIL_CHARS`] characters as from the whole file, however large.
///
/// Lossy UTF-8 decoding splits bytes into tokens (a character, or one replacement for an
/// invalid run) whose bytes after the first are all continuation bytes (`0x80..=0xBF`), and
/// it picks each token from the bytes at and after its start only. A cut falls inside at most
/// one token of the whole file's decoding, which ends at most three bytes later; decoding from
/// the cut turns each continuation byte before that end into one replacement and from there
/// on decodes exactly as the whole file does. So at least `4 * STDERR_TAIL_CHARS - 3` of these
/// bytes decode as in the whole file, and as a character takes at most four bytes they hold at
/// least [`STDERR_TAIL_CHARS`] characters. One byte fewer is not enough: cut one byte into a
/// four-byte character, it leaves `STDERR_TAIL_CHARS - 1` of them.
const ERR_TAIL_BYTES: u64 = 4 * STDERR_TAIL_CHARS as u64;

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
    /// More environment variables, over [`Git::env`]'s own: one of the same name replaces it.
    pub env: &'a [(&'a str, &'a str)],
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

        let env = self.env(opts.index_file, opts.env);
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
                &read_tail(&mut err_file),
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

/// The last [`ERR_TAIL_BYTES`] bytes of `f`, all of it when shorter.
fn read_tail(f: &mut File) -> Vec<u8> {
    let mut buf = Vec::new();
    let from = f
        .seek(SeekFrom::End(0))
        .map(|len| len.saturating_sub(ERR_TAIL_BYTES));
    if let Ok(from) = from
        && f.seek(SeekFrom::Start(from)).is_ok()
    {
        let _ = f.by_ref().take(ERR_TAIL_BYTES).read_to_end(&mut buf);
    }
    buf
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;

    use super::super::runner::GitOptions;
    use super::*;

    fn kept(stderr: &[u8]) -> String {
        GitError::new(Vec::new(), 1, stderr, None).stderr_tail
    }

    /// Several MiB of numbered lines of one-, two-, three- and four-byte characters.
    fn lines(bytes: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut i = 0u64;
        while out.len() < bytes {
            out.extend_from_slice(format!("warning {i}: x\u{e9}\u{4e2d}\u{1f600}\n").as_bytes());
            i += 1;
        }
        out
    }

    fn cases() -> Vec<Vec<u8>> {
        let k = usize::try_from(ERR_TAIL_BYTES).unwrap();
        let mut cases = vec![Vec::new(), b"  fatal: short\n\n".to_vec(), lines(3 << 20)];
        let mut tail = lines(3 << 20);
        tail.extend_from_slice("fatal: \u{1f600}".as_bytes());
        cases.push(tail);
        // Every width of character with the cut at every byte of it, around and far past K.
        for unit in ["x", "\u{e9}", "\u{4e2d}", "\u{1f600}"] {
            for shift in 0..4 {
                for total in [k - 1, k, k + 1, k + 4, 1 << 20] {
                    let mut b = "y".repeat(shift).into_bytes();
                    while b.len() < total {
                        b.extend_from_slice(unit.as_bytes());
                    }
                    cases.push(b.clone());
                    b.truncate(b.len() - 1);
                    cases.push(b.clone());
                    b.extend_from_slice(b" \n");
                    cases.push(b);
                }
            }
        }
        // Invalid bytes: runs of continuation bytes after a lead byte, and noise.
        let mut run = "\u{1f600}".as_bytes().to_vec();
        run.extend(std::iter::repeat_n(0x80, k + 7));
        cases.push(run);
        let mut x = 0x2545_f491_4f6c_dd1d_u64;
        let noise: Vec<u8> = (0..3 << 20)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x.to_le_bytes()[0]
            })
            .collect();
        cases.push(noise);
        cases
    }

    #[test]
    fn the_stderr_tail_read_from_the_end_is_the_tail_of_the_whole_file() {
        for (i, case) in cases().iter().enumerate() {
            let mut f = tempfile::tempfile().unwrap();
            f.write_all(case).unwrap();
            let got = read_tail(&mut f);
            assert!(
                got.len() as u64 <= ERR_TAIL_BYTES,
                "case {i}: read {}",
                got.len()
            );
            assert_eq!(kept(&got), kept(case), "case {i} of {} bytes", case.len());
        }
        // The bound is tight: one byte fewer, cut one byte into a four-byte character, differs.
        let k = usize::try_from(ERR_TAIL_BYTES).unwrap();
        let emoji = "\u{1f600}".repeat(STDERR_TAIL_CHARS + 8).into_bytes();
        assert_ne!(kept(&emoji[emoji.len() - (k - 1)..]), kept(&emoji));
    }

    #[test]
    fn a_git_that_fails_after_mibs_of_stderr_keeps_the_tail_of_all_of_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut stderr = lines(4 << 20);
        stderr.extend_from_slice("fatal: \u{4e2d}\u{1f600} end".as_bytes());
        let file = tmp.path().join("stderr");
        fs::write(&file, &stderr).unwrap();
        let fake = tmp.path().join("git");
        fs::write(
            &fake,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do last=$a; done\n\
                 if [ \"$last\" = version ]; then echo 'git version 2.45.0'; exit 0; fi\n\
                 cat '{}' >&2\nexit 3\n",
                file.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let opts = GitOptions {
            binary: Some(fake),
            ..GitOptions::default()
        };
        let git = Git::new(&tmp.path().join("gitconfig"), opts).unwrap();
        let err = git
            .stream(&["status"], &Stream::default(), None, |pipe| {
                io::copy(pipe.stdout(), &mut io::sink())
                    .map_err(|e| pipe.error(b"", &e.to_string()))
            })
            .expect_err("git exited 3");
        assert_eq!(err.returncode, 3);
        assert!(
            err.stderr_tail.ends_with("fatal: \u{4e2d}\u{1f600} end"),
            "{}",
            err.stderr_tail
        );
        assert_eq!(err.stderr_tail, kept(&stderr));
    }

    #[test]
    fn stream_env_replaces_a_runner_variable_and_adds_its_own() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = tmp.path().join("git");
        fs::write(
            &fake,
            "#!/bin/sh\nfor a in \"$@\"; do last=$a; done\n\
             if [ \"$last\" = version ]; then echo 'git version 2.45.0'; exit 0; fi\n\
             printf '%s|%s|%s|%s' \"$GIT_PAGER\" \"${GIT_ALLOW_PROTOCOL-unset}\" \
             \"${ORCH_STREAM_ONLY-unset}\" \"$LC_ALL\"\n",
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let opts = GitOptions {
            binary: Some(fake),
            ..GitOptions::default()
        };
        let git = Git::new(&tmp.path().join("gitconfig"), opts).unwrap();
        let env_of = |env: &[(&str, &str)]| {
            let opts = Stream {
                env,
                ..Stream::default()
            };
            git.stream(&["status"], &opts, None, |pipe| {
                let mut out = String::new();
                pipe.stdout()
                    .read_to_string(&mut out)
                    .map_err(|e| pipe.error(b"", &e.to_string()))?;
                Ok::<_, GitError>(out)
            })
            .unwrap()
        };
        // Whatever the runner sets for GIT_ALLOW_PROTOCOL (nothing, or an allowlist), a
        // caller's empty value must replace it, as Screen 0 relies on.
        let base_allow = git
            .env(None, &[])
            .into_iter()
            .find(|(k, _)| k == "GIT_ALLOW_PROTOCOL")
            .map_or_else(
                || "unset".to_owned(),
                |(_, v)| v.to_string_lossy().into_owned(),
            );
        assert_eq!(env_of(&[]), format!("cat|{base_allow}|unset|C"));
        let env = [
            ("GIT_PAGER", "less"),
            ("GIT_ALLOW_PROTOCOL", ""),
            ("ORCH_STREAM_ONLY", "1"),
        ];
        assert_eq!(env_of(&env), "less||1|C");
    }
}
