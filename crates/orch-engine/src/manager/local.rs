//! Local tests on a fresh copy of one immutable tree (§7.2, §8.1, §24.2): pytest here, the
//! other runners in [`stacks`]. The interpreter is operator-selected. No executable,
//! environment, or output path comes from a worker. The copy is disposable, not an OS sandbox.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CString, OsStr};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use orch_contract::MockBoundary;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::envcache::{
    self, Base, Cache, Change, Environment, Failure, Installer, Project, Recipe,
};
use super::worker_status::MissingDependency;
use crate::criteria::{self, DoneCriterion};
use crate::gitops::{Canonical, check_oid};
use crate::junit::{self, JunitReport, MAX_JUNIT_BYTES, PYTEST};
use crate::loopback::Stubs;
use crate::model::CardKind;
use crate::stacks::{Stack, Tools};
use crate::state::StatePaths;
use crate::{cards, protected};

mod stacks;
pub(super) use stacks::run_in_worktree;

const CHECK_TIMEOUT: Duration = Duration::from_secs(1800);
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const TAIL: usize = 8 * 1024;
/// Preflight results by the hash of the interpreter and its installed
/// modules, so that a manager does not repeat the pytest runs every tick.
type Probe = (Vec<String>, String);
static PROBES: Mutex<BTreeMap<[u8; 32], Probe>> = Mutex::new(BTreeMap::new());
// A full cache is emptied. The tests of one process share it, each with an interpreter of
// its own, so there it has to hold them all.
const PROBE_CACHE_MAX: usize = if cfg!(test) { 1024 } else { 16 };
/// The environment probe's stdout by interpreter path, with the paths that
/// run reported reading and their marks from just before it started. After a
/// first run there are none: marks taken afterwards could include a change
/// that the run did not see.
#[derive(Clone)]
struct Seen {
    paths: Vec<PathBuf>,
    marks: Option<Vec<Mark>>,
    stdout: Vec<u8>,
}
static SEEN: Mutex<BTreeMap<PathBuf, Seen>> = Mutex::new(BTreeMap::new());
const SEEN_CACHE_MAX: usize = if cfg!(test) { 1024 } else { 8 };
const MAX_SEEN_BYTES: u64 = 1024 * 1024;
/// `lstat` and, through a symbolic link, `stat`; `None` is a missing path.
type Stat = Option<(u64, u64, u32, u64, [i64; 4])>;
type Mark = (Stat, Stat);
/// Its stdout is evidence. The rest writes, to the file named by argv[1], what
/// that output was read from: sys.path, the site directories and their .pth
/// files, loaded module files, each distribution's metadata, and the
/// executable's directories, where pyvenv.cfg and the base are found.
const ENVIRONMENT: &str = r#"import sys
print(*sorted(sys.modules))
from importlib.metadata import distributions
print(sorted((d.name, d.version) for d in distributions()))
try:
    import os, site
    seen = {*sys.path, *site.getsitepackages()}
    for d in [d for d in seen if os.path.isdir(d)]:
        seen.update(os.path.join(d, n) for n in os.listdir(d) if n.endswith(".pth"))
    exes = {sys.executable, getattr(sys, "_base_executable", sys.executable)}
    for exe in exes | {os.path.realpath(e) for e in exes}:
        up = os.path.dirname(exe)
        for d in (up, os.path.dirname(up)):
            seen.update((exe, d, os.path.join(d, "pyvenv.cfg")))
    for m in list(sys.modules.values()):
        seen.update(getattr(m, a, None) for a in ("__file__", "__cached__"))
    seen.discard(None)
    for d in distributions():
        p = str(d._path)
        seen.update((p, os.path.join(p, "METADATA"), os.path.join(p, "PKG-INFO")))
    with open(sys.argv[1] + ".part", "wb") as f:
        f.write(b"\0".join(map(os.fsencode, [sys.executable, *sorted(seen)])))
    os.rename(sys.argv[1] + ".part", sys.argv[1])
except Exception:
    pass
"#;
/// The `sitecustomize` of a check. An editable install (`uv sync`, `pip install -e`) sends
/// imports to the person's folder: here they go to the same place in the copy, for the test
/// process and for each Python that it starts with this `PYTHONPATH`, and the environment
/// stays as it is. A path keeps its rank, so nothing in the copy comes before the standard
/// library. A module that git ignores (a version file, a built extension) is in no tree, so
/// one that the copy lacks is taken from the person's folder. A finder it does not know can
/// still load the person's code; the file `outside` then says so.
const FROM_COPY: &str = r#"import atexit, os, sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path[:] = [p for p in sys.path if os.path.abspath(p) != HERE]


def same(path, other):
    try:
        return os.path.samefile(path, other)
    except OSError:
        return False


def moved(path):
    at, rest = os.path.realpath(path), []
    while at != os.path.dirname(at) and not same(at, sys.prefix):
        if same(at, SOURCE):
            return os.path.join(COPY, *rest)
        rest.insert(0, os.path.basename(at))
        at = os.path.dirname(at)
    return path


def ignored(files):
    import subprocess

    files = {os.fsencode(os.path.realpath(at)) for at in files}
    ask = ["git", "-C", SOURCE, "check-ignore", "-z", "--stdin"]
    try:
        run = subprocess.run(
            ask, input=b"\0".join(files), stdout=subprocess.PIPE, stderr=subprocess.DEVNULL
        )
    except OSError:
        return False
    return files <= set(run.stdout.split(b"\0"))


class Ignored:
    @staticmethod
    def find_spec(name, path=None, target=None):
        from importlib.machinery import PathFinder

        places = []
        for at in sys.path if path is None else path:
            here = os.path.relpath(os.path.realpath(at), COPY)
            if here.split(os.sep)[0] != os.pardir:
                places.append(os.path.join(SOURCE, here))
        spec = PathFinder.find_spec(name, places) if places else None
        if spec and spec.has_location and ignored([spec.origin]):
            return spec


@atexit.register
def look():
    files = [getattr(m, "__dict__", {}).get("__file__") for m in list(sys.modules.values())]
    files = [at for at in files if isinstance(at, str) and moved(at) != at]
    if files and not ignored(files):
        open(os.path.join(HERE, "outside"), "w").close()


sys.path[:] = map(moved, sys.path)
sys.meta_path.append(Ignored)
tables = []
for name, module in list(sys.modules.items()):
    if name.startswith("__editable__"):  # setuptools
        tables += [getattr(module, "MAPPING", {}), getattr(module, "NAMESPACES", {})]
    elif name == "editables.redirector":  # hatchling, pdm-backend
        tables.append(module.RedirectingFinder._redirections)
for table in tables:
    for name, at in table.items():
        table[name] = moved(at) if isinstance(at, str) else [moved(p) for p in at]

own = sys.modules.pop(__name__)
try:
    import sitecustomize  # the environment's own
except ImportError as e:
    if e.name != __name__:
        raise
    sys.modules[__name__] = own
"#;
const MAX_TREE_BYTES: u64 = 1024 * 1024 * 1024;

#[derive(Clone)]
pub struct Local {
    python: PathBuf,
    identity: String,
    shadows: Vec<String>,
    tools: Tools,
    stop: Option<StatePaths>,
    /// Set once nobody waits for what the runs say.
    pub(super) over: Option<Arc<AtomicBool>>,
    /// When the runs have to be over, with the copy and the packages that each needs first.
    pub(super) by: Option<Instant>,
    source: Option<PathBuf>,
    /// How long one run may take.
    pub(super) timeout: Duration,
    /// Without one the checks see the packages of this machine.
    cache: Option<Cache>,
    /// `identity` without the services: what the packages are installed with.
    interpreter: String,
    mocks: Vec<MockBoundary>,
}

/// Only these categories cross the execution boundary. Discard raw diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    Infra,
    Invalid,
    Failed,
    /// It ran past its time.
    TimedOut,
    /// This signal, which orch did not send, ended it.
    Killed(i32),
    /// The runner is not on this machine, or not among the repository's packages.
    NoRunner,
}

impl From<io::Error> for Problem {
    fn from(_: io::Error) -> Self {
        Self::Infra
    }
}

pub struct Run {
    pub exit: i32,
    pub report: JunitReport,
}

impl Run {
    /// A new repository with no tests has a valid empty baseline (pytest 5).
    /// A red but collectable base can still be compared with a candidate.
    pub(super) fn usable_baseline(&self) -> bool {
        !matches!(self.exit, 126 | 127) && self.report.collection_errors.is_empty()
    }
}

