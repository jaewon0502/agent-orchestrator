//! The one way the manager runs git (`Git` in `src/orch/gitops.py`, DESIGN §7.1): fixed
//! safety `-c` options, `GIT_CONFIG_GLOBAL` set to the manager's own file, no system config,
//! an environment built from scratch whose [`TRANSPORT_ENV`] leaves local paths as the only
//! transport and turns lazy fetches off, a working directory of `/`, its own session, a
//! timeout that kills the whole process group, and never a shell.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::check::{
    CommitIdentity, GitVersion, MERGE_BASE_OPTION_VERSION, MIN_GIT_VERSION,
    PATCH_ID_VERBATIM_VERSION, parse_git_version,
};
use super::killed;
use crate::pystr::py_strip;

/// Timeout of one git command unless the caller names another.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
/// Timeout of whole-repository operations (import, archive, pack copy).
pub const SLOW_TIMEOUT: Duration = Duration::from_secs(900);
/// How long to wait for a killed git to be reaped.
pub const KILL_WAIT: Duration = Duration::from_secs(5);
/// Characters of stderr a [`GitError`] keeps, from the end.
pub const STDERR_TAIL_CHARS: usize = 2000;
/// `PATH` when the manager's own is unset or empty (`envbuild.DEFAULT_PATH`).
pub const DEFAULT_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
/// Timeout of `git version` when a binary is first seen.
const VERSION_TIMEOUT: Duration = Duration::from_secs(30);

/// Passed as `-c` to every git command (§7.1): no hooks, fsmonitor, attribute or exclude
/// files from outside, no auto gc or maintenance, no signing, no submodule recursion. The
/// two `protocol` entries state the transport rule but do not enforce it: git reads a
/// `protocol.<name>.allow` before `protocol.allow`, and a repository's own config may set
/// one. [`TRANSPORT_ENV`] enforces it.
pub const SAFE_CONFIG: &[&str] = &[
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "core.attributesFile=/dev/null",
    "core.excludesFile=/dev/null",
    "core.splitIndex=false",
    "core.untrackedCache=false",
    "gc.auto=0",
    "maintenance.auto=false",
    "commit.gpgSign=false",
    "submodule.recurse=false",
    "protocol.allow=never",
    "protocol.file.allow=always",
];

/// Environment entries of every git the manager runs, through [`Git::env`] or spawned by a
/// caller itself, so that a repository's own config cannot make git run a program to fetch:
///
/// - `GIT_ALLOW_PROTOCOL=file`: local paths, `file://` URLs and bundle files (which git checks
///   as `file`) are the only transport. git puts this list over every `protocol.*` setting, so
///   a repository's config cannot reach `ext::`, ssh (and its `core.sshCommand`) or the
///   network.
/// - `GIT_NO_LAZY_FETCH=1`: a read never fetches a missing object from a promisor remote. Even
///   over `file` such a fetch runs the remote's `uploadpack`, a program the config names. The
///   manager's own repositories are never partial clones, and a person's partial clone cannot
///   reach its real origin under `file` anyway.
///
/// git reads `GIT_NO_LAZY_FETCH` from 2.44 on, newer than [`MIN_GIT_VERSION`]. Under an older
/// git a partial clone whose promisor is a `file` remote with its own `uploadpack` still makes
/// a read that misses an object run that program.
pub const TRANSPORT_ENV: &[(&str, &str)] =
    &[("GIT_ALLOW_PROTOCOL", "file"), ("GIT_NO_LAZY_FETCH", "1")];

/// Why a git command did not give a usable result, besides its exit status.
#[derive(Clone, Debug, PartialEq)]
pub enum GitNote {
    /// The command ran past its timeout; its process group was killed.
    TimedOut(Duration),
    /// git could not be started.
    SpawnFailed,
    /// A signal ended git, and this command's timeout had not passed.
    Signalled {
        signal: i32,
        /// Who sent it, where the system says so ([`killed::by`]).
        by: Option<String>,
    },
    /// A caller's own reason, in English.
    Other(String),
}

impl fmt::Display for GitNote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut(d) => write!(f, "timed out after {}s", fmt_g(d.as_secs_f64())),
            Self::SpawnFailed => f.write_str("spawn failed"),
            Self::Signalled { signal, by } => {
                write!(f, "ended by signal {signal} before its timeout")?;
                by.as_ref().map_or(Ok(()), |by| write!(f, ", sent by {by}"))
            }
            Self::Other(s) => f.write_str(s),
        }
    }
}

/// A git command failed. Carries the argv and the tail of stderr.
#[derive(Clone, Debug, PartialEq)]
pub struct GitError {
    pub argv: Vec<OsString>,
    /// The exit status; minus the signal number when a signal ended it, -9 after a
    /// timeout, -1 when it could not start.
    pub returncode: i32,
    /// The last [`STDERR_TAIL_CHARS`] characters of stderr, stripped.
    pub stderr_tail: String,
    pub note: Option<GitNote>,
}

