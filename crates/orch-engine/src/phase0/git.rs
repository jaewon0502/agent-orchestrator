//! The one way Phase 0 runs git: on the person's folder for Screen 0 ([`super::folder`]) and
//! on the Seed's scratch, canonical and landing repositories ([`super::seed`]).
//!
//! Every command goes through [`Git::stream`], so it gets what every manager git gets: the
//! safety `-c` options of [`crate::gitops::SAFE_CONFIG`] (no hooks, no fsmonitor, no auto gc or
//! maintenance, local paths as the only transport), an environment built from scratch with
//! neither system nor global config (`GIT_CONFIG_GLOBAL=/dev/null`), its own session, and a
//! deadline past which its whole process group is killed and the git reaped. On top of that
//! stdout is read up to a cap, and git is killed as soon as it prints past it. stderr goes to
//! the stream's unnamed file, never a pipe, so it cannot fill and stall git; it is read back
//! only after a non-zero exit, into an error this module drops.
//!
//! [`run`] gives `None` when a command cannot start, exits non-zero, runs past its deadline or
//! prints past its cap. A command whose non-zero exit means something (`merge-base
//! --is-ancestor`, `diff --quiet`, a `--quiet` ref lookup) goes through [`outcome`] or
//! [`exit_code`] instead, which keep git's own exit code apart from a git that failed to run
//! ([`Unended`]).
//! One limit stays: a git the kernel cannot kill (stuck in uninterruptible I/O) holds the call
//! until it does exit.

use std::ffi::OsString;
use std::io::Read as _;
use std::path::Path;
use std::time::Duration;

use crate::gitops::{
    DEFAULT_TIMEOUT, Git, GitError, GitNote, GitOptions, LIST_TIMEOUT, MAX_LIST_BYTES,
    SLOW_TIMEOUT, Stream,
};

/// Deadline and stdout cap of one Phase 0 git command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Limits {
    /// Past this the command's process group is killed.
    pub timeout: Duration,
    /// Most stdout bytes the command may print; one byte more fails it.
    pub max_stdout: usize,
}

/// Stdout cap of a command that answers with one ref name, path or object id, or prints
/// nothing at all (`-q`, `--quiet`, `add`): far above `PATH_MAX` and any 40- or 64-digit id.
pub(super) const SMALL_STDOUT: usize = 64 * 1024;

/// Screen 0 ref, path and config queries on the person's folder (`rev-parse`, `symbolic-ref`,
/// `show-ref`, `config`). They read a few files under `.git`, so ten seconds runs out only on a
/// folder git cannot read (a hung network mount), and the folder query must not wait longer
/// than that.
pub(super) const REF: Limits = Limits {
    timeout: Duration::from_secs(10),
    max_stdout: SMALL_STDOUT,
};

/// Screen 0 `git status` of the person's folder: one NUL-terminated record per changed or
/// untracked path, from a walk of the whole work tree. The gitops limits of the same walk
/// (`ls-files --others` while a work tree is collected) apply: [`LIST_TIMEOUT`] and
/// [`MAX_LIST_BYTES`], room for about a million paths. Past either the dirty count is unknown.
/// Seed lists paths under them too.
pub(super) const STATUS: Limits = Limits {
    timeout: LIST_TIMEOUT,
    max_stdout: MAX_LIST_BYTES,
};

/// Seed plumbing on a ref or a few objects (`rev-parse`, `update-ref`, `merge-base`, `init`,
/// `diff --cached --quiet`); the gitops default deadline of one command. Only `rev-parse` prints,
/// one id.
pub(super) const PLUMBING: Limits = Limits {
    timeout: DEFAULT_TIMEOUT,
    max_stdout: SMALL_STDOUT,
};

/// Seed work on a whole repository (`fetch` and `clone` of its history, `checkout` of every file,
/// `add`, `commit`); the gitops deadline of whole-repository operations. All of them print
/// nothing on stdout.
pub(super) const WHOLE_REPO: Limits = Limits {
    timeout: SLOW_TIMEOUT,
    max_stdout: SMALL_STDOUT,
};

/// How one [`run`] runs.
#[derive(Clone, Copy, Debug)]
pub(super) struct Opts<'a> {
    pub limits: Limits,
    /// `--no-optional-locks`: a read never refreshes and rewrites the index.
    pub read_only: bool,
    /// More `-c` options, after the safety ones (a commit identity).
    pub config: &'a [&'a str],
    /// More environment variables, over the gitops ones: one of the same name replaces it.
    pub env: &'a [(&'a str, &'a str)],
}

