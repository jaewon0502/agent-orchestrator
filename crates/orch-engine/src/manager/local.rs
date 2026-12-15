//! Local pytest on a fresh copy of one immutable tree (§7.2, §8.1, §24.2).
//! The interpreter is operator-selected. No executable, environment, or output
//! path comes from a worker. The copy is disposable, not an OS sandbox.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::criteria::{self, DoneCriterion};
use crate::gitops::{Canonical, check_oid};
use crate::junit::{self, JunitReport, MAX_JUNIT_BYTES, PYTEST};
use crate::model::CardKind;
use crate::state::StatePaths;
use crate::{cards, protected};

const CHECK_TIMEOUT: Duration = Duration::from_secs(1800);
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
const TAIL: usize = 8 * 1024;
/// The engine's whole-module Python checks (PORTING.md §6.1 (나)), run by `python_checks`.
const PYTHON_CHECKS: &str = include_str!("python_checks.py");
/// Preflight results by the hash of the interpreter and its installed
/// modules, so that a manager does not repeat the pytest runs every tick.
type Probe = (Vec<String>, String);
static PROBES: Mutex<BTreeMap<[u8; 32], Probe>> = Mutex::new(BTreeMap::new());
const PROBE_CACHE_MAX: usize = 16;
const MAX_TREE_BYTES: u64 = 1024 * 1024 * 1024;

#[derive(Clone)]
pub struct Local {
    python: PathBuf,
    identity: String,
    shadows: Vec<String>,
    stop: Option<StatePaths>,
}