impl GitError {
    #[must_use]
    pub fn new(argv: Vec<OsString>, returncode: i32, stderr: &[u8], note: Option<GitNote>) -> Self {
        let text = String::from_utf8_lossy(stderr);
        let n = text.chars().count();
        let tail: String = text
            .chars()
            .skip(n.saturating_sub(STDERR_TAIL_CHARS))
            .collect();
        Self {
            argv,
            returncode,
            stderr_tail: py_strip(&tail).to_owned(),
            note,
        }
    }

    /// The command ran past its timeout.
    #[must_use]
    pub fn timed_out(&self) -> bool {
        matches!(self.note, Some(GitNote::TimedOut(_)))
    }
}

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let shown: Vec<String> = display_args(&self.argv)
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        write!(
            f,
            "git failed (exit {}): {}",
            self.returncode,
            shown.join(" ")
        )?;
        if let Some(note) = &self.note {
            write!(f, " [{note}]")?;
        }
        if !self.stderr_tail.is_empty() {
            write!(f, "\n{}", self.stderr_tail)?;
        }
        Ok(())
    }
}

impl std::error::Error for GitError {}

/// The argv without the binary path and the fixed `-c` options, for messages.
#[must_use]
pub fn display_args<S: AsRef<OsStr>>(argv: &[S]) -> Vec<&OsStr> {
    let mut out = Vec::new();
    let mut skip = false;
    for a in argv.iter().skip(1) {
        let a = a.as_ref();
        if skip {
            skip = false;
            continue;
        }
        if a == "-c" {
            skip = true;
            continue;
        }
        out.push(a);
    }
    out
}

/// git cannot be used: missing, an unknown version, or older than [`MIN_GIT_VERSION`]. The
/// person is told to install a newer git.
#[derive(Debug)]
pub enum GitSetupError {
    /// No git on the search path, or the named binary is not a file.
    NotFound,
    /// `git version` printed no version; its output, stripped.
    UnknownVersion(String),
    TooOld(GitVersion),
    /// `git version` itself failed.
    Git(GitError),
}

impl fmt::Display for GitSetupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("git not found"),
            Self::UnknownVersion(out) => write!(f, "unknown git version: {out}"),
            Self::TooOld(v) => write!(
                f,
                "git {} is older than {}",
                super::fmt_version(*v),
                super::fmt_version(MIN_GIT_VERSION)
            ),
            Self::Git(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for GitSetupError {}

/// What a finished git command gave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitResult {
    pub argv: Vec<OsString>,
    pub returncode: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Options of one [`Git::run`].
#[derive(Clone, Debug)]
pub struct Run<'a> {
    pub git_dir: Option<&'a Path>,
    pub work_tree: Option<&'a Path>,
    pub index_file: Option<&'a Path>,
    /// Bytes for stdin; without them stdin is `/dev/null`.
    pub input: Option<&'a [u8]>,
    /// Exit statuses that count as success.
    pub ok: &'a [i32],
    /// The runner's own timeout when `None`.
    pub timeout: Option<Duration>,
    /// More `-c` options, after [`SAFE_CONFIG`].
    pub config: &'a [&'a str],
    /// More environment variables, over the fixed ones.
    pub env: &'a [(&'a str, &'a str)],
}

impl Default for Run<'_> {
    fn default() -> Self {
        Self {
            git_dir: None,
            work_tree: None,
            index_file: None,
            input: None,
            ok: &[0],
            timeout: None,
            config: &[],
            env: &[],
        }
    }
}

/// How to build a [`Git`].
#[derive(Clone, Debug)]
pub struct GitOptions {
    /// The git to run; found on `path` when `None`.
    pub binary: Option<PathBuf>,
    pub timeout: Duration,
    /// `PATH` for git and for finding it; the manager's own `PATH`, or [`DEFAULT_PATH`]
    /// when that is unset or empty, when `None`.
    pub path: Option<String>,
    /// Author and committer of commits that land on branches; [`CommitIdentity::manager`]
    /// when `None`.
    pub identity: Option<CommitIdentity>,
}

impl Default for GitOptions {
    fn default() -> Self {
        Self {
            binary: None,
            timeout: DEFAULT_TIMEOUT,
            path: None,
            identity: None,
        }
    }
}