/// Why a git did not run to its own end. It says nothing about the repository, and the same
/// command may well answer a moment later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unended {
    /// No git that gitops accepts was found, or it did not start.
    NotStarted,
    /// It was killed at its deadline.
    TimedOut,
    /// Somebody else's signal ended it.
    Signalled,
    /// It printed past its cap, or its output could not be read.
    Output,
}

impl Unended {
    /// `None` for a non-zero exit of git's own. Whether that is an answer is the caller's to say:
    /// each command has its own code for "no", and 128 mostly means that it failed. Git::run and
    /// Git::stream note every failure of theirs (deadline, spawn, a signal, a read, and here the
    /// stdout cap). A negative code without a note is a signal too.
    pub(crate) fn of(err: &GitError) -> Option<Self> {
        match &err.note {
            Some(GitNote::TimedOut(_)) => Some(Self::TimedOut),
            Some(GitNote::SpawnFailed) => Some(Self::NotStarted),
            Some(GitNote::Signalled { .. }) => Some(Self::Signalled),
            Some(GitNote::Other(_)) => Some(Self::Output),
            None if err.returncode > 0 => None,
            None => Some(Self::Signalled),
        }
    }

    /// The same for the event log.
    pub(crate) fn why(self) -> &'static str {
        match self {
            Self::NotStarted => "git could not be started",
            Self::TimedOut => "git ran past its time",
            Self::Signalled => "a signal ended git",
            Self::Output => "the output of git was too long or could not be read",
        }
    }
}

/// `git -C <dir> <args>` under `opts`: its stdout when it exits 0, `None` when git cannot be
/// found or started, is older than gitops accepts, exits non-zero, runs past its deadline or
/// prints past its cap.
pub(super) fn run(dir: &Path, args: &[&str], opts: Opts<'_>) -> Option<Vec<u8>> {
    outcome(dir, args, opts).ok()?.ok()
}

/// `git -C <dir> <args>` under `opts`, when git ran to its own end: `Ok(stdout)` after exit 0,
/// `Err(code)` after a non-zero exit.
///
/// # Errors
/// Why git did not run to its own end.
pub(super) fn outcome(
    dir: &Path,
    args: &[&str],
    opts: Opts<'_>,
) -> Result<Result<Vec<u8>, i32>, Unended> {
    #[cfg(test)]
    if let Some(code) = testing::exit_of(args)? {
        return Ok(Err(code));
    }
    // Git::stream runs git from `/`, so a relative `dir` is taken from the manager's working
    // directory here, as the inherited working directory used to give it.
    let dir = std::path::absolute(dir).map_err(|_| Unended::NotStarted)?;
    let git =
        Git::new(Path::new("/dev/null"), GitOptions::default()).map_err(|_| Unended::NotStarted)?;
    own_end(stdout_of(&git, &dir, args, opts))
}

/// [`stdout_of`]'s result when git ran to its own end.
fn own_end(res: Result<Vec<u8>, GitError>) -> Result<Result<Vec<u8>, i32>, Unended> {
    res.map(Ok)
        .or_else(|e| Unended::of(&e).map_or(Ok(Err(e.returncode)), Err))
}

/// The exit code of `git -C <dir> <args>` when git ran to its own end (0 included), else
/// `None`.
pub(super) fn exit_code(dir: &Path, args: &[&str], opts: Opts<'_>) -> Option<i32> {
    let ended = outcome(dir, args, opts).ok()?;
    Some(ended.err().unwrap_or(0))
}

#[cfg(not(test))]
fn deadline(limits: Limits) -> Duration {
    limits.timeout
}

/// A test may cap the deadlines of the git commands its thread runs ([`testing::cap_deadlines`]).
#[cfg(test)]
fn deadline(limits: Limits) -> Duration {
    testing::DEADLINE_CAP
        .with(std::cell::Cell::get)
        .map_or(limits.timeout, |cap| limits.timeout.min(cap))
}