/// Only these categories cross the execution boundary. Discard raw diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    Infra,
    Invalid,
    Failed,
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

    fn junit_path(&self) -> Result<String, Problem> {
        criteria::random_junit_path(
            self.work
                .with_file_name("out")
                .to_str()
                .ok_or(Problem::Infra)?,
        )
        .ok_or(Problem::Infra)
    }

    fn command(&self, python: &Path) -> Result<Command, Problem> {
        let path = std::env::join_paths([
            python.parent().ok_or(Problem::Invalid)?,
            Path::new("/usr/bin"),
            Path::new("/bin"),
        ])
        .map_err(|_| Problem::Invalid)?;
        let mut cmd = Command::new(python);
        cmd.current_dir(&self.work)
            .env_clear()
            .env("PATH", path)
            .env("HOME", self.work.with_file_name("home"))
            .env("TMPDIR", self.work.with_file_name("tmp"))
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

    fn report(&self, path: &str, stdout: &[u8], baseline: bool) -> Result<JunitReport, Problem> {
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
            return Err(Problem::Failed);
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
    fn new(limit: usize) -> io::Result<(Self, Stdio)> {
        let (read, write) = UnixStream::pair()?;
        read.set_nonblocking(true)?;
        Ok((
            Self {
                read,
                buf: Vec::new(),
                limit,
                cut: false,
            },
            Stdio::from(OwnedFd::from(write)),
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
fn child_exited(pid: u32) -> io::Result<bool> {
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

struct Output {
    exit: i32,
    stdout: Vec<u8>,
}

impl Local {
    /// Select a trusted Python environment and verify pytest, JUnit and the
    /// imports of the local test runner against synthetic files only.
    ///
    /// # Errors
    /// Returns a refusal for a relative interpreter or an unusable environment.
    pub fn new(python: &Path) -> Result<Self, Problem> {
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
            stop: None,
        };
        local.probe().map_err(|_| Problem::Infra)?;
        Ok(local)
    }

    #[must_use]
    pub fn with_stop(mut self, paths: &StatePaths) -> Self {
        self.stop = Some(paths.clone());
        self
    }

    #[must_use]
    pub fn interrupted(&self) -> bool {
        self.stop.as_ref().is_some_and(super::runtime::pending_stop)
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

    fn execute(
        &self,
        mut cmd: Command,
        timeout: Duration,
        limit: usize,
    ) -> Result<Output, Problem> {
        let (mut out, stdout) = Pipe::new(limit)?;
        let (mut err, stderr) = Pipe::new(TAIL)?;
        if self.interrupted() {
            return Err(Problem::Infra);
        }
        let mut child = cmd.stdout(stdout).stderr(stderr).spawn()?;
        let pgid = child.id() as libc::pid_t;
        drop(cmd);
        let start = Instant::now();
        let exited = (|| {
            loop {
                if self.interrupted() || start.elapsed() >= timeout {
                    return Err(Problem::Infra);
                }
                let busy = out.drain()? | err.drain()?;
                if out.cut && limit > TAIL {
                    return Err(Problem::Infra);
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
        let exit = status.code().ok_or(Problem::Infra)?;
        let drain_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < drain_deadline {
            if !(out.drain()? | err.drain()?) {
                if out.cut && limit > TAIL {
                    break;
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

    /// Execute exactly one pytest criterion on a fresh copy of the checked tree.
    ///
    /// # Errors
    /// Malformed commands are refused. Infrastructure errors do not count as
    /// worker failures. A missing or inconsistent candidate report does.
    pub fn run(
        &self,
        git: &Canonical,
        tree: &str,
        criterion: &DoneCriterion,
        baseline: bool,
    ) -> Result<Run, Problem> {
        if criterion.runner != PYTEST
            || !cards::criterion_problems(criterion, CardKind::Chore).is_empty()
        {
            return Err(Problem::Invalid);
        }
        let dir = CopyDir::new()?;
        let plan =
            criteria::inject_junit(criterion, &dir.junit_path()?).map_err(|_| Problem::Invalid)?;
        let prefix = match plan.argv.first().map(String::as_str) {
            Some("pytest" | "py.test") => 1,
            Some("python" | "python3") => 3,
            _ => return Err(Problem::Invalid),
        };
        dir.export(git, tree)?;
        let mut cmd = dir.command(&self.python)?;
        cmd.args(["-B", "-m", "pytest"])
            .args(&plan.argv[prefix..])
            .envs(plan.env);
        let output = self.execute(cmd, CHECK_TIMEOUT, TAIL)?;
        let report = dir.report(&plan.junit_path, &output.stdout, baseline)?;
        Ok(Run {
            exit: output.exit,
            report,
        })
    }

    /// The interpreter alone, for the whole-module Python checks (no pytest preflight).
    pub(super) fn static_only(python: &Path) -> Self {
        Self {
            python: python.to_owned(),
            identity: String::new(),
            shadows: Vec::new(),
            stop: None,
        }
    }

    /// Run the embedded Python checks on the input that `prepare` writes into a fresh
    /// private directory. The outer error is `prepare`'s; the inner one is a refusal of
    /// the run (any exit but a clean one, or more than `limit` bytes of output).
    pub(super) fn python_checks<E>(
        &self,
        limit: usize,
        prepare: impl FnOnce(&Path) -> Result<(), E>,
    ) -> Result<Result<Vec<u8>, Problem>, E> {
        let dir = match CopyDir::new() {
            Ok(dir) => dir,
            Err(problem) => return Ok(Err(problem)),
        };
        prepare(&dir.work)?;
        Ok((|| {
            let mut cmd = dir.command(&self.python)?;
            // ast.parse(data) in the reference does not enable type comments. Isolated
            // mode keeps the input directory off sys.path.
            cmd.args(["-I", "-S", "-B", "-c", PYTHON_CHECKS]);
            let output = self.execute(cmd, PROBE_TIMEOUT, limit)?;
            if output.exit != 0 {
                return Err(Problem::Infra);
            }
            Ok(output.stdout)
        })())
    }

    fn probe(&mut self) -> Result<(), Problem> {
        // Measure this interpreter, never the repository's Python. The fixture
        // reports the modules visible before and after pytest adds src/ to
        // sys.path. Keep built-in protections even on a narrower installation.
        let names: BTreeSet<String> = protected::builtin_shadow_names().into_iter().collect();
        let mut identity = Sha256::new();
        identity.update(b"local-pytest-v1\0");
        identity.update(self.python.as_os_str().as_encoded_bytes());
        let meta = self.python.metadata()?;
        identity.update(meta.dev().to_le_bytes());
        identity.update(meta.ino().to_le_bytes());
        identity.update(meta.mtime().to_le_bytes());
        identity.update(meta.mtime_nsec().to_le_bytes());
        // Modules present before -m cannot be replaced by a file in the copy.
        // Include installed versions in the evidence key, never in diagnostics.
        let blank = CopyDir::new()?;
        let mut cmd = blank.command(&self.python)?;
        cmd.args([
            "-I",
            "-B",
            "-c",
            concat!(
                "import sys\nprint(*sorted(sys.modules))\n",
                "from importlib.metadata import distributions\n",
                "print(sorted((d.name, d.version) for d in distributions()))"
            ),
        ]);
        let env = self.execute(cmd, PROBE_TIMEOUT, 256 * 1024)?;
        if env.exit != 0 {
            return Err(Problem::Infra);
        }
        identity.update(&env.stdout);
        let startup: BTreeSet<_> = std::str::from_utf8(&env.stdout)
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
pub(super) mod test_python;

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
    use std::os::unix::fs::symlink;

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

    /// One product file through the embedded checks: its result object.
    fn check_one(local: &Local, source: &[u8]) -> Result<serde_json::Value, Problem> {
        let out = local
            .python_checks(4 * source.len() + 4096, |work| {
                fs::create_dir(work.join("files"))?;
                fs::write(work.join("files/0"), source)?;
                fs::write(work.join("paths"), b"m.py\0")?;
                fs::write(
                    work.join("manifest.json"),
                    r#"{"index": false, "files": [{"path": "m.py", "file": 0, "product": true,
                    "hijack": false, "imports_product": false, "diff": null}]}"#,
                )
            })
            .unwrap()?;
        let mut all: Vec<serde_json::Value> = serde_json::from_slice(&out).unwrap();
        Ok(all.remove(0))
    }

    #[test]
    fn a_large_source_is_checked_within_the_scan_limit() {
        let Some(local) = test_local() else { return };
        let source = "x = 1\nprint(x)\n".repeat(80_000) + "import pytest\n";
        let found = check_one(&local, source.as_bytes()).unwrap();
        assert_eq!(found["parsed"], true);
        assert_eq!(found["keys"], serde_json::json!(["import_pytest"]));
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
            stop: None,
        };
        let mut command = dir.command(local.python()).unwrap();
        command.arg("30");
        let before = Instant::now();
        assert!(matches!(
            local.execute(command, Duration::from_millis(60), TAIL),
            Err(Problem::Infra)
        ));
        assert!(before.elapsed() < Duration::from_secs(15));
    }

    // Writes an executable through `sh`, so this process never holds it open for writing.
    // On Linux a file open for writing cannot be run (ETXTBSY), and a test thread that forks
    // while `fs::write` has it open passes that descriptor to its child until the child execs.
    fn install(path: &Path, text: &str) {
        let status = Command::new("sh")
            .args([
                "-c",
                r#"printf '%s' "$1" > "$2" && chmod 755 "$2""#,
                "sh",
                text,
            ])
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success());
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
        // A changed interpreter file is measured again in full.
        std::thread::sleep(Duration::from_millis(20));
        install(&wrapper, &script("second"));
        Local::new(&wrapper).unwrap();
        assert_eq!(calls(), 9);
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
        let found = check_one(&local, b"raise RuntimeError('not executed')").unwrap();
        assert_eq!(
            (&found["parsed"], &found["keys"]),
            (&true.into(), &serde_json::json!([]))
        );
        assert_eq!(
            check_one(&local, b"# type: ignored\nx = 1").unwrap()["parsed"],
            true
        );
        assert_eq!(check_one(&local, b"def broken(").unwrap()["parsed"], false);
        let paths = StatePaths::new(root.path().to_owned());
        fs::write(paths.stop_request(), []).unwrap();
        let local = local.clone().with_stop(&paths);
        assert!(local.interrupted());
        assert_eq!(check_one(&local, b"pass"), Err(Problem::Infra));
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