static VERSIONS: LazyLock<Mutex<HashMap<PathBuf, GitVersion>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The manager's git runner. `config_global` is the manager's git config file; it becomes
/// `GIT_CONFIG_GLOBAL`, so the person's `~/.gitconfig` (credential helpers, filters,
/// signing) never applies. No `HOME`, `SSH_AUTH_SOCK` or caller `GIT_*` reaches git.
#[derive(Clone, Debug)]
pub struct Git {
    pub identity: CommitIdentity,
    pub config_global: PathBuf,
    pub path: String,
    pub binary: PathBuf,
    pub timeout: Duration,
    pub version: GitVersion,
}

impl Git {
    /// Finds git and checks its version (once per binary in this process).
    pub fn new(config_global: &Path, opts: GitOptions) -> Result<Self, GitSetupError> {
        let path = match opts.path {
            Some(p) if !p.is_empty() => p,
            _ => match std::env::var("PATH") {
                Ok(p) if !p.is_empty() => p,
                _ => DEFAULT_PATH.to_owned(),
            },
        };
        let found = match opts.binary {
            Some(b) => Some(b),
            None => which("git", &path),
        };
        let found = found
            .filter(|f| f.is_file())
            .ok_or(GitSetupError::NotFound)?;
        let mut git = Self {
            identity: opts.identity.unwrap_or_else(CommitIdentity::manager),
            config_global: absolute(config_global),
            path,
            binary: normalized(&absolute(&found)),
            timeout: opts.timeout,
            version: (0, 0, 0),
        };
        git.version = git.checked_version()?;
        Ok(git)
    }

    fn checked_version(&self) -> Result<GitVersion, GitSetupError> {
        let cached = VERSIONS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&self.binary)
            .copied();
        let v = match cached {
            Some(v) => v,
            None => {
                let res = self
                    .run(
                        &["version"],
                        &Run {
                            timeout: Some(VERSION_TIMEOUT),
                            ..Run::default()
                        },
                    )
                    .map_err(GitSetupError::Git)?;
                let v = parse_git_version(&res.stdout).ok_or_else(|| {
                    GitSetupError::UnknownVersion(
                        py_strip(&String::from_utf8_lossy(&res.stdout)).to_owned(),
                    )
                })?;
                VERSIONS
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(self.binary.clone(), v);
                v
            }
        };
        if v < MIN_GIT_VERSION {
            return Err(GitSetupError::TooOld(v));
        }
        Ok(v)
    }

    /// `merge-tree --merge-base` is there.
    #[must_use]
    pub fn has_merge_base_option(&self) -> bool {
        self.version >= MERGE_BASE_OPTION_VERSION
    }

    /// The environment git runs with: `PATH`, the C locale, git's own switches and
    /// [`TRANSPORT_ENV`]. A variable in `extra` replaces the fixed one of the same name (an
    /// empty `GIT_ALLOW_PROTOCOL` refuses every transport, local paths too).
    #[must_use]
    pub fn env(
        &self,
        index_file: Option<&Path>,
        extra: &[(&str, &str)],
    ) -> Vec<(String, OsString)> {
        let mut env: Vec<(String, OsString)> = vec![
            ("PATH".into(), self.path.clone().into()),
            ("LC_ALL".into(), "C".into()),
            ("LANG".into(), "C".into()),
            (
                "GIT_CONFIG_GLOBAL".into(),
                self.config_global.clone().into(),
            ),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("GIT_ATTR_NOSYSTEM".into(), "1".into()),
            ("GIT_TERMINAL_PROMPT".into(), "0".into()),
            ("GIT_NO_REPLACE_OBJECTS".into(), "1".into()),
            ("GIT_PAGER".into(), "cat".into()),
        ];
        env.extend(
            TRANSPORT_ENV
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).into())),
        );
        if let Some(idx) = index_file {
            env.push(("GIT_INDEX_FILE".into(), absolute(idx).into()));
        }
        for (k, v) in extra {
            match env.iter_mut().find(|(name, _)| name == k) {
                Some(slot) => slot.1 = (*v).into(),
                None => env.push(((*k).to_owned(), (*v).into())),
            }
        }
        env
    }

    /// The full argv: the binary, every safety `-c`, then `config`, the repository paths
    /// and `args`.
    #[must_use]
    pub fn argv<S: AsRef<OsStr>>(
        &self,
        args: &[S],
        git_dir: Option<&Path>,
        work_tree: Option<&Path>,
        config: &[&str],
    ) -> Vec<OsString> {
        let mut argv: Vec<OsString> = vec![self.binary.clone().into()];
        for kv in SAFE_CONFIG.iter().chain(config) {
            argv.push("-c".into());
            argv.push((*kv).into());
        }
        if let Some(d) = git_dir {
            let mut a = OsString::from("--git-dir=");
            a.push(absolute(d));
            argv.push(a);
        }
        if let Some(w) = work_tree {
            let mut a = OsString::from("--work-tree=");
            a.push(absolute(w));
            argv.push(a);
        }
        argv.extend(args.iter().map(|a| a.as_ref().to_owned()));
        argv
    }

    /// Runs git to the end and collects its output. A status outside `opts.ok` is an
    /// error; past the timeout the process group is killed and the error says so.
    pub fn run<S: AsRef<OsStr>>(&self, args: &[S], opts: &Run<'_>) -> Result<GitResult, GitError> {
        let argv = self.argv(args, opts.git_dir, opts.work_tree, opts.config);
        let env = self.env(opts.index_file, opts.env);
        let limit = opts.timeout.unwrap_or(self.timeout);
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            // "/" so a command without --git-dir never finds a repository from the
            // manager's working directory.
            .current_dir("/")
            .stdin(if opts.input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        new_session(&mut cmd);
        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return Err(GitError::new(
                    argv,
                    -1,
                    e.to_string().as_bytes(),
                    Some(GitNote::SpawnFailed),
                ));
            }
        };
        let (outcome, by) = collect(child, opts.input, limit);
        finish_run(argv, opts.ok, limit, outcome, by)
    }

    /// `git patch-id --verbatim` of a diff (`--stable` before git 2.40, which ignores
    /// whitespace): file order and line numbers do not count. Empty diff: `""`. Kept for
    /// verdicts made before [`super::content_id`].
    pub fn patch_id(&self, diff: &[u8]) -> Result<String, GitError> {
        let mode = if self.version >= PATCH_ID_VERBATIM_VERSION {
            "--verbatim"
        } else {
            "--stable"
        };
        let res = self.run(
            &["patch-id", mode],
            &Run {
                input: Some(diff),
                ..Run::default()
            },
        )?;
        Ok(res
            .stdout
            .split(|b| b" \t\n\r\x0b\x0c".contains(b))
            .find(|w| !w.is_empty())
            .map(|w| String::from_utf8_lossy(w).into_owned())
            .unwrap_or_default())
    }
}