struct CopyDir {
    _root: tempfile::TempDir,
    /// Holds `home`, `tmp` and `out`, beside the copy.
    private: PathBuf,
    work: PathBuf,
    out: File,
}

impl CopyDir {
    fn new() -> Result<Self, Problem> {
        let root = tempfile::Builder::new()
            .prefix("orch-check-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let private = fs::canonicalize(root.path())?;
        for name in ["home", "tmp", "out", "work"] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(private.join(name))?;
        }
        Ok(Self {
            _root: root,
            work: private.join("work"),
            out: File::open(private.join("out"))?,
            private,
        })
    }

    fn export(&self, git: &Canonical, tree: &str) -> Result<(), Problem> {
        check_oid(tree).map_err(|_| Problem::Invalid)?;
        if git.tree_of(tree).map_err(|_| Problem::Infra)? != tree {
            return Err(Problem::Invalid);
        }
        // Cap the sum of uncompressed blob sizes before writing the first file.
        let sizes = git
            .run(
                &["ls-tree", "-r", "--format=%(objectsize)", tree],
                Default::default(),
            )
            .map_err(|_| Problem::Infra)?;
        let mut remaining = MAX_TREE_BYTES;
        for size in std::str::from_utf8(&sizes.stdout)
            .map_err(|_| Problem::Infra)?
            .lines()
        {
            if size != "-" {
                remaining = remaining
                    .checked_sub(size.parse().map_err(|_| Problem::Infra)?)
                    .ok_or(Problem::Infra)?;
            }
        }
        // Raw blobs, preserving mode bits, gitlinks and links without honoring
        // export-ignore, export-subst, or checkout filters. The copy needs no
        // repository, so none is built and then removed.
        git.write_files(tree, &self.work)
            .map_err(|_| Problem::Infra)?;
        Ok(())
    }

    /// Write a file that is in no tree. It never replaces one that is.
    fn add(&self, path: &str, text: &str) -> Result<(), Problem> {
        let path = self.work.join(path);
        let folder = path.parent().ok_or(Problem::Invalid)?;
        fs::create_dir_all(folder)?;
        // The tree may hold a link that leads out of the copy.
        if !folder.canonicalize()?.starts_with(&self.work) {
            return Err(Problem::Invalid);
        }
        File::create_new(&path)?.write_all(text.as_bytes())?;
        Ok(())
    }

    fn junit_path(&self) -> Result<String, Problem> {
        criteria::random_junit_path(self.private.join("out").to_str().ok_or(Problem::Infra)?)
            .ok_or(Problem::Infra)
    }

    /// `program` in the copy, with its own directory first on the search path.
    fn command(&self, program: &Path) -> Result<Command, Problem> {
        let path = std::env::join_paths([
            program.parent().ok_or(Problem::Invalid)?,
            Path::new("/usr/bin"),
            Path::new("/bin"),
        ])
        .map_err(|_| Problem::Invalid)?;
        let mut cmd = Command::new(program);
        cmd.current_dir(&self.work)
            .env_clear()
            .env("PATH", path)
            .env("HOME", self.private.join("home"))
            .env("TMPDIR", self.private.join("tmp"))
            .env("LANG", "C.UTF-8")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")
            .stdin(Stdio::null())
            .process_group(0);
        Ok(cmd)
    }

    /// What the run wrote to `path` in `out`. `None` without such a file.
    fn written(&self, path: &str) -> Result<Option<Vec<u8>>, Problem> {
        let file = Path::new(path)
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or(Problem::Invalid)?;
        let name = CString::new(file).map_err(|_| Problem::Invalid)?;
        // SAFETY: the pre-spawn directory handle and single-component name
        // stay live for openat. The returned fd has a single owner.
        let fd = unsafe {
            libc::openat(
                self.out.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return if io::Error::last_os_error().kind() == io::ErrorKind::NotFound {
                Ok(None)
            } else {
                Err(Problem::Failed)
            };
        }
        // SAFETY: openat returned a valid new fd and transfers ownership here.
        let file = unsafe { File::from_raw_fd(fd) };
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.len() > MAX_JUNIT_BYTES as u64 {
            return Err(Problem::Failed);
        }
        let mut data = Vec::new();
        file.take(MAX_JUNIT_BYTES as u64 + 1)
            .read_to_end(&mut data)?;
        Ok(Some(data))
    }

    fn report(&self, path: &str, stdout: &[u8], baseline: bool) -> Result<JunitReport, Problem> {
        let data = self.written(path)?.ok_or(Problem::Failed)?;
        let mut report = junit::parse_junit(&data, Some(PYTEST), MAX_JUNIT_BYTES)
            .map_err(|_| Problem::Failed)?;
        let output = String::from_utf8_lossy(stdout);
        if !baseline && junit::pytest_output_problem(&report, &output).is_some() {
            return Err(Problem::Failed);
        }
        report.deselected = junit::pytest_deselected(&output);
        Ok(report)
    }
}

// Keep only a tail for pytest. For AST and probe data a cut must never be
// interpreted as a complete answer. Nonblocking reads also bound the wait
// when a background descendant inherits a descriptor.
struct Pipe {
    read: UnixStream,
    buf: Vec<u8>,
    limit: usize,
    cut: bool,
}

impl Pipe {
    fn new(limit: usize) -> io::Result<(Self, OwnedFd)> {
        let (read, write) = UnixStream::pair()?;
        read.set_nonblocking(true)?;
        Ok((
            Self {
                read,
                buf: Vec::new(),
                limit,
                cut: false,
            },
            OwnedFd::from(write),
        ))
    }