fn stdout_of(git: &Git, dir: &Path, args: &[&str], opts: Opts<'_>) -> Result<Vec<u8>, GitError> {
    let mut argv: Vec<OsString> = vec!["-C".into(), dir.into()];
    if opts.read_only {
        argv.push("--no-optional-locks".into());
    }
    argv.extend(args.iter().map(OsString::from));
    let cap = opts.limits.max_stdout;
    git.stream(
        &argv,
        &Stream {
            timeout: Some(deadline(opts.limits)),
            config: opts.config,
            env: opts.env,
            ..Stream::default()
        },
        None,
        |pipe| -> Result<Vec<u8>, GitError> {
            let mut out = Vec::new();
            // One byte past the cap tells a full answer from a longer one; an error here
            // makes Git::stream kill git instead of reading it to the end.
            let keep = u64::try_from(cap).map_or(u64::MAX, |c| c.saturating_add(1));
            let read = pipe.stdout().take(keep).read_to_end(&mut out);
            read.map_err(|e| pipe.error(b"", &format!("failed to read git stdout: {e}")))?;
            if out.len() > cap {
                return Err(pipe.error(b"", &format!("stdout longer than {cap} bytes")));
            }
            Ok(out)
        },
    )
}

/// What the Phase 0 tests use to make git hang or fail, to shorten its deadlines and to look
/// for processes left behind.
#[cfg(test)]
pub(crate) mod testing {
    use std::cell::Cell;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    use crate::test_program::install;

    thread_local! {
        pub(super) static DEADLINE_CAP: Cell<Option<Duration>> = const { Cell::new(None) };
        static FAULT: Cell<Option<Fault>> = const { Cell::new(None) };
        static LOST: Cell<Option<&'static str>> = const { Cell::new(None) };
    }

    /// What happens to the gits of this thread whose arguments contain `words`.
    #[derive(Clone, Copy)]
    struct Fault {
        words: &'static str,
        /// Only the one after so many others, else each of them.
        before: Option<usize>,
        /// The exit code it ends with, else no answer in time.
        code: Option<i32>,
        /// It does its work before that.
        after: bool,
    }

    /// From now on a git whose arguments contain `words` is killed once it did its work.
    pub(crate) fn kill_after(words: &'static str) {
        FAULT.set(Some(Fault {
            words,
            before: None,
            code: Some(-9),
            after: true,
        }));
    }

    /// As [`kill_after`] for the git that moves `full_ref`, and no later one can read that ref.
    pub(crate) fn kill_after_moving(full_ref: &'static str) {
        LOST.set(Some(full_ref));
        kill_after("update-ref ");
    }

    pub(crate) fn killed_after(args: &[&str]) -> bool {
        let killed = (FAULT.get()).is_some_and(|f| f.after && args.join(" ").contains(f.words));
        if killed && let Some(full_ref) = LOST.take() {
            end_with(full_ref, 128);
        }
        killed
    }

    /// From now on no git answers this thread in time when its arguments contain `words`, on a
    /// person's folder and in a landing alike; with `None` each answers again.
    pub(crate) fn leave_unanswered(words: Option<&'static str>) {
        FAULT.set(words.map(|words| Fault {
            words,
            before: None,
            code: None,
            after: false,
        }));
    }

    /// The same for one git alone, the one after `before` others with `words`.
    pub(crate) fn leave_one_unanswered(words: &'static str, before: usize) {
        FAULT.set(Some(Fault {
            words,
            before: Some(before),
            code: None,
            after: false,
        }));
    }

    /// As [`leave_unanswered`], for a git that ends at once with exit code `code` instead.
    pub(crate) fn end_with(words: &'static str, code: i32) {
        FAULT.set(Some(Fault {
            words,
            before: None,
            code: Some(code),
            after: false,
        }));
    }

    /// As [`leave_one_unanswered`], for a git that ends at once with exit code `code` instead.
    pub(crate) fn end_one_with(words: &'static str, before: usize, code: i32) {
        FAULT.set(Some(Fault {
            words,
            before: Some(before),
            code: Some(code),
            after: false,
        }));
    }

    /// The exit code or the `Err` of a git that one of the four above names, else `None`.
    pub(crate) fn exit_of(args: &[&str]) -> Result<Option<i32>, super::Unended> {
        let Some(fault) = FAULT.get() else {
            return Ok(None);
        };
        if fault.after || !args.join(" ").contains(fault.words) {
            return Ok(None);
        }
        match fault.before {
            Some(0) => FAULT.set(None),
            Some(n) => {
                let before = Some(n - 1);
                FAULT.set(Some(Fault { before, ..fault }));
                return Ok(None);
            }
            None => {}
        }
        fault.code.map(Some).ok_or(super::Unended::TimedOut)
    }

    /// Until dropped, no git command this thread runs gets a deadline past `cap`.
    pub(in crate::phase0) struct DeadlineCap(());