enum Collected {
    Done {
        status: ExitStatus,
        stdout: io::Result<Vec<u8>>,
        stderr: io::Result<Vec<u8>>,
    },
    TimedOut {
        stderr: Vec<u8>,
    },
}

enum Event {
    Stdout(io::Result<Vec<u8>>),
    Stderr(io::Result<Vec<u8>>),
    Exited,
}

fn finish_run(
    argv: Vec<OsString>,
    ok: &[i32],
    limit: Duration,
    outcome: Collected,
    by: Option<String>,
) -> Result<GitResult, GitError> {
    match outcome {
        Collected::Done {
            status,
            stdout,
            stderr,
        } => {
            let rc = returncode(status);
            if !ok.contains(&rc) {
                let err_bytes = stderr.unwrap_or_default();
                return Err(GitError::new(argv, rc, &err_bytes, signalled(status, by)));
            }
            let stderr = stderr.map_err(|e| {
                GitError::new(
                    argv.clone(),
                    -1,
                    b"",
                    Some(GitNote::Other(format!("failed to read git stderr: {e}"))),
                )
            })?;
            let stdout = stdout.map_err(|e| {
                GitError::new(
                    argv.clone(),
                    -1,
                    &stderr,
                    Some(GitNote::Other(format!("failed to read git stdout: {e}"))),
                )
            })?;
            Ok(GitResult {
                argv,
                returncode: rc,
                stdout,
                stderr,
            })
        }
        Collected::TimedOut { stderr } => Err(GitError::new(
            argv,
            -9,
            &stderr,
            Some(GitNote::TimedOut(limit)),
        )),
    }
}

/// Feeds stdin and reads both pipes until git exits and closes them, or the deadline
/// passes; then kills the group and waits [`KILL_WAIT`] for what stderr held.
///
/// Observes child exit via [`wait_exited`] (`WNOWAIT`) and reaps with `child.wait()` only
/// after the loop ends, so `kill_group(pid)` can never signal a reused PID. Gives also what
/// [`killed::by`] says of the end, which is gone once the child is reaped.
fn collect(mut child: Child, input: Option<&[u8]>, limit: Duration) -> (Collected, Option<String>) {
    let pid = child.id();
    let mut by = None;
    if let (Some(mut stdin), Some(data)) = (child.stdin.take(), input) {
        let data = data.to_vec();
        // A git that exits without reading stdin closes the pipe; that is not an error.
        thread::spawn(move || {
            let _ = stdin.write_all(&data);
        });
    }
    let stdout_pipe = child
        .stdout
        .take()
        .map(|p| Box::new(p) as Box<dyn Read + Send>);
    let stderr_pipe = child
        .stderr
        .take()
        .map(|p| Box::new(p) as Box<dyn Read + Send>);
    let outcome = collect_pipes(
        stdout_pipe,
        stderr_pipe,
        move || wait_exited(pid),
        || kill_group(pid),
        |exited| {
            if exited {
                by = killed::by(pid);
                child.wait()
            } else {
                // Past KILL_WAIT without exit: kill_group will never run again, so reap
                // asynchronously without blocking the caller further.
                thread::spawn(move || {
                    let _ = child.wait();
                });
                Err(io::Error::other("child did not exit before kill wait"))
            }
        },
        limit,
    );
    (outcome, by)
}