    fn drain(&mut self) -> io::Result<bool> {
        let mut chunk = [0; TAIL];
        for _ in 0..16 {
            match self.read.read(&mut chunk) {
                Ok(0) => return Ok(false),
                Ok(n) => {
                    if self.buf.len() + n > self.limit {
                        self.cut = true;
                        if n >= self.limit {
                            self.buf.clear();
                            self.buf.extend_from_slice(&chunk[n - self.limit..n]);
                            continue;
                        }
                        let excess = self.buf.len() + n - self.limit;
                        self.buf.drain(..excess);
                    }
                    self.buf.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }
}

/// Poll child exit without reaping so the leader PID stays pinned until after `killpg`.
pub(crate) fn child_exited(pid: u32) -> io::Result<bool> {
    loop {
        // SAFETY: an all-zero siginfo_t is valid input to waitid; WNOWAIT leaves reaping to Child::wait.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: plain syscall on our own unreaped child process.
        let r = unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                &raw mut info,
                libc::WNOHANG | libc::WEXITED | libc::WNOWAIT,
            )
        };
        if r == 0 {
            return Ok(info.si_signo != 0);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// What a change to a path or, through a link, its target alters: the inode,
/// type and mode, size, and both times to the nanosecond. ctime also moves
/// when a tool restores an old mtime. `None` when the path cannot be read.
fn mark(path: &Path) -> Option<Mark> {
    let stat = |meta: io::Result<fs::Metadata>| match meta {
        Ok(m) => Some(Some((
            m.dev(),
            m.ino(),
            m.mode(),
            m.size(),
            [m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()],
        ))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(None),
        // A file where a directory was expected, as inside a zip on sys.path.
        Err(e) if e.kind() == io::ErrorKind::NotADirectory => Some(None),
        Err(_) => None,
    };
    let link = path.symlink_metadata();
    let follow = link.as_ref().is_ok_and(|m| m.file_type().is_symlink());
    Some((
        stat(link)?,
        if follow { stat(path.metadata())? } else { None },
    ))
}

pub(crate) struct Output {
    pub exit: i32,
    pub stdout: Vec<u8>,
}

/// Run `cmd` in its own process group until it ends, `timeout` passes or `stopped` answers yes.
/// Its end by the time or by a signal that orch did not send is told apart.
/// `limit` bounds what it may print: above [`TAIL`] a longer answer is no answer. With
/// `merged`, standard error is part of that, in the order it was written.
pub(crate) fn execute(
    mut cmd: Command,
    timeout: Duration,
    limit: usize,
    merged: bool,
    stopped: &dyn Fn() -> bool,
) -> Result<Output, Problem> {
    let (mut out, stdout) = Pipe::new(limit)?;
    let (mut err, stderr) = Pipe::new(TAIL)?;
    if stopped() {
        return Err(Problem::Infra);
    }
    let stderr = if merged { stdout.try_clone()? } else { stderr };
    let mut child = cmd.stdout(stdout).stderr(stderr).spawn()?;
    let pgid = child.id() as libc::pid_t;
    drop(cmd);
    let start = Instant::now();
    let exited = (|| {
        loop {
            if stopped() {
                return Err(Problem::Infra);
            }
            if start.elapsed() >= timeout {
                return Err(Problem::TimedOut);
            }
            let busy = out.drain()? | err.drain()?;
            if out.cut && limit > TAIL {
                return Err(Problem::Failed);
            }
            if child_exited(child.id())? {
                return Ok(());
            }
            if !busy {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    })();
    // SAFETY: process_group(0) assigned this child its own process group, and
    // child_exited used WNOWAIT so the leader PID cannot have been reused yet.
    if pgid > 1 {
        unsafe {
            libc::killpg(pgid, libc::SIGKILL);
        }
    }
    let status = child.wait()?;
    exited?;
    let exit = match (status.code(), status.signal()) {
        (Some(code), _) => code,
        (None, Some(signal)) => return Err(Problem::Killed(signal)),
        (None, None) => return Err(Problem::Infra),
    };
    let drain_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < drain_deadline {
        if !(out.drain()? | err.drain()?) {
            if out.cut && limit > TAIL {
                return Err(Problem::Failed);
            }
            return Ok(Output {
                exit,
                stdout: out.buf,
            });
        }
        if out.cut && limit > TAIL {
            break;
        }
    }
    Err(Problem::Infra)
}

/// What a run says that lacked the packages of the lock file. With those of this machine it can
/// show that the tests pass. Anything else may be for want of a package, which is no fault of
/// the change, and another run may get them: the network, or a full disk.
fn decided(
    run: Result<Run, Problem>,
    lacking: bool,
    criterion: &DoneCriterion,
) -> Result<Run, Problem> {
    let passed = |run: &Run| {
        criteria::evaluate(criterion, Some(&run.report), &[], Some(run.exit.into())).passed
    };
    match run {
        Ok(run) if lacking && !passed(&run) => Err(Problem::Infra),
        Err(Problem::Failed | Problem::TimedOut | Problem::Killed(_)) if lacking => {
            Err(Problem::Infra)
        }
        run => run,
    }
}

/// Name the tests of `report` from the top of the repository, as the cards do. pytest names
/// files from its rootdir, which is a subfolder when the config it takes lies there. That
/// stays as it is, because configs, conftests and tests count on it, and is found from the
/// names: it is at or above a path of `args`, and from it they lead to files under those
/// paths. A name that leads nowhere from there stays too, as do those of the other folders
/// when several are given and only one of them has a config.
fn name_from_top(work: &Path, args: &[String], report: &mut JunitReport) {
    let paths: Vec<PathBuf> = super::pytest_collect::path_args(args)
        .map(|arg| {
            let path = Path::new(arg.split("::").next().unwrap_or_default());
            (path.components().filter(|c| *c != Component::CurDir)).collect()
        })
        .collect();
    let leads = |root: &Path, file: &str| {
        let file = root.join(file);
        paths.iter().any(|path| file.starts_with(path)) && work.join(file).exists()
    };
    let file = |id: &str| id.split("::").next().unwrap_or_default().to_owned();
    let files: BTreeSet<String> = (report.cases.iter().map(|case| file(&case.id)))
        .chain(report.collection_errors.iter().map(|id| file(id)))
        .collect();
    // Of equals the last is taken: the top of the repository, then the first path.
    let Some(root) = (paths.iter().rev())
        .flat_map(|path| path.ancestors())
        .max_by_key(|root| files.iter().filter(|file| leads(root, file)).count())
        .filter(|root| !root.as_os_str().is_empty())
        .and_then(Path::to_str)
    else {
        return;
    };
    let rename = |id: &mut String| {
        if leads(Path::new(root), &file(id)) {
            *id = format!("{root}/{id}");
        }
    };
    report.cases.iter_mut().for_each(|c| rename(&mut c.id));
    report.cases.sort_by(|a, b| a.id.cmp(&b.id));
    report.collection_errors.iter_mut().for_each(rename);
    report.collection_errors.sort();
    (report.collection_missing.iter_mut()).for_each(|(id, ..)| rename(id));
    report.collection_missing.sort();
}

impl Local {
    /// Select a trusted Python environment and verify pytest, JUnit and the
    /// imports of the local test runner against synthetic files only.
    ///
    /// # Errors
    /// Returns a refusal for a relative interpreter or an unusable environment.
    pub fn new(python: &Path) -> Result<Self, Problem> {
        Self::ended_by(python, None, None, None)
    }

    /// As [`Self::new`], with what ends the look at the environment.
    fn ended_by(
        python: &Path,
        stop: Option<StatePaths>,
        over: Option<Arc<AtomicBool>>,
        by: Option<Instant>,
    ) -> Result<Self, Problem> {
        if !python.is_absolute() {
            return Err(Problem::Invalid);
        }
        let meta = python.metadata()?;
        if !meta.is_file() || meta.mode() & 0o111 == 0 || meta.mode() & 0o022 != 0 {
            return Err(Problem::Invalid);
        }
        // Do not resolve the last symlink: the venv containing it selects pytest.
        let python = python
            .parent()
            .ok_or(Problem::Invalid)?
            .canonicalize()?
            .join(python.file_name().ok_or(Problem::Invalid)?);
        let mut local = Self {
            python,
            identity: String::new(),
            shadows: vec![],
            tools: Tools::from_env(),
            stop,
            over,
            by,
            source: None,
            timeout: CHECK_TIMEOUT,
            cache: None,
            interpreter: String::new(),
            mocks: Vec::new(),
        };
        local.probe().map_err(|_| Problem::Infra)?;
        local.interpreter = local.identity.clone();
        Ok(local)
    }

    #[must_use]
    pub fn with_stop(mut self, paths: &StatePaths) -> Self {
        self.stop = Some(paths.clone());
        self.cache = Some(Cache::of(paths));
        self
    }

    /// Look for the programs of the other runners and package managers in `tools`.
    #[must_use]
    pub(super) fn with_tools(mut self, tools: Tools) -> Self {
        self.tools = tools;
        self
    }

    /// Call the stand-ins of `mocks` in the place of the services they name. What the checks
    /// say then rests on them too.
    #[must_use]
    pub fn with_mocks(mut self, mocks: Vec<MockBoundary>) -> Self {
        if !mocks.is_empty() {
            let mut identity = Sha256::new();
            identity.update(self.identity.as_bytes());
            identity.update(json!(mocks).to_string().as_bytes());
            self.identity = crate::hex::encode(&identity.finalize());
        }
        self.mocks = mocks;
        self
    }

    /// The person's folder: what the environment has installed from it is taken from the
    /// checked tree instead.
    #[must_use]
    pub fn with_source(mut self, folder: Option<PathBuf>) -> Self {
        self.source = folder;
        self
    }

    #[must_use]
    pub fn interrupted(&self) -> bool {
        self.stop.as_ref().is_some_and(super::runtime::pending_stop)
            || (self.over.as_ref()).is_some_and(|over| over.load(Ordering::Relaxed))
    }

    fn late(&self) -> bool {
        self.by.is_some_and(|by| by <= Instant::now())
    }

    #[must_use]
    pub fn identity(&self) -> &str {
        &self.identity
    }

    #[must_use]
    pub fn shadows(&self) -> &[String] {
        &self.shadows
    }

    #[must_use]
    pub fn python(&self) -> &Path {
        &self.python
    }

    /// Where the runners other than pytest are looked for.
    #[must_use]
    pub fn tools(&self) -> &Tools {
        &self.tools
    }

    fn execute(&self, cmd: Command, timeout: Duration, limit: usize) -> Result<Output, Problem> {
        let left = |by: Instant| by.saturating_duration_since(Instant::now()).min(timeout);
        let timeout = self.by.map_or(timeout, left);
        execute(cmd, timeout, limit, false, &|| self.interrupted())
    }

    /// Execute exactly one criterion on a fresh copy of the checked tree.
    ///
    /// # Errors
    /// Malformed commands are refused. Infrastructure errors do not count as
    /// worker failures. A missing or inconsistent candidate report does. What the end by a
    /// signal or by the time limit says is for the caller to judge.
    pub fn run(
        &self,
        git: &Canonical,
        tree: &str,
        criterion: &DoneCriterion,
        baseline: bool,
    ) -> Result<Run, Problem> {
        self.run_with(git, tree, criterion, baseline, None)
    }

    /// As [`Self::run`], with one more file in the copy: its path and its text.
    pub(super) fn run_with(
        &self,
        git: &Canonical,
        tree: &str,
        criterion: &DoneCriterion,
        baseline: bool,
        extra: Option<(&str, &str)>,
    ) -> Result<Run, Problem> {
        let stack = Stack::of(&criterion.runner).ok_or(Problem::Invalid)?;
        if !cards::criterion_problems(criterion, CardKind::Chore).is_empty() {
            return Err(Problem::Invalid);
        }
        if self.late() {
            return Err(Problem::Infra);
        }
        let dir = CopyDir::new()?;
        dir.export(git, tree)?;
        if let Some((path, text)) = extra {
            dir.add(path, text)?;
        }
        if stack != Stack::Pytest {
            let found = self.packages(stack, &dir.work);
            let lacking = matches!(found, Some(Err(_)));
            if lacking && matches!(stack, Stack::Vitest | Stack::Jest) {
                // The runner is one of them.
                return Err(Problem::Infra);
            }
            let stubs = Stubs::start(&self.mocks, &dir.work)?;
            let project = Project::from(found.and_then(Result::ok)).with_stubs(&stubs);
            let stopped = || self.interrupted();
            let run = stacks::run(&dir, stack, &self.tools, &project, criterion, &stopped);
            return decided(run, lacking, criterion);
        }
        let plan =
            criteria::inject_junit(criterion, &dir.junit_path()?).map_err(|_| Problem::Invalid)?;
        let prefix = match plan.argv.first().map(String::as_str) {
            Some("pytest" | "py.test") => 1,
            Some("python" | "python3") => 3,
            _ => return Err(Problem::Invalid),
        };
        let found = self.packages(stack, &dir.work).map(|made| {
            let python = made.ok()?.python()?;
            Self::ended_by(&python, self.stop.clone(), self.over.clone(), self.by).ok()
        });
        // Where the packages of the lock file cannot be had, the person's Python may have them.
        let lacking = matches!(found, Some(None));
        let python = found
            .flatten()
            .map_or_else(|| self.python.clone(), |local| local.python);
        let stubs = Stubs::start(&self.mocks, &dir.work)?;
        let mut cmd = dir.command(&python)?;
        cmd.envs(stubs.vars().iter().cloned())
            .args(["-B", "-m", "pytest"])
            .args(&plan.argv[prefix..])
            .envs(plan.env);
        let site = dir.work.with_file_name("site");
        if let Some(source) = &self.source {
            let text = |path: &Path| {
                let path = path.to_str().ok_or(Problem::Infra)?;
                Ok::<_, Problem>(serde_json::json!(path))
            };
            let paths = format!("SOURCE, COPY = {}, {}\n", text(source)?, text(&dir.work)?);
            fs::create_dir(&site)?;
            fs::write(site.join("sitecustomize.py"), paths + FROM_COPY)?;
            cmd.env("PYTHONPATH", &site);
        }
        if self.late() {
            return Err(Problem::Infra);
        }
        let run = self.execute(cmd, self.timeout, TAIL).and_then(|output| {
            if site.join("outside").exists() {
                return Err(Problem::Infra);
            }
            let mut report = dir.report(&plan.junit_path, &output.stdout, baseline)?;
            name_from_top(&dir.work, &plan.argv[prefix..], &mut report);
            Ok(Run {
                exit: output.exit,
                report,
            })
        });
        decided(run, lacking, criterion)
    }

    /// The installed packages of the project in `work`, made now when they are not there yet
    /// (DESIGN.md §24.2). `None` for a project without a lock file, or with one of uv on a
    /// machine without uv: its packages are those of the Python that runs orch.
    pub(super) fn packages(
        &self,
        stack: Stack,
        work: &Path,
    ) -> Option<Result<Environment, Failure>> {
        let recipe = Recipe::read(stack, work)?;
        self.cache.as_ref()?;
        if recipe.installer() == Installer::Uv {
            self.tools.find("uv")?;
        }
        let stopped = || self.interrupted() || self.late();
        Some(self.install(&recipe, work, &stopped))
    }

    /// Make the environment of `recipe`, read from `folder`, when there is none.
    pub(super) fn install(
        &self,
        recipe: &Recipe,
        folder: &Path,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Environment, Failure> {
        let cache = self.cache.as_ref().ok_or(Failure { log: Vec::new() })?;
        cache.get(recipe, folder, self.base(), stopped)
    }

    /// See [`envcache::change`].
    pub(super) fn change(
        &self,
        asked: &MissingDependency,
        folder: &Path,
        within: &[String],
        stopped: &dyn Fn() -> bool,
    ) -> Result<Change, Failure> {
        envcache::change(self.base(), folder, asked, within, stopped)
    }

    fn base(&self) -> Base<'_> {
        Base {
            python: &self.python,
            identity: &self.interpreter,
            tools: &self.tools,
        }
    }

    fn probe(&mut self) -> Result<(), Problem> {
        // Measure this interpreter, never the repository's Python. The fixture
        // reports the modules visible before and after pytest adds src/ to
        // sys.path. Keep built-in protections even on a narrower installation.
        let names: BTreeSet<String> = protected::builtin_shadow_names().into_iter().collect();
        let mut identity = Sha256::new();
        identity.update(b"local-pytest-v3\0");
        identity.update(self.python.as_os_str().as_encoded_bytes());
        let meta = self.python.metadata()?;
        identity.update(meta.dev().to_le_bytes());
        identity.update(meta.ino().to_le_bytes());
        identity.update(meta.mtime().to_le_bytes());
        identity.update(meta.mtime_nsec().to_le_bytes());
        // Modules present before -m cannot be replaced by a file in the copy.
        // Include installed versions in the evidence key, never in diagnostics.
        let env = self.environment()?;
        identity.update(&env);
        let startup: BTreeSet<_> = std::str::from_utf8(&env)
            .map_err(|_| Problem::Infra)?
            .lines()
            .next()
            .ok_or(Problem::Infra)?
            .split_ascii_whitespace()
            .collect();
        // The pytest runs below depend only on what is hashed so far: this
        // interpreter file and the modules and distributions it reports.
        let key: [u8; 32] = identity.clone().finalize().into();
        let cached = PROBES
            .lock()
            .map_err(|_| Problem::Infra)?
            .get(&key)
            .cloned();
        let (shadows, identity) = match cached {
            Some(found) => found,
            None => {
                let found = self.probe_pytest(names, &startup, identity)?;
                let mut probes = PROBES.lock().map_err(|_| Problem::Infra)?;
                if probes.len() >= PROBE_CACHE_MAX {
                    probes.clear();
                }
                probes.insert(key, found.clone());
                found
            }
        };
        self.shadows = shadows;
        self.identity = identity;
        Ok(())
    }

    /// The stdout of the environment probe, without a new run while everything
    /// the last run of this interpreter read still has the marks it had just
    /// before that run started.
    fn environment(&self) -> Result<Vec<u8>, Problem> {
        let seen = SEEN
            .lock()
            .map_err(|_| Problem::Infra)?
            .get(&self.python)
            .cloned();
        let before = seen.as_ref().and_then(|s| self.marks(&s.paths));
        if let Some(s) = &seen
            && before.is_some()
            && s.marks == before
        {
            return Ok(s.stdout.clone());
        }
        let blank = CopyDir::new()?;
        let list = blank.work.with_file_name("out").join("paths");
        let mut cmd = blank.command(&self.python)?;
        cmd.args(["-I", "-B", "-c", ENVIRONMENT]).arg(&list);
        #[cfg(test)]
        tests::count_probe(&self.python);
        let env = self.execute(cmd, PROBE_TIMEOUT, 256 * 1024)?;
        if env.exit != 0 {
            return Err(Problem::Infra);
        }
        let paths = self.read_paths(&list);
        let mut cache = SEEN.lock().map_err(|_| Problem::Infra)?;
        match paths {
            Some(paths) => {
                // Marks taken after this run could postdate a change it missed.
                let marks = seen.filter(|s| s.paths == paths).and(before);
                if cache.len() >= SEEN_CACHE_MAX && !cache.contains_key(&self.python) {
                    cache.clear();
                }
                let stdout = env.stdout.clone();
                let entry = Seen {
                    paths,
                    marks,
                    stdout,
                };
                cache.insert(self.python.clone(), entry);
            }
            None => {
                cache.remove(&self.python);
            }
        }
        Ok(env.stdout)
    }

    /// The paths the environment probe listed. A wrapper may start another
    /// interpreter on each run, so only a list from this interpreter is kept.
    fn read_paths(&self, list: &Path) -> Option<Vec<PathBuf>> {
        let mut data = Vec::new();
        File::open(list)
            .ok()?
            .take(MAX_SEEN_BYTES + 1)
            .read_to_end(&mut data)
            .ok()?;
        if data.len() as u64 > MAX_SEEN_BYTES {
            return None;
        }
        let mut paths = data
            .split(|b| *b == 0)
            .map(|p| Path::new(OsStr::from_bytes(p)));
        if paths.next()? != self.python.as_path() {
            return None;
        }
        paths
            .map(|p| p.is_absolute().then(|| p.to_owned()))
            .collect()
    }

    /// Marks of this interpreter and the paths, or `None` when one cannot be read.
    fn marks(&self, paths: &[PathBuf]) -> Option<Vec<Mark>> {
        std::iter::once(self.python.as_path())
            .chain(paths.iter().map(PathBuf::as_path))
            .map(mark)
            .collect()
    }

    /// The three pytest runs of the preflight, which take most of its time.
    fn probe_pytest(
        &self,
        mut names: BTreeSet<String>,
        startup: &BTreeSet<&str>,
        mut identity: Sha256,
    ) -> Result<(Vec<String>, String), Problem> {
        for (name, config) in [
            ("pytest.ini", "[pytest]\npythonpath = src\n"),
            (
                "pyproject.toml",
                "[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
            ),
            ("pytest.toml", "[pytest]\npythonpath = [\"src\"]\n"),
        ] {
            let dir = CopyDir::new()?;
            fs::create_dir(dir.work.join("src"))?;
            fs::write(dir.work.join(name), config)?;
            fs::write(
                dir.work.join("conftest.py"),
                "import sys\ninitial = set(sys.modules)\n",
            )?;
            fs::write(
                dir.work.join("test_probe.py"),
                r#"import conftest, pytest, sys

def test_ready():
    print("\nVERSIONS", sys.version.split()[0], pytest.__version__)
    names = sys.stdlib_module_names.difference(sys.builtin_module_names)
    print("ROOT", *sorted(names.intersection(sys.modules)))
    print("SRC", *sorted(names.intersection(sys.modules).difference(conftest.initial)))

def test_red():
    assert {"a": 1} == {"a": 2}
"#,
            )?;
            let path = dir.junit_path()?;
            let mut cmd = dir.command(&self.python)?;
            cmd.args([
                "-B",
                "-m",
                "pytest",
                "-qs",
                "-p",
                "no:cacheprovider",
                "-o",
                "junit_family=xunit1",
            ])
            .arg(format!("--junitxml={path}"));
            let result = self.execute(cmd, PROBE_TIMEOUT, 64 * 1024)?;
            let report = dir.report(&path, &result.stdout, false)?;
            if result.exit != 1
                || report.passed() != 1
                || report.failed() != 1
                || report.collected() != 2
            {
                return Err(Problem::Infra);
            }
            let data = std::str::from_utf8(&result.stdout).map_err(|_| Problem::Infra)?;
            let field = |key: &str| {
                data.lines()
                    .find_map(|line| line.strip_prefix(key))
                    .ok_or(Problem::Infra)
            };
            identity.update(field("VERSIONS ")?);
            let root = field("ROOT ")?;
            if root.is_empty() {
                return Err(Problem::Infra);
            }
            names.extend(
                root.split_ascii_whitespace()
                    .filter(|n| !startup.contains(n))
                    .map(String::from),
            );
            names.extend(
                field("SRC")?
                    .split_ascii_whitespace()
                    .map(|n| format!("src/{n}")),
            );
        }
        let shadows: Vec<String> = names.into_iter().collect();
        identity.update(shadows.join("\n"));
        let identity = identity
            .finalize()
            .iter()
            .map(|v| format!("{v:02x}"))
            .collect();
        Ok((shadows, identity))
    }
}

#[cfg(test)]
#[path = "../../tests/support/pytest.rs"]
pub(crate) mod test_python;

#[cfg(test)]
pub(super) struct TestLocal {
    runner: Local,
    _python: test_python::Python,
}

#[cfg(test)]
impl std::ops::Deref for TestLocal {
    type Target = Local;

    fn deref(&self) -> &Self::Target {
        &self.runner
    }
}

#[cfg(test)]
pub(super) fn test_local() -> Option<TestLocal> {
    let python = test_python::python()?;
    Some(TestLocal {
        runner: Local::new(&python).expect("local pytest preflight"),
        _python: python,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::criteria::Expect;
    use crate::gitops::{CollectOpts, Git, GitOptions};
    use crate::test_program::install;
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};

    const PASS: &str =
        r#"<testsuite name="pytest"><testcase classname="t" name="a" file="t.py"/></testsuite>"#;

    #[test]
    fn only_original_directory_regular_single_link_bounded_reports_are_trusted() {
        let dir = CopyDir::new().unwrap();
        let path = dir.junit_path().unwrap();
        assert_ne!(path, dir.junit_path().unwrap());
        let read = || dir.report(&path, &[], false);
        assert_eq!(read(), Err(Problem::Failed));
        let real = dir.work.join("forged.xml");
        fs::write(&real, PASS).unwrap();
        symlink(&real, &path).unwrap();
        assert_eq!(read(), Err(Problem::Failed));
        fs::remove_file(&path).unwrap();
        fs::hard_link(&real, &path).unwrap();
        assert_eq!(read(), Err(Problem::Failed));
        fs::remove_file(&path).unwrap();
        File::create(&path)
            .unwrap()
            .set_len(MAX_JUNIT_BYTES as u64 + 1)
            .unwrap();
        assert_eq!(read(), Err(Problem::Failed));
        fs::remove_file(&path).unwrap();
        let out = dir.work.with_file_name("out");
        fs::rename(&out, dir.work.with_file_name("old")).unwrap();
        fs::create_dir(&out).unwrap();
        fs::write(&path, PASS).unwrap();
        assert_eq!(read(), Err(Problem::Failed));
    }

    #[test]
    fn summary_mismatch_is_fatal_only_for_candidate_runs() {
        let dir = CopyDir::new().unwrap();
        let path = dir.junit_path().unwrap();
        fs::write(&path, PASS).unwrap();
        let tail =
            b"1 passed, 3 deselected\n=== short test summary info ===\nFAILED t.py::a - boom\n";
        assert_eq!(dir.report(&path, tail, false), Err(Problem::Failed));
        assert_eq!(dir.report(&path, tail, true).unwrap().deselected, 3);
        fs::write(&path, "<not-a-report/>").unwrap();
        assert_eq!(dir.report(&path, tail, true), Err(Problem::Failed));
    }

    #[test]
    fn relative_interpreters_are_refused_and_timeout_reaps_the_child() {
        assert!(matches!(
            Local::new(Path::new("python3")),
            Err(Problem::Invalid)
        ));
        let dir = CopyDir::new().unwrap();
        let local = Local {
            python: "/bin/sleep".into(),
            identity: String::new(),
            shadows: Vec::new(),
            tools: Tools::from_env(),
            stop: None,
            over: None,
            by: None,
            source: None,
            timeout: CHECK_TIMEOUT,
            cache: None,
            interpreter: String::new(),
            mocks: Vec::new(),
        };
        let mut command = dir.command(local.python()).unwrap();
        command.arg("30");
        let before = Instant::now();
        assert!(matches!(
            local.execute(command, Duration::from_millis(60), TAIL),
            Err(Problem::TimedOut)
        ));
        assert!(before.elapsed() < Duration::from_secs(15));
    }

    #[test]
    fn a_second_preflight_of_one_interpreter_skips_the_pytest_runs() {
        let Some(python) = test_python::python() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("calls");
        let wrapper = dir.path().join("python3");
        let script = |extra: &str| {
            format!(
                "#!/bin/sh\n# {extra}\necho run >> '{}'\nexec '{}' \"$@\"\n",
                log.display(),
                python.display()
            )
        };
        install(&wrapper, &script("first"));
        let calls = || fs::read_to_string(&log).unwrap().lines().count();
        let started = Instant::now();
        let first = Local::new(&wrapper).unwrap();
        let cold = started.elapsed();
        assert_eq!(calls(), 4);
        let started = Instant::now();
        let second = Local::new(&wrapper).unwrap();
        let warm = started.elapsed();
        assert_eq!(calls(), 5);
        assert_eq!(first.identity(), second.identity());
        assert_eq!(first.shadows(), second.shadows());
        eprintln!("preflight cold {cold:?}, warm {warm:?}");
        // A wrapper may start another interpreter each time, so it is probed every time.
        Local::new(&wrapper).unwrap();
        assert_eq!(calls(), 6);
        // A changed interpreter file is measured again in full.
        std::thread::sleep(Duration::from_millis(20));
        install(&wrapper, &script("second"));
        Local::new(&wrapper).unwrap();
        assert_eq!(calls(), 10);
    }

    static PROBED: Mutex<BTreeMap<PathBuf, usize>> = Mutex::new(BTreeMap::new());

    pub(super) fn count_probe(python: &Path) {
        *PROBED.lock().unwrap().entry(python.to_owned()).or_default() += 1;
    }

    fn probes(python: &Path) -> usize {
        PROBED.lock().unwrap().get(python).copied().unwrap_or(0)
    }

    fn touch(path: &Path) {
        assert!(Command::new("touch").arg(path).status().unwrap().success());
    }

    /// A venv with its own copy of the test interpreter, which a test may
    /// change, and pytest shared through a .pth file.
    struct Venv {
        python: PathBuf,
        root: PathBuf,
        site: PathBuf,
        _dir: tempfile::TempDir,
        _base: test_python::Python,
    }

    fn private_venv() -> Option<Venv> {
        let base = test_python::python()?;
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap().join("venv");
        let made = Command::new(&*base)
            .args([
                "-I",
                "-B",
                "-c",
                concat!(
                    "import pathlib, pytest, sys, venv\n",
                    "root = pathlib.Path(sys.argv[1])\n",
                    "venv.EnvBuilder(with_pip=False, symlinks=False).create(root)\n",
                    "site = next((root/'lib').glob('python*/site-packages'))\n",
                    "packages = pathlib.Path(pytest.__file__).resolve().parents[1]\n",
                    "(site/'ci-packages.pth').write_text(str(packages) + '\\n', encoding='utf-8')\n",
                    "print(site, end='')\n"
                ),
            ])
            .arg(&root)
            .output();
        let site = match made {
            Ok(out) if out.status.success() => String::from_utf8(out.stdout).unwrap(),
            other => {
                eprintln!(
                    "skipped: cannot make a venv from {}: {other:?}",
                    base.display()
                );
                return None;
            }
        };
        Some(Venv {
            python: root.join("bin/python3"),
            root,
            site: site.into(),
            _dir: dir,
            _base: base,
        })
    }

    fn metadata(name: &str, version: &str) -> String {
        format!("Metadata-Version: 2.1\nName: {name}\nVersion: {version}\n")
    }

    #[test]
    fn an_unchanged_environment_is_reused_after_one_confirming_probe() {
        let Some(venv) = private_venv() else { return };
        let first = Local::new(&venv.python).unwrap();
        let runs = || probes(first.python());
        assert_eq!(runs(), 1);
        // The first list is marked only after its run, so one more run confirms it.
        Local::new(&venv.python).unwrap();
        assert_eq!(runs(), 2);
        for _ in 0..3 {
            let again = Local::new(&venv.python).unwrap();
            assert_eq!(again.identity(), first.identity());
            assert_eq!(again.shadows(), first.shadows());
        }
        assert_eq!(runs(), 2);
        // Outside sys.path, pyvenv.cfg selects the base installation.
        touch(&venv.root.join("pyvenv.cfg"));
        assert_eq!(
            Local::new(&venv.python).unwrap().identity(),
            first.identity()
        );
        assert_eq!(runs(), 3);
        touch(&venv.python);
        let touched = Local::new(&venv.python).unwrap();
        assert_eq!(runs(), 4);
        assert_ne!(touched.identity(), first.identity());
        Local::new(&venv.python).unwrap();
        assert_eq!(runs(), 4);
    }

    #[test]
    fn an_installed_or_edited_distribution_is_measured_again() {
        let Some(venv) = private_venv() else { return };
        let first = Local::new(&venv.python).unwrap();
        Local::new(&venv.python).unwrap();
        let runs = || probes(first.python());
        assert_eq!(runs(), 2);
        let info = venv.site.join("fake_pkg-1.0.dist-info");
        fs::create_dir(&info).unwrap();
        fs::write(info.join("METADATA"), metadata("fake-pkg", "1.0")).unwrap();
        let installed = Local::new(&venv.python).unwrap();
        assert_eq!(runs(), 3);
        assert_ne!(installed.identity(), first.identity());
        // The list grew, so one more run confirms it.
        Local::new(&venv.python).unwrap();
        Local::new(&venv.python).unwrap();
        assert_eq!(runs(), 4);
        // Rewritten in place to the same size, the file changes but no directory does.
        fs::write(info.join("METADATA"), metadata("fake-pkg", "2.0")).unwrap();
        let edited = Local::new(&venv.python).unwrap();
        assert_eq!(runs(), 5);
        assert_ne!(edited.identity(), installed.identity());
        // Two changes within one second differ only below the second.
        let pth = venv.site.join("ci-packages.pth");
        let into = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        std::thread::sleep(Duration::from_nanos(u64::from(1_000_000_000 - into)));
        touch(&pth);
        Local::new(&venv.python).unwrap();
        assert_eq!(runs(), 6);
        touch(&pth);
        assert_eq!(
            Local::new(&venv.python).unwrap().identity(),
            edited.identity()
        );
        assert_eq!(runs(), 7);
    }

    #[test]
    fn a_path_entry_that_appears_or_an_edited_startup_module_is_measured_again() {
        let Some(venv) = private_venv() else { return };
        // Entries such as pythonXY.zip are often missing, and may appear.
        let later = venv.root.with_file_name("later");
        let startup = |extra: &str| format!("import sys\nsys.path.append({later:?})\n{extra}");
        // Through a link, so only the target's own marks show an edit.
        let custom = venv.root.with_file_name("custom.py");
        fs::write(&custom, startup("")).unwrap();
        symlink(&custom, venv.site.join("sitecustomize.py")).unwrap();
        let first = Local::new(&venv.python).unwrap();
        Local::new(&venv.python).unwrap();
        let runs = || probes(first.python());
        assert_eq!(runs(), 2);
        fs::create_dir(&later).unwrap();
        assert_eq!(
            Local::new(&venv.python).unwrap().identity(),
            first.identity()
        );
        assert_eq!(runs(), 3);
        let info = later.join("late_pkg-1.0.dist-info");
        fs::create_dir(&info).unwrap();
        fs::write(info.join("METADATA"), metadata("late-pkg", "1.0")).unwrap();
        let added = Local::new(&venv.python).unwrap();
        assert_eq!(runs(), 4);
        assert_ne!(added.identity(), first.identity());
        Local::new(&venv.python).unwrap();
        assert_eq!(runs(), 5);
        // A module run at startup, rewritten in place, can import other modules.
        fs::write(&custom, startup("import json\n")).unwrap();
        let edited = Local::new(&venv.python).unwrap();
        assert_eq!(runs(), 6);
        assert_ne!(edited.identity(), added.identity());
    }

    #[test]
    fn a_change_made_while_the_probe_reads_is_seen_by_the_next_call() {
        let Some(venv) = private_venv() else { return };
        // Like an installer that finishes after the first probe has read: once, at its exit.
        let arm = venv.root.with_file_name("arm");
        let info = venv.site.join("late_pkg-1.0.dist-info");
        let hook = format!(
            concat!(
                "import atexit, os\n",
                "def late():\n",
                "    os.mkdir({info:?})\n",
                "    with open(os.path.join({info:?}, 'METADATA'), 'w') as f:\n",
                "        f.write({text:?})\n",
                "if os.path.exists({arm:?}):\n",
                "    os.remove({arm:?})\n",
                "    atexit.register(late)\n"
            ),
            info = info,
            text = metadata("late-pkg", "1.0"),
            arm = arm,
        );
        fs::write(venv.site.join("sitecustomize.py"), hook).unwrap();
        fs::write(&arm, "").unwrap();
        let first = Local::new(&venv.python).unwrap();
        assert!(info.join("METADATA").exists() && !arm.exists());
        let second = Local::new(&venv.python).unwrap();
        assert_ne!(second.identity(), first.identity());
    }

    #[test]
    fn fresh_preflight_repeats_the_same_identity_and_bounded_pipes_do_not_deadlock() {
        let Some(local) = test_local() else { return };
        let other = Local::new(local.python()).unwrap();
        assert_eq!(local.identity(), other.identity());
        let dir = CopyDir::new().unwrap();
        let mut cmd = dir.command(local.python()).unwrap();
        cmd.args([
            "-I",
            "-S",
            "-c",
            concat!(
                "import sys\n",
                "sys.stderr.buffer.write(b'e'*1048576)\n",
                "sys.stdout.buffer.write(b'o'*1048576 + b'end')"
            ),
        ]);
        let result = local.execute(cmd, PROBE_TIMEOUT, TAIL).unwrap();
        assert_eq!(result.exit, 0);
        assert_eq!(result.stdout.len(), TAIL);
        assert!(result.stdout.ends_with(b"end"));
    }

    #[test]
    fn real_pytest_gets_only_the_git_tree_and_a_private_environment() {
        let Some(local) = test_local() else { return };
        assert_eq!(local.identity().len(), 64);
        assert!(local.shadows().iter().any(|s| s == "pytest"));
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join("bare.git");
        let git = Git::new(&root.path().join("gitconfig"), GitOptions::default()).unwrap();
        git.run(
            &["init", "--bare", "-q", bare.to_str().unwrap()],
            &Default::default(),
        )
        .unwrap();
        let git = Canonical::new(git, &bare);
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join(".gitattributes"), "test_run.py export-ignore\n").unwrap();
        fs::write(
            source.join("test_run.py"),
            r#"import os
from pathlib import Path

def test_ok():
    assert not Path('.git').exists()
    assert not Path('seen').exists()
    assert Path.home().parent == Path.cwd().parent
    assert os.getenv('PYTEST_DISABLE_PLUGIN_AUTOLOAD') == '1'
    assert os.getenv('GIT_TERMINAL_PROMPT') == '0'
    assert 'ORCH_TEST_PYTHON' not in os.environ
    assert 'CARGO_MANIFEST_DIR' not in os.environ
    Path('seen').touch()

def test_red():
    assert False
"#,
        )
        .unwrap();
        let tree = git.collect_tree(&source, &CollectOpts::default()).unwrap();
        fs::remove_dir_all(&source).unwrap();
        let mut check = DoneCriterion {
            runner: PYTEST.into(),
            argv: vec!["pytest".into(), "-k".into(), "test_ok".into()],
            expect: Expect {
                tests_min: 1,
                failed: 0,
                skipped: 0,
            },
        };
        let run = local.run(&git, &tree, &check, false).unwrap();
        assert_eq!(
            (run.exit, run.report.passed(), run.report.deselected),
            (0, 1, 1)
        );
        check.argv = vec!["python3".into(), "-m".into(), "pytest".into()];
        let run = local.run(&git, &tree, &check, false).unwrap();
        assert_eq!(
            (run.exit, run.report.passed(), run.report.failed()),
            (1, 1, 1)
        );
        for arg in ["--junitxml=own.xml", "../other", "-pfoo", "-c"] {
            check.argv = vec!["pytest".into(), arg.into()];
            assert!(matches!(
                local.run(&git, &tree, &check, false),
                Err(Problem::Invalid)
            ));
        }
        let paths = StatePaths::new(root.path().to_owned());
        fs::write(paths.stop_request(), []).unwrap();
        let local = local.clone().with_stop(&paths);
        assert!(local.interrupted());
        check.argv = vec!["pytest".into(), "-k".into(), "test_ok".into()];
        assert!(matches!(
            local.run(&git, &tree, &check, false),
            Err(Problem::Infra)
        ));
    }

    /// The packages of the lock file cannot be had, and the Python of orch has only some.
    #[test]
    fn a_failure_without_the_packages_of_the_project_is_not_the_workers() {
        let Some(python) = test_python::python() else {
            return;
        };
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join("bare.git");
        let git = Git::new(&root.path().join("gitconfig"), GitOptions::default()).unwrap();
        git.run(
            &["init", "--bare", "-q", bare.to_str().unwrap()],
            &Default::default(),
        )
        .unwrap();
        let git = Canonical::new(git, &bare);
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        let state = StatePaths::new(root.path().join("state"));
        let local = Local::new(&python).unwrap().with_stop(&state);
        let criterion = Stack::Pytest.full_test();
        let run = |test: &str| {
            fs::write(source.join("test_a.py"), test).unwrap();
            let tree = git.collect_tree(&source, &CollectOpts::default()).unwrap();
            local.run(&git, &tree, &criterion, false)
        };
        let needs = "def test_needs_it():\n    import orch_no_such_package\n";
        assert_eq!(run(needs).unwrap().report.failed(), 1);
        // pip looks nowhere, so this needs no network.
        let lines = "--no-index\norch-no-such-package==1\n";
        fs::write(source.join("requirements.txt"), lines).unwrap();
        assert!(matches!(run(needs), Err(Problem::Infra)));
        let skips = "import pytest\n\ndef test_ok():\n    pass\n\n\
                     def test_needs_it():\n    pytest.importorskip('orch_no_such_package')\n";
        assert!(matches!(run(skips), Err(Problem::Infra)));
        assert_eq!(
            run("def test_ok():\n    pass\n").unwrap().report.passed(),
            1
        );
    }

    /// A Node project whose lock file asks for vitest: the check installs it and runs it.
    #[test]
    fn a_node_project_is_checked_with_the_packages_of_its_lock_file() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        install(&bin.join("node"), "#!/bin/sh\nexec /bin/sh \"$@\"\n");
        let vitest = r#"for a in "$@"; do case "$a" in --outputFile.junit=*) out="${a#*=}";; esac; done
printf '<testsuites><testsuite name="a.test.js" tests="1" failures="0" errors="0" skipped="0"><testcase classname="a.test.js" name="adds" time="0"/></testsuite></testsuites>' > "$out""#;
        install(
            &bin.join("npm"),
            &crate::manager::envcache::tests::NPM
                .replace("$HOME_OF_TEST", root.path().to_str().unwrap())
                .replace(
                    "echo \"$VITEST\"",
                    &format!("cat {}", root.path().join("vitest").display()),
                ),
        );
        fs::write(root.path().join("vitest"), vitest).unwrap();
        let bare = root.path().join("bare.git");
        let git = Git::new(&root.path().join("gitconfig"), GitOptions::default()).unwrap();
        git.run(
            &["init", "--bare", "-q", bare.to_str().unwrap()],
            &Default::default(),
        )
        .unwrap();
        let git = Canonical::new(git, &bare);
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        for (name, text) in [("package.json", "{}"), ("a.test.js", "test()\n")] {
            fs::write(source.join(name), text).unwrap();
        }
        let local = Local {
            python: "/nowhere/python".into(),
            identity: String::new(),
            shadows: Vec::new(),
            tools: Tools::new(bin.into()),
            stop: None,
            over: None,
            by: None,
            source: None,
            timeout: CHECK_TIMEOUT,
            cache: None,
            interpreter: String::new(),
            mocks: Vec::new(),
        }
        .with_stop(&StatePaths::new(root.path().join("state")));
        let criterion = Stack::Vitest.full_test();
        let run = || {
            let tree = git.collect_tree(&source, &CollectOpts::default()).unwrap();
            local.run(&git, &tree, &criterion, false)
        };
        assert!(matches!(run(), Err(Problem::NoRunner)));
        // Without its packages the project is not checked, which is no fault of the change.
        fs::write(source.join("package-lock.json"), "broken").unwrap();
        assert!(matches!(run(), Err(Problem::Infra)));
        fs::write(source.join("package-lock.json"), "{}").unwrap();
        assert_eq!(run().unwrap().report.passed(), 1);
    }

    #[test]
    fn tests_under_a_config_of_a_subfolder_keep_their_repository_paths() {
        let Some(local) = test_local() else { return };
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join("bare.git");
        let git = Git::new(&root.path().join("gitconfig"), GitOptions::default()).unwrap();
        git.run(
            &["init", "--bare", "-q", bare.to_str().unwrap()],
            &Default::default(),
        )
        .unwrap();
        let git = Canonical::new(git, &bare);
        let work = root.path().join("work");
        let write = |path: &str, text: &str| {
            let path = work.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write("backend/lib/shop.py", "PRICE = 1\n");
        write("backend/tests/data.txt", "2");
        write(
            "backend/tests/test_app.py",
            r#"import shop

def test_x(pytestconfig):
    # What a config, a conftest and a test count on.
    data = pytestconfig.rootpath / "tests/data.txt"
    assert data.is_file()
    assert shop.PRICE == int(data.read_text())

def test_slow():
    assert False
"#,
        );
        write("frontend/tests/test_page.py", "def test_y(): pass\n");
        let ids = |argv: &[&str]| {
            let tree = git.collect_tree(&work, &CollectOpts::default()).unwrap();
            let check = DoneCriterion {
                runner: PYTEST.into(),
                argv: argv.iter().map(|&arg| arg.to_owned()).collect(),
                expect: Expect {
                    tests_min: 1,
                    failed: 0,
                    skipped: 0,
                },
            };
            let run = local.run(&git, &tree, &check, false).unwrap();
            let failed = run.report.cases.iter().find(|c| c.id.ends_with("test_x"));
            let failed = failed.map(|c| c.message.as_str()).unwrap_or_default();
            assert!(failed.contains("1 == 2"), "{failed}");
            let cases = run.report.cases.into_iter();
            cases.map(|c| c.id).collect::<Vec<_>>()
        };
        for (name, config) in [
            (
                "pyproject.toml",
                "[tool.pytest.ini_options]\npythonpath = [\"lib\"]\n\
                 addopts = \"--deselect tests/test_app.py::test_slow\"\n",
            ),
            (
                "setup.cfg",
                "[tool:pytest]\npythonpath = lib\n\
                 addopts = --deselect tests/test_app.py::test_slow\n",
            ),
            (
                "tox.ini",
                "[pytest]\npythonpath = lib\n\
                 addopts = --deselect tests/test_app.py::test_slow\n",
            ),
        ] {
            let name = format!("backend/{name}");
            write(&name, config);
            assert_eq!(
                ids(&["pytest", "backend/tests/test_app.py"]),
                ["backend/tests/test_app.py::test_x"],
                "{name}"
            );
            // The config is below what these have in common, and pytest still has to find it.
            let both = ids(&["pytest", "./backend/tests", "frontend/tests/"]);
            assert_eq!(both.len(), 2, "{both:?}");
            assert_eq!(both[0], "backend/tests/test_app.py::test_x", "{name}");
            fs::remove_file(work.join(name)).unwrap();
        }
    }

    #[test]
    fn the_rootdir_of_a_report_is_told_by_the_files_it_names() {
        let work = tempfile::tempdir().unwrap();
        for path in ["a/t/test_a.py", "b/t/test_a.py", "t/test_a.py"] {
            let path = work.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        for (args, named, want) in [
            // From the top, from the folder with the config and from that of the tests.
            (vec!["a/t"], vec!["a/t/test_a.py"], vec!["a/t/test_a.py"]),
            (vec!["a/t"], vec!["t/test_a.py"], vec!["a/t/test_a.py"]),
            (
                vec!["a/t/test_a.py::test_x"],
                vec!["test_a.py"],
                vec!["a/t/test_a.py"],
            ),
            (vec!["t"], vec!["t/test_a.py"], vec!["t/test_a.py"]),
            (vec![], vec!["a/t/test_a.py"], vec!["a/t/test_a.py"]),
            // The config of the first folder is taken before that of the second.
            (
                vec!["a/t", "b/t"],
                vec!["t/test_a.py"],
                vec!["a/t/test_a.py"],
            ),
            (
                vec!["a", "t"],
                vec!["a/t/test_a.py", "t/test_a.py"],
                vec!["a/t/test_a.py", "t/test_a.py"],
            ),
            // A name that leads nowhere stays.
            (vec!["a/t"], vec!["x/test_b.py"], vec!["x/test_b.py"]),
        ] {
            let cases: String = (named.iter())
                .map(|file| {
                    let module = file.trim_end_matches(".py").replace('/', ".");
                    format!(r#"<testcase classname="{module}" name="test_x" file="{file}"/>"#)
                })
                .collect();
            let xml = format!(r#"<testsuite name="pytest">{cases}</testsuite>"#);
            let mut report =
                junit::parse_junit(xml.as_bytes(), Some(PYTEST), MAX_JUNIT_BYTES).unwrap();
            let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
            name_from_top(work.path(), &args, &mut report);
            let ids: Vec<_> = report.cases.iter().map(|c| c.id.clone()).collect();
            let want: Vec<_> = want.iter().map(|file| format!("{file}::test_x")).collect();
            assert_eq!(ids, want, "{args:?} {named:?}");
        }
    }

    #[test]
    fn an_editable_install_of_the_persons_folder_gives_way_to_the_checked_tree() {
        let Some(venv) = private_venv() else { return };
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join("bare.git");
        let git = Git::new(&root.path().join("gitconfig"), GitOptions::default()).unwrap();
        git.run(
            &["init", "--bare", "-q", bare.to_str().unwrap()],
            &Default::default(),
        )
        .unwrap();
        let source = root.path().join("source");
        git.run(
            &["init", "-q", source.to_str().unwrap()],
            &Default::default(),
        )
        .unwrap();
        let git = Canonical::new(git, &bare);
        let write = |folder: &str, value: u32| {
            let folder = root.path().join(folder);
            fs::create_dir_all(folder.join("src/pkg")).unwrap();
            fs::create_dir_all(folder.join("tests")).unwrap();
            fs::write(
                folder.join("src/pkg/__init__.py"),
                format!("VALUE = {value}\n"),
            )
            .unwrap();
            fs::write(
                folder.join("tests/test_v.py"),
                r#"import subprocess, sys
import pkg

def test_value():
    assert pkg.VALUE == 2
    code = "import pkg, sys; sys.exit(pkg.VALUE)"
    assert subprocess.run([sys.executable, "-c", code]).returncode == 2
"#,
            )
            .unwrap();
            folder
        };
        let work = write("work", 2);
        let tree = git.collect_tree(&work, &CollectOpts::default()).unwrap();
        // The person's own files, with the same tests.
        write("source", 1);
        let src = source.join("src");
        let check = DoneCriterion {
            runner: PYTEST.into(),
            argv: vec!["pytest".into(), "tests".into()],
            expect: Expect {
                tests_min: 1,
                failed: 0,
                skipped: 0,
            },
        };
        let run = |tree: &str| {
            let local = Local::new(&venv.python)
                .unwrap()
                .with_source(Some(source.clone()));
            local.run(&git, tree, &check, false)
        };
        let pth = venv.site.join("project.pth");
        // A path, as uv and hatchling write it, and then a finder, as setuptools does.
        fs::write(&pth, format!("{}\n", src.display())).unwrap();
        assert_eq!(run(&tree).ok().unwrap().report.passed(), 1);
        let finder = |table: &str| {
            format!(
                "import sys\nfrom importlib.util import spec_from_file_location as spec\n\
                 {table} = {{'pkg': {:?}}}\nclass Finder:\n    @staticmethod\n    \
                 def find_spec(name, path=None, target=None):\n        \
                 at = {table}.get(name)\n        \
                 return at and spec(name, at + '/__init__.py')\n\
                 sys.meta_path.append(Finder)\n",
                src.join("pkg")
            )
        };
        fs::write(&pth, "import __editable___project_finder\n").unwrap();
        let module = venv.site.join("__editable___project_finder.py");
        fs::write(&module, finder("MAPPING")).unwrap();
        assert_eq!(run(&tree).ok().unwrap().report.passed(), 1);
        // One that cannot be sent to the copy proves nothing about the checked tree.
        fs::write(&module, finder("OTHER")).unwrap();
        assert_eq!(run(&tree).err(), Some(Problem::Infra));

        // What a build wrote is in no tree. The person's is taken only if git ignores it: a
        // file that the checked tree should hold has to be missed.
        fs::write(&pth, format!("{}\n", src.display())).unwrap();
        fs::write(
            work.join("src/pkg/__init__.py"),
            "from ._version import VALUE\n",
        )
        .unwrap();
        fs::write(src.join("pkg/_version.py"), "VALUE = 2\n").unwrap();
        let tree = git.collect_tree(&work, &CollectOpts::default()).unwrap();
        let passes = || run(&tree).is_ok_and(|run| run.report.passed() == 1);
        assert!(!passes());
        fs::write(source.join(".gitignore"), "_version.py\n").unwrap();
        assert!(passes());
    }

    #[test]
    fn pipe_drain_keeps_tail_when_limit_is_smaller_than_chunk() {
        use std::io::Write;
        let (read, mut writer) = UnixStream::pair().unwrap();
        read.set_nonblocking(true).unwrap();
        let mut pipe = Pipe {
            read,
            buf: Vec::new(),
            limit: 4,
            cut: false,
        };
        writer.write_all(b"0123456789").unwrap();
        drop(writer);
        while pipe.drain().unwrap() {}
        assert!(pipe.cut);
        assert_eq!(pipe.buf, b"6789");
    }
}