    impl Drop for DeadlineCap {
        fn drop(&mut self) {
            DEADLINE_CAP.with(|c| c.set(None));
        }
    }

    pub(in crate::phase0) fn cap_deadlines(cap: Duration) -> DeadlineCap {
        DEADLINE_CAP.with(|c| c.set(Some(cap)));
        DeadlineCap(())
    }

    /// Writes `<dir>/bin/git`, a git that runs the real one (the first on this process's PATH)
    /// for every command, except while `<dir>/fault` exists: a command whose arguments contain
    /// the words in that file then exits 128, or never exits while `<dir>/hang` exists too.
    /// Every command first appends a line to `<dir>/env.log`: `allow=[<GIT_ALLOW_PROTOCOL>]
    /// lazy=[<GIT_NO_LAZY_FETCH>] <arguments>`, `unset` for a variable it did not get.
    /// Returns a PATH with the fake first, for a child process only.
    fn fake_git_on_path(dir: &Path) -> OsString {
        let path = std::env::var_os("PATH").unwrap();
        let real = std::env::split_paths(&path)
            .map(|d| d.join("git"))
            .find(|g| {
                g.metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
            .expect("a git on PATH");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let (fault, hang) = (dir.join("fault"), dir.join("hang"));
        install(
            &bin.join("git"),
            &format!(
                "#!/bin/sh\n\
                 printf 'allow=[%s] lazy=[%s] %s\\n' \"${{GIT_ALLOW_PROTOCOL-unset}}\" \
                 \"${{GIT_NO_LAZY_FETCH-unset}}\" \"$*\" >> '{log}'\n\
                 if [ -f '{fault}' ]; then\n\
                 \x20 words=$(/bin/cat '{fault}')\n\
                 \x20 case \" $* \" in *\" $words \"*)\n\
                 \x20   if [ -f '{hang}' ]; then exec /bin/sleep 30; fi\n\
                 \x20   exit 128 ;;\n\
                 \x20 esac\n\
                 fi\n\
                 exec '{real}' \"$@\"\n",
                log = dir.join("env.log").display(),
                fault = fault.display(),
                hang = hang.display(),
                real = real.display(),
            ),
        );
        let mut dirs = vec![bin];
        dirs.extend(std::env::split_paths(&path));
        std::env::join_paths(dirs).unwrap()
    }

    /// Runs the test `name` of this binary alone in a child process whose PATH starts with the
    /// fake git of [`fake_git_on_path`] in `dir`, telling it `case` ([`child_case`]); true when
    /// it passed. Only the child sees the fake.
    pub(in crate::phase0) fn run_child_test(name: &str, dir: &Path, case: &str) -> bool {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env("PATH", fake_git_on_path(dir))
            .env("ORCH_TEST_FAKE_GIT_DIR", dir)
            .env("ORCH_TEST_FAKE_GIT_CASE", case)
            .status()
            .unwrap()
            .success()
    }

    /// In a test [`run_child_test`] started: the fake git's directory and the case; `None` in
    /// an ordinary test run.
    pub(in crate::phase0) fn child_case() -> Option<(PathBuf, String)> {
        let dir = std::env::var_os("ORCH_TEST_FAKE_GIT_DIR")?;
        Some((
            PathBuf::from(dir),
            std::env::var("ORCH_TEST_FAKE_GIT_CASE").ok()?,
        ))
    }

    /// From now on the fake git in `dir` fails every command whose arguments contain `words`:
    /// it exits 128, or never exits when `hang`.
    pub(in crate::phase0) fn fail_git(dir: &Path, words: &str, hang: bool) {
        if hang {
            std::fs::write(dir.join("hang"), "").unwrap();
        }
        std::fs::write(dir.join("fault"), words).unwrap();
    }

    /// The fake git in `dir` runs the real one for every command again.
    pub(in crate::phase0) fn heal_git(dir: &Path) {
        for name in ["fault", "hang"] {
            match std::fs::remove_file(dir.join(name)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => panic!("{name}: {e}"),
                _ => {}
            }
        }
    }

    pub(in crate::phase0) fn mkfifo(path: &Path) {
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: a nul-terminated path that lives through the call.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo");
    }

    /// Until dropped, does nothing; if still alive after `after`, opens the FIFO at `path` for
    /// writing again and again for a few seconds, so a reader blocked opening it (a git that
    /// was never killed) reads end-of-file and exits instead of outliving the test.
    pub(in crate::phase0) struct ReleaseFifo {
        _stop: mpsc::Sender<()>,
    }

    pub(in crate::phase0) fn release_fifo_after(path: &Path, after: Duration) -> ReleaseFifo {
        let (tx, rx) = mpsc::channel::<()>();
        let path: PathBuf = path.to_owned();
        thread::spawn(move || {
            if rx.recv_timeout(after) != Err(mpsc::RecvTimeoutError::Timeout) {
                return;
            }
            let end = Instant::now() + Duration::from_secs(5);
            while Instant::now() < end && path.exists() {
                // O_NONBLOCK: fails at once while no reader waits, so the loop never blocks.
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&path);
                thread::sleep(Duration::from_millis(50));
            }
        });
        ReleaseFifo { _stop: tx }
    }

    /// Live processes (zombies aside) whose command line names `needle`, waiting up to five
    /// seconds for killed ones to go.
    pub(in crate::phase0) fn running_with(needle: &Path) -> Vec<String> {
        let needle = needle.to_string_lossy().into_owned();
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let out = Command::new("ps")
                .args(["-A", "-ww", "-o", "stat=,command="])
                .output()
                .unwrap();
            let left: Vec<String> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| l.contains(&needle) && !l.trim_start().starts_with('Z'))
                .map(str::to_owned)
                .collect();
            if left.is_empty() || Instant::now() >= end {
                return left;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Instant;

    use super::*;
    use crate::test_program::install;

    /// A git that answers `version` like a real one and runs `body` for any other command.
    fn fake_git(dir: &Path, body: &str) -> Git {
        let path = dir.join("git");
        install(
            &path,
            &format!(
                "#!/bin/sh\nfor a in \"$@\"; do last=$a; done\n\
                 if [ \"$last\" = version ]; then echo 'git version 2.45.0'; exit 0; fi\n{body}\n"
            ),
        );
        let opts = GitOptions {
            binary: Some(path),
            ..GitOptions::default()
        };
        Git::new(Path::new("/dev/null"), opts).unwrap()
    }

    fn opts(limits: Limits) -> Opts<'static> {
        Opts {
            limits,
            read_only: true,
            config: &[],
            env: &[],
        }
    }

    fn pid_in(path: &Path) -> libc::pid_t {
        fs::read_to_string(path).unwrap().trim().parse().unwrap()
    }

    /// The pid names a process, a zombie included.
    fn exists(pid: libc::pid_t) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[test]
    fn a_git_that_never_exits_is_killed_with_its_children_at_the_deadline() {
        let tmp = tempfile::tempdir().unwrap();
        let leader = tmp.path().join("leader.pid");
        let child = tmp.path().join("child.pid");
        // A child that holds stdout open too, then the git itself turns into a long sleep.
        let git = fake_git(
            tmp.path(),
            &format!(
                "echo $$ > '{}'\n/bin/sleep 30 &\necho $! > '{}'\nexec /bin/sleep 30",
                leader.display(),
                child.display()
            ),
        );
        let limits = Limits {
            timeout: Duration::from_secs(1),
            max_stdout: SMALL_STDOUT,
        };
        let started = Instant::now();
        let err = stdout_of(&git, tmp.path(), &["status"], opts(limits))
            .expect_err("a git that never exits must fail");
        let took = started.elapsed();
        assert!(err.timed_out(), "{err}");
        assert!(
            took >= limits.timeout && took < limits.timeout + Duration::from_secs(8),
            "returned after {took:?}"
        );
        // The killed git was reaped, so not even a zombie is left, and its child died with it.
        assert!(!exists(pid_in(&leader)), "the killed git is still there");
        let child = pid_in(&child);
        let end = Instant::now() + Duration::from_secs(5);
        while exists(child) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!exists(child), "the git's own child outlived it");
    }