fn collect_pipes<W, K, R>(
    stdout_pipe: Option<Box<dyn Read + Send>>,
    stderr_pipe: Option<Box<dyn Read + Send>>,
    wait_exit: W,
    mut kill: K,
    reap: R,
    limit: Duration,
) -> Collected
where
    W: FnOnce() + Send + 'static,
    K: FnMut(),
    R: FnOnce(bool) -> io::Result<ExitStatus>,
{
    let (tx, rx) = mpsc::channel::<Event>();
    let reader = |pipe: Option<Box<dyn Read + Send>>, wrap: fn(io::Result<Vec<u8>>) -> Event| {
        let tx = tx.clone();
        thread::spawn(move || {
            let mut buf = Vec::new();
            let res = match pipe {
                Some(mut p) => p.read_to_end(&mut buf).map(|_| buf),
                None => Ok(buf),
            };
            let _ = tx.send(wrap(res));
        });
    };
    reader(stdout_pipe, Event::Stdout);
    reader(stderr_pipe, Event::Stderr);
    let txw = tx.clone();
    thread::spawn(move || {
        wait_exit();
        let _ = txw.send(Event::Exited);
    });
    drop(tx);

    let (mut stdout, mut stderr, mut exited) = (None, None, false);
    let deadline = Instant::now() + limit;
    let mut timed_out = false;
    while stdout.is_none() || stderr.is_none() || !exited {
        let left = if timed_out {
            KILL_WAIT
        } else {
            deadline.saturating_duration_since(Instant::now())
        };
        match rx.recv_timeout(left) {
            Ok(Event::Stdout(r)) => stdout = Some(r),
            Ok(Event::Stderr(r)) => stderr = Some(r),
            Ok(Event::Exited) => exited = true,
            Err(RecvTimeoutError::Timeout) if !timed_out => {
                timed_out = true;
                kill();
            }
            Err(_) => break,
        }
    }
    // Reap only after the loop exits so `kill` can never target a reused PID.
    let status = reap(exited);
    if timed_out {
        return Collected::TimedOut {
            stderr: stderr.and_then(Result::ok).unwrap_or_default(),
        };
    }
    match status {
        Ok(status) => Collected::Done {
            status,
            stdout: stdout.unwrap_or_else(|| Ok(Vec::new())),
            stderr: stderr.unwrap_or_else(|| Ok(Vec::new())),
        },
        Err(_) => Collected::Done {
            status: ExitStatus::from_raw(0x7f00),
            stdout: stdout.unwrap_or_else(|| Ok(Vec::new())),
            stderr: stderr.unwrap_or_else(|| Ok(Vec::new())),
        },
    }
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

pub(super) fn returncode(status: ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| status.signal().map_or(-1, |s| -s))
}

/// The note of a git that a signal ended, for a caller that sent none.
pub(super) fn signalled(status: ExitStatus, by: Option<String>) -> Option<GitNote> {
    let signal = status.signal()?;
    Some(GitNote::Signalled { signal, by })
}

pub(super) fn kill_group(pid: u32) {
    if let Ok(pid) = libc::pid_t::try_from(pid) {
        // SAFETY: plain syscall; every git runs in its own session, so pgid == pid.
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
    }
}

pub(super) fn new_session(cmd: &mut Command) {
    // SAFETY: setsid is async-signal-safe and touches no memory of the parent.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// `Path.absolute()`: joined to the working directory, `.` and repeated slashes dropped,
/// `..` kept.
pub(crate) fn absolute(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

/// `os.path.normpath` of an absolute path: `..` taken back as well.
fn normalized(p: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(n) => out.push(n),
            _ => {}
        }
    }
    out
}

/// `shutil.which(name, path=path)`: the first entry of `path` holding an executable
/// non-directory `name`. An empty entry is the working directory.
fn which(name: &str, path: &str) -> Option<PathBuf> {
    let mut seen: Vec<&OsStr> = Vec::new();
    for dir in path.split(':') {
        let d = OsStr::from_bytes(dir.as_bytes());
        if seen.contains(&d) {
            continue;
        }
        seen.push(d);
        let cand = if dir.is_empty() {
            PathBuf::from(name)
        } else {
            Path::new(dir).join(name)
        };
        if let Ok(meta) = std::fs::metadata(&cand)
            && !meta.is_dir()
            && meta.permissions().mode() & 0o111 != 0
            && executable(&cand)
        {
            return Some(cand);
        }
    }
    None
}

fn executable(p: &Path) -> bool {
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c` is a valid NUL-terminated string for the call.
    unsafe { libc::access(c.as_ptr(), libc::X_OK) == 0 }
}

/// Python's `format(x, "g")`: six significant digits, trailing zeros dropped, exponent
/// form below 1e-4 or from 1e6.
#[must_use]
pub fn fmt_g(x: f64) -> String {
    if x == 0.0 {
        return "0".into();
    }
    if !x.is_finite() {
        return if x.is_nan() {
            "nan".into()
        } else if x > 0.0 {
            "inf".into()
        } else {
            "-inf".into()
        };
    }
    let sci = format!("{x:.5e}");
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if (-4..6).contains(&exp) {
        let decimals = usize::try_from(5 - exp).unwrap_or(0);
        let fixed = format!("{x:.decimals$}");
        trim_zeros(&fixed)
    } else {
        let m = trim_zeros(mant);
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{m}e{sign}{:02}", exp.abs())
    }
}

fn trim_zeros(s: &str) -> String {
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        s.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::gitops::lure::{Lure, Lured, MISSING, bare};

    struct PartialThenError {
        first: Option<Vec<u8>>,
    }

    impl Read for PartialThenError {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if let Some(chunk) = self.first.take() {
                let n = chunk.len().min(buf.len());
                buf[..n].copy_from_slice(&chunk[..n]);
                Ok(n)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "simulated read error",
                ))
            }
        }
    }

    struct WaitUntilReleased {
        rx: mpsc::Receiver<()>,
    }

    impl Read for WaitUntilReleased {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            let _ = self.rx.recv();
            Ok(0)
        }
    }

    #[test]
    fn stdout_read_error_after_partial_record_fails_even_on_exit_zero() {
        let record = b":100644 100644 1111111 2222222 M\0a.txt\0".to_vec();
        let outcome = collect_pipes(
            Some(Box::new(PartialThenError {
                first: Some(record),
            })),
            None,
            || {},
            || panic!("must not kill"),
            |exited| {
                assert!(exited);
                Ok(ExitStatus::from_raw(0))
            },
            Duration::from_secs(5),
        );
        let err = finish_run(
            vec![OsString::from("git"), OsString::from("diff-tree")],
            &[0],
            Duration::from_secs(5),
            outcome,
            None,
        )
        .expect_err("partial stdout read error must fail even when git exited 0");
        assert_eq!(err.returncode, -1);
        assert!(matches!(
            err.note,
            Some(GitNote::Other(ref s)) if s.contains("stdout")
        ));
    }

    #[test]
    fn stderr_read_error_fails_even_on_exit_zero() {
        let outcome = collect_pipes(
            None,
            Some(Box::new(PartialThenError { first: None })),
            || {},
            || panic!("must not kill"),
            |_| Ok(ExitStatus::from_raw(0)),
            Duration::from_secs(5),
        );
        let err = finish_run(
            vec![OsString::from("git"), OsString::from("status")],
            &[0],
            Duration::from_secs(5),
            outcome,
            None,
        )
        .expect_err("stderr read error must fail even when git exited 0");
        assert_eq!(err.returncode, -1);
        assert!(matches!(
            err.note,
            Some(GitNote::Other(ref s)) if s.contains("stderr")
        ));
    }

    #[test]
    fn timeout_kills_before_child_is_reaped() {
        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let (release_tx, release_rx) = mpsc::channel();
        let events_wait = Arc::clone(&events);
        let events_kill = Arc::clone(&events);
        let events_reap = Arc::clone(&events);

        let outcome = collect_pipes(
            Some(Box::new(WaitUntilReleased { rx: release_rx })),
            None,
            move || {
                events_wait.lock().unwrap().push("wait_exit");
            },
            move || {
                events_kill.lock().unwrap().push("kill");
                let _ = release_tx.send(());
            },
            move |exited| {
                assert!(exited);
                events_reap.lock().unwrap().push("reap");
                Ok(ExitStatus::from_raw(0))
            },
            Duration::from_millis(30),
        );
        assert!(matches!(outcome, Collected::TimedOut { .. }));
        let log = events.lock().unwrap();
        assert!(
            matches!(
                log.as_slice(),
                ["wait_exit", "kill", "reap"] | ["kill", "wait_exit", "reap"]
            ),
            "expected wait_exit and kill once each before reap, got {log:?}"
        );
    }

    /// The failure of a git that someone else ended has to name them: nothing else is left of it.
    #[test]
    fn a_git_ended_by_a_signal_of_another_process_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("git");
        crate::test_program::install(
            &fake,
            "#!/bin/sh\nfor a in \"$@\"; do last=$a; done\n\
             if [ \"$last\" = version ]; then echo 'git version 2.45.0'; exit 0; fi\n\
             /bin/kill -9 $$\nexec /bin/sleep 60\n",
        );
        let opts = GitOptions {
            binary: Some(fake),
            ..GitOptions::default()
        };
        let git = Git::new(&dir.path().join("gitconfig"), opts).unwrap();
        let streamed = git.stream(&["status"], &crate::gitops::Stream::default(), None, |_| {
            Ok::<_, GitError>(())
        });
        let ran = git.run(&["status"], &Run::default()).map(drop);
        for err in [ran, streamed].map(Result::unwrap_err) {
            assert_eq!(err.returncode, -9);
            assert!(!err.timed_out());
            let Some(GitNote::Signalled { signal: 9, by }) = &err.note else {
                panic!("{:?}", err.note);
            };
            let said = err.to_string();
            let start = "git failed (exit -9): status [ended by signal 9 before its timeout";
            assert!(said.starts_with(start), "{said}");
            if cfg!(target_os = "macos") {
                assert!(by.as_ref().unwrap().starts_with("kill["), "{by:?}");
                assert!(said.contains(", sent by kill["), "{said}");
            } else {
                assert_eq!(*by, None);
            }
        }
    }

    fn manager_git(dir: &Path) -> Git {
        Git::new(&dir.join("gitconfig"), GitOptions::default()).expect("git")
    }

    fn init_bare(git: &Git, repo: &Path) {
        git.run(
            &[
                OsStr::new("init"),
                OsStr::new("--bare"),
                OsStr::new("-q"),
                OsStr::new("--template="),
                repo.as_os_str(),
            ],
            &Run::default(),
        )
        .expect("init");
    }

    fn read_origin_head(l: &Lured, env: &[(&str, &str)]) -> GitResult {
        // With lazy fetches turned back on, rev-parse writes the missing id to the
        // `git fetch` it starts. When that fetch exits before reading it (a refused
        // transport, the promisor's program), rev-parse can die of SIGPIPE instead of
        // exiting 128. With them off, as every manager read runs, no fetch starts.
        let lazy = env.contains(&("GIT_NO_LAZY_FETCH", "0"));
        let ok: &[i32] = if lazy {
            &[0, 1, 128, -libc::SIGPIPE]
        } else {
            &[0, 1, 128]
        };
        l.git
            .run(
                &["rev-parse", "--verify", "--quiet", "origin/HEAD^{commit}"],
                &Run {
                    git_dir: Some(&l.repo),
                    ok,
                    env,
                    ..Run::default()
                },
            )
            .expect("rev-parse ran")
    }

    #[test]
    fn repository_config_cannot_make_a_read_run_a_program() {
        for lure in Lure::ALL {
            let l = bare(lure);
            if !l.checkable() {
                // git before 2.44 ignores GIT_NO_LAZY_FETCH: this lure stays open there.
                continue;
            }
            let res = read_origin_head(&l, &[]);
            assert!(!l.marker.exists(), "{lure:?}: the promisor's program ran");
            assert_ne!(res.returncode, 0, "{lure:?}: the missing commit resolved");
            assert!(res.stdout.is_empty(), "{lure:?}: {:?}", res.stdout);
            if lure.needs_another_transport() {
                // With lazy fetches on, the allowlist alone refuses the transport.
                let res = read_origin_head(&l, &[("GIT_NO_LAZY_FETCH", "0")]);
                assert!(!l.marker.exists(), "{lure:?}: the promisor's program ran");
                assert!(
                    lure.refused(&res.stderr),
                    "{lure:?}: no lazy fetch was refused: {}",
                    String::from_utf8_lossy(&res.stderr)
                );
            }
            // With lazy fetches on and the transport allowed the same read runs the program,
            // so the environment is what stopped it.
            let allowed = format!("file:{}", lure.scheme());
            read_origin_head(
                &l,
                &[
                    ("GIT_NO_LAZY_FETCH", "0"),
                    ("GIT_ALLOW_PROTOCOL", allowed.as_str()),
                ],
            );
            assert!(
                l.marker.exists(),
                "{lure:?}: the read never tried the promisor"
            );
        }
    }

    #[test]
    fn repository_config_cannot_make_a_stream_run_a_program() {
        for lure in Lure::ALL {
            let l = bare(lure);
            if !l.checkable() {
                // git before 2.44 ignores GIT_NO_LAZY_FETCH: this lure stays open there.
                continue;
            }
            let answer: Result<String, GitError> = l.git.stream(
                &["cat-file", "--batch"],
                &crate::gitops::Stream {
                    git_dir: Some(&l.repo),
                    stdin: true,
                    ..crate::gitops::Stream::default()
                },
                None,
                |pipe| {
                    let sent = pipe.stdin().and_then(|w| {
                        writeln!(w, "{MISSING}")?;
                        w.flush()
                    });
                    if let Err(e) = sent {
                        return Err(pipe.error(b"", &e.to_string()));
                    }
                    let mut line = String::new();
                    if let Err(e) = io::BufRead::read_line(pipe.stdout(), &mut line) {
                        return Err(pipe.error(b"", &e.to_string()));
                    }
                    Ok(line)
                },
            );
            assert!(!l.marker.exists(), "{lure:?}: the promisor's program ran");
            let answer = answer.expect("cat-file answered");
            assert_eq!(answer, format!("{MISSING} missing\n"), "{lure:?}");
        }
    }

    fn values<'a>(env: &'a [(String, OsString)], key: &str) -> Vec<&'a OsStr> {
        env.iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.as_os_str())
            .collect()
    }

    #[test]
    fn a_caller_value_replaces_each_transport_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let git = manager_git(dir.path());
        let env = git.env(None, &[]);
        assert_eq!(values(&env, "GIT_ALLOW_PROTOCOL"), [OsStr::new("file")]);
        assert_eq!(values(&env, "GIT_NO_LAZY_FETCH"), [OsStr::new("1")]);
        // `setup_checks::compare_source` passes an empty list so its reads never fetch.
        let env = git.env(
            None,
            &[("GIT_ALLOW_PROTOCOL", ""), ("GIT_NO_LAZY_FETCH", "0")],
        );
        assert_eq!(values(&env, "GIT_ALLOW_PROTOCOL"), [OsStr::new("")]);
        assert_eq!(values(&env, "GIT_NO_LAZY_FETCH"), [OsStr::new("0")]);
    }

    #[test]
    fn local_paths_and_bundles_are_the_transport_left() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical tmp");
        let git = manager_git(&root);
        let src = root.join("src.git");
        init_bare(&git, &src);
        let at_src = Run {
            git_dir: Some(&src),
            ..Run::default()
        };
        let line = |res: GitResult| {
            String::from_utf8(res.stdout)
                .expect("utf8")
                .trim()
                .to_owned()
        };
        let tree = line(
            git.run(
                &["mktree"],
                &Run {
                    input: Some(b"".as_slice()),
                    ..at_src.clone()
                },
            )
            .expect("mktree"),
        );
        let who = CommitIdentity::manager().env(Some(crate::gitops::FIXED_DATE));
        let who: Vec<(&str, &str)> = who.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let commit = line(
            git.run(
                &["commit-tree", "--no-gpg-sign", "-m", "one", tree.as_str()],
                &Run {
                    env: &who,
                    ..at_src.clone()
                },
            )
            .expect("commit-tree"),
        );
        git.run(&["update-ref", "refs/heads/main", commit.as_str()], &at_src)
            .expect("update-ref");
        let bundle = root.join("main.bundle");
        git.run(
            &[
                OsStr::new("bundle"),
                OsStr::new("create"),
                OsStr::new("-q"),
                bundle.as_os_str(),
                OsStr::new("main"),
            ],
            &at_src,
        )
        .expect("bundle");
        let dst = root.join("dst.git");
        init_bare(&git, &dst);
        let fetch = |from: &Path, to: &str, env: &[(&str, &str)]| {
            let spec = format!("+refs/heads/main:{to}");
            git.run(
                &[
                    OsStr::new("fetch"),
                    OsStr::new("-q"),
                    OsStr::new("--no-tags"),
                    from.as_os_str(),
                    OsStr::new(&spec),
                ],
                &Run {
                    git_dir: Some(&dst),
                    ok: &[0, 128],
                    env,
                    ..Run::default()
                },
            )
            .expect("fetch ran")
        };
        for (from, to) in [(&src, "refs/x/path"), (&bundle, "refs/x/bundle")] {
            let res = fetch(from, to, &[]);
            assert_eq!(
                res.returncode,
                0,
                "{to}: {}",
                String::from_utf8_lossy(&res.stderr)
            );
            let got = git
                .run(
                    &["rev-parse", "--verify", to],
                    &Run {
                        git_dir: Some(&dst),
                        ..Run::default()
                    },
                )
                .expect("fetched ref");
            assert_eq!(line(got), commit, "{to}");
            let none = fetch(from, &format!("{to}-none"), &[("GIT_ALLOW_PROTOCOL", "")]);
            assert_eq!(
                none.returncode, 128,
                "{to}: fetched with no transport allowed"
            );
            assert!(
                String::from_utf8_lossy(&none.stderr).contains("transport 'file' not allowed"),
                "{to}: {}",
                String::from_utf8_lossy(&none.stderr)
            );
        }
    }
}