    #[test]
    fn stdout_up_to_the_cap_passes_and_past_it_fails_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("stdout");
        let git = fake_git(tmp.path(), &format!("exec /bin/cat '{}'", file.display()));
        let limits = Limits {
            timeout: Duration::from_secs(30),
            max_stdout: 1000,
        };
        let run = || stdout_of(&git, tmp.path(), &["status"], opts(limits));

        fs::write(&file, [b'x'; 1000]).unwrap();
        assert_eq!(run().unwrap(), [b'x'; 1000]);

        fs::write(&file, [b'x'; 1001]).unwrap();
        let err = run().expect_err("one byte past the cap must fail");
        assert!(!err.timed_out(), "{err}");

        // Far more than a pipe holds: git is killed at the cap, not left until the deadline.
        fs::write(&file, vec![b'x'; 4 << 20]).unwrap();
        let started = Instant::now();
        let err = run().expect_err("output past the cap must fail");
        assert!(!err.timed_out(), "{err}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_git_that_prints_without_end_is_killed_at_the_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let git = fake_git(
            tmp.path(),
            "while :; do echo 0123456789abcdef0123456789abcdef0123456789abcdef; done",
        );
        let limits = Limits {
            timeout: Duration::from_secs(5),
            max_stdout: SMALL_STDOUT,
        };
        let started = Instant::now();
        let err = stdout_of(&git, tmp.path(), &["status"], opts(limits))
            .expect_err("endless output must fail");
        assert!(
            !err.timed_out(),
            "stopped by the deadline, not the cap: {err}"
        );
        assert!(started.elapsed() < limits.timeout);
        assert_eq!(testing::running_with(tmp.path()), Vec::<String>::new());
    }

    #[test]
    fn exit_codes_are_git_own_and_a_git_that_did_not_end_by_itself_says_why() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = |name: &str, body: &str| {
            let dir = tmp.path().join(name);
            fs::create_dir_all(&dir).unwrap();
            fake_git(&dir, body)
        };
        let limits = Limits {
            timeout: Duration::from_secs(30),
            max_stdout: 4,
        };
        let end = |git: &Git, limits: Limits| {
            own_end(stdout_of(git, tmp.path(), &["diff"], opts(limits)))
        };
        let code = tmp.path().join("code");
        let exits = fake("exits", &format!("exit $(/bin/cat '{}')", code.display()));
        for (c, want) in [
            ("0", Ok(Ok(Vec::new()))),
            ("1", Ok(Err(1))),
            ("128", Ok(Err(128))),
        ] {
            fs::write(&code, c).unwrap();
            assert_eq!(end(&exits, limits), want, "exit {c}");
        }

        let capped = fake("capped", "echo 12345; exit 1");
        assert_eq!(end(&capped, limits), Err(Unended::Output));
        let signalled = fake("signalled", "kill -9 $$");
        assert_eq!(end(&signalled, limits), Err(Unended::Signalled));
        let hung = fake("hung", "exec /bin/sleep 30");
        let short = Limits {
            timeout: Duration::from_millis(300),
            ..limits
        };
        assert_eq!(end(&hung, short), Err(Unended::TimedOut));
        let unstarted = fake("unstarted", "exit 0");
        fs::remove_file(tmp.path().join("unstarted/git")).unwrap();
        assert_eq!(end(&unstarted, limits), Err(Unended::NotStarted));

        // The real git: `diff --cached --quiet` exits 1 for staged changes, and a `--quiet`
        // lookup of a missing ref exits 1.
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let write = Opts {
            limits: PLUMBING,
            read_only: false,
            config: &[],
            env: &[],
        };
        assert!(run(&repo, &["init", "-q", "-b", "main"], write).is_some());
        let quiet = ["diff", "--cached", "--quiet"];
        assert_eq!(exit_code(&repo, &quiet, opts(PLUMBING)), Some(0));
        fs::write(repo.join("a.txt"), "a\n").unwrap();
        assert!(run(&repo, &["add", "a.txt"], write).is_some());
        assert_eq!(exit_code(&repo, &quiet, opts(PLUMBING)), Some(1));
        let head = ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"];
        assert_eq!(outcome(&repo, &head, opts(PLUMBING)), Ok(Err(1)));
        assert_eq!(run(&repo, &head, opts(PLUMBING)), None);

        // A thread's deadline cap shortens its deadlines until it is dropped.
        {
            let _cap = testing::cap_deadlines(Duration::from_millis(50));
            assert_eq!(deadline(PLUMBING), Duration::from_millis(50));
        }
        assert_eq!(deadline(PLUMBING), PLUMBING.timeout);
    }

    #[test]
    fn a_real_git_gives_its_stdout_and_a_failing_one_none() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let write = Opts {
            limits: PLUMBING,
            read_only: false,
            config: &[],
            env: &[],
        };
        assert!(run(&repo, &["init", "-q", "-b", "main"], write).is_some());
        let top = run(&repo, &["rev-parse", "--show-toplevel"], opts(REF)).unwrap();
        assert_eq!(
            Path::new(String::from_utf8(top).unwrap().trim_end()),
            repo.canonicalize().unwrap()
        );
        assert_eq!(
            run(&repo, &["rev-parse", "--verify", "HEAD"], opts(REF)),
            None
        );
    }
}
