//! The state root's layout and the manager's single-instance files: the lock and the
//! heartbeat (Python reference `src/orch/paths.py`, `src/orch/manager/core.py`; DESIGN.md
//! §2.1, §19.1).
//!
//! - `manager.lock`: one manager per user. Opened without following a link, mode 0600,
//!   `flock` exclusive and non-blocking, then truncated and written `"<pid>\n"`. The lock lives
//!   as long as the manager's guard.
//! - `heartbeat`: `"<pid> <epoch seconds>\n"`, rewritten on each tick; the watchdog reads its
//!   age.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Overrides the state root, for tests and for a second install on the same machine.
pub const STATE_ENV: &str = "ORCH_STATE_HOME";
/// Overrides the configuration root (`~/.config/agent-orchestrator`), as [`STATE_ENV`] does the
/// state root.
pub const CONFIG_ENV: &str = "ORCH_CONFIG_HOME";

/// The configuration root (the reference's `Paths.config_root`), whose `control` folder the
/// person edits and `control_apply` applies (DESIGN.md §27.4): `$ORCH_CONFIG_HOME`, else
/// `$HOME/.config/agent-orchestrator`, the home `db_home` (the password database's) when
/// `HOME` is not set, made absolute with the `~` rules of [`StatePaths::from_env`]. `None`
/// where that gives no state root either.
#[must_use]
pub fn config_root_from_env(
    get: impl Fn(&str) -> Option<String>,
    cwd: &Path,
    db_home: Option<&str>,
) -> Option<PathBuf> {
    root_from_env(&get, cwd, db_home, CONFIG_ENV, ".config/agent-orchestrator")
}

/// Whether `root` is this user's or not there yet: the root itself and, for a symlink, what
/// it points to. A manager does not start on a configuration or state root of another user
/// (DESIGN.md, first run, P1a; the reference's `Paths.check_root_owner`). An owner that
/// cannot be read is not this user's. `root` is read as `pathlib.Path` reads it, as the
/// reference's `Paths.default` does, so a trailing `/` or `/.` still names the link itself.
#[must_use]
pub fn root_owned_or_absent(root: &Path) -> bool {
    // SAFETY: getuid has no preconditions.
    owned_or_absent_by(root, unsafe { libc::getuid() })
}

fn owned_or_absent_by(root: &Path, uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    // `lstat` of `link/` or `link/.` is of what the link points to.
    let root = crate::policy::snapshot::py_path(root);
    let owned = |meta: std::io::Result<std::fs::Metadata>| match meta {
        Ok(meta) => meta.uid() == uid,
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    };
    owned(root.symlink_metadata()) && owned(root.metadata())
}

/// `$env` if set and not empty, else `default` under the home, with a leading `~` expanded
/// from that home and a relative path taken from `cwd`.
fn root_from_env(
    get: &dyn Fn(&str) -> Option<String>,
    cwd: &Path,
    db_home: Option<&str>,
    env: &str,
    default: &str,
) -> Option<PathBuf> {
    let nonempty = |v: Option<String>| v.filter(|s| !s.is_empty());
    let home = nonempty(get("HOME")).or_else(|| db_home.map(str::to_string));
    let raw = match nonempty(get(env)) {
        Some(s) => s,
        None => format!("{}/{default}", home.clone()?),
    };
    let expanded = match raw.strip_prefix('~') {
        None => raw,
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{}{rest}", home?),
        Some(_) => return None,
    };
    let p = PathBuf::from(expanded);
    Some(if p.is_absolute() { p } else { cwd.join(p) })
}

/// Files and folders under the state root (`~/.local/state/agent-orchestrator`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatePaths {
    pub root: PathBuf,
}

impl StatePaths {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// `$ORCH_STATE_HOME`, else `$HOME/.local/state/agent-orchestrator`, made absolute. `None`
    /// when neither is set (the reference falls back to the password database's home; the
    /// caller passes it with [`StatePaths::from_env`] then).
    ///
    /// A leading `~` (alone or before `/`) is expanded from that home, like the reference's
    /// `expanduser` (`Paths.default`, `src/orch/paths.py:49`), and is never left for `cwd` to
    /// resolve: with no home known the answer is `None` (the reference fails there too), and
    /// so it is for `~user`, which the reference looks up in the password database and this
    /// port refuses.
    #[must_use]
    pub fn from_env(
        get: impl Fn(&str) -> Option<String>,
        cwd: &Path,
        db_home: Option<&str>,
    ) -> Option<Self> {
        root_from_env(
            &get,
            cwd,
            db_home,
            STATE_ENV,
            ".local/state/agent-orchestrator",
        )
        .map(Self::new)
    }

    #[must_use]
    pub fn db(&self) -> PathBuf {
        self.root.join("orch.db")
    }

    #[must_use]
    pub fn manager_lock(&self) -> PathBuf {
        self.root.join("manager.lock")
    }

    #[must_use]
    pub fn heartbeat(&self) -> PathBuf {
        self.root.join("heartbeat")
    }

    /// Left by `orch stop` when the manager does not answer (§11.2).
    #[must_use]
    pub fn stop_request(&self) -> PathBuf {
        self.root.join("stop-request")
    }

    #[must_use]
    pub fn human_socket(&self) -> PathBuf {
        self.root.join("sockets").join("human").join("orch.sock")
    }

    #[must_use]
    pub fn worker_socket(&self) -> PathBuf {
        self.root.join("sockets").join("worker").join("wrk.sock")
    }

    /// The scoring scripts and the holdouts of metrics, which no worker is given (§8.7). The
    /// person puts them there.
    #[must_use]
    pub fn datasets(&self) -> PathBuf {
        self.root.join("datasets")
    }

    #[must_use]
    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }

    /// The folder of what can be made again (§24.2): the system's place for such files, and
    /// for a state root of its own a folder in that root.
    #[must_use]
    pub fn cache(&self) -> PathBuf {
        self.cache_in(
            std::env::home_dir().as_deref(),
            std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from),
        )
    }

    fn cache_in(&self, home: Option<&Path>, xdg: Option<PathBuf>) -> PathBuf {
        let usual = home.filter(|h| self.root == h.join(".local/state/agent-orchestrator"));
        let Some(home) = usual else {
            return self.root.join("cache");
        };
        let base = if cfg!(target_os = "macos") {
            home.join("Library/Caches")
        } else {
            xdg.filter(|p| p.is_absolute())
                .unwrap_or_else(|| home.join(".cache"))
        };
        base.join("agent-orchestrator")
    }
}

/// Why the manager lock was not taken.
#[derive(Debug)]
pub enum LockError {
    /// Another manager holds it (one manager per user).
    Held,
    Io(io::Error),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Held => f.write_str("another manager holds the manager lock"),
            Self::Io(e) => write!(f, "manager lock: {e}"),
        }
    }
}

impl std::error::Error for LockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Held => None,
            Self::Io(e) => Some(e),
        }
    }
}

impl From<io::Error> for LockError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// The held manager lock. Dropping it unlocks and closes the file.
#[derive(Debug)]
pub struct ManagerLock {
    file: File,
}

impl Drop for ManagerLock {
    fn drop(&mut self) {
        // A concurrent fork can share the open file description until exec,
        // even with O_CLOEXEC. Closing our copy alone would leave it locked.
        let _ = self.file.unlock();
    }
}

impl ManagerLock {
    /// Takes the lock at `path` for `pid`, or [`LockError::Held`] at once.
    pub fn acquire(path: &Path, pid: u32) -> Result<Self, LockError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false) // another manager's pid stays until we hold the lock
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        // SAFETY: `file` owns a valid descriptor for the call.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let e = io::Error::last_os_error();
            return Err(if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
                LockError::Held
            } else {
                LockError::Io(e)
            });
        }
        let mut guard = Self { file };
        guard.file.set_len(0)?;
        writeln!(guard.file, "{pid}")?;
        Ok(guard)
    }

    /// Whether nobody holds the lock at `path`. The file is not written.
    #[must_use]
    pub fn free(path: &Path) -> bool {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
        {
            Ok(file) => file,
            Err(e) => return e.kind() == io::ErrorKind::NotFound,
        };
        // SAFETY: `file` owns a valid descriptor for the call, and closing it lets go again.
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) == 0 }
    }

    /// The open lock file, for a caller that must keep it out of child processes (it is
    /// already close-on-exec).
    #[must_use]
    pub const fn file(&self) -> &File {
        &self.file
    }
}

/// Epoch seconds now, as a float.
#[must_use]
pub fn epoch_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Writes the heartbeat file: `"<pid> <epoch seconds, rounded>\n"`, mode 0600, without
/// following a link.
pub fn write_heartbeat(path: &Path, pid: u32, now: f64) -> io::Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    f.write_all(format!("{pid} {now:.0}\n").as_bytes())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn only_the_usual_state_root_caches_in_the_systems_place() {
        let home = Path::new("/home/ada");
        let usual = StatePaths::new("/home/ada/.local/state/agent-orchestrator");
        let xdg = Some(PathBuf::from("/caches"));
        let place = if cfg!(target_os = "macos") {
            "/home/ada/Library/Caches/agent-orchestrator"
        } else {
            "/caches/agent-orchestrator"
        };
        assert_eq!(usual.cache_in(Some(home), xdg.clone()), Path::new(place));
        let own = StatePaths::new("/tmp/orch");
        assert_eq!(own.cache_in(Some(home), xdg), Path::new("/tmp/orch/cache"));
    }

    #[test]
    fn the_second_lock_is_refused_until_the_first_drops() {
        let tmp = tempfile::tempdir().unwrap();
        let p = StatePaths::new(tmp.path());
        assert!(ManagerLock::free(&p.manager_lock()));
        let first = ManagerLock::acquire(&p.manager_lock(), 41).unwrap();
        assert!(!ManagerLock::free(&p.manager_lock()));
        assert!(matches!(
            ManagerLock::acquire(&p.manager_lock(), 42),
            Err(LockError::Held)
        ));
        // The refused try left the holder's pid in place.
        assert_eq!(std::fs::read_to_string(p.manager_lock()).unwrap(), "41\n");
        let mode = std::fs::metadata(p.manager_lock())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        drop(first);
        assert!(ManagerLock::free(&p.manager_lock()));
        let _second = ManagerLock::acquire(&p.manager_lock(), 42).unwrap();
        assert_eq!(std::fs::read_to_string(p.manager_lock()).unwrap(), "42\n");
    }

    #[test]
    fn an_inherited_descriptor_does_not_extend_the_manager_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("manager.lock");
        let first = ManagerLock::acquire(&path, 41).unwrap();
        // A duplicate shares the open file description just like a child between fork and exec.
        let inherited = first.file().try_clone().unwrap();
        drop(first);
        let _second = ManagerLock::acquire(&path, 42).unwrap();
        drop(inherited);
        assert!(matches!(
            ManagerLock::acquire(&path, 43),
            Err(LockError::Held)
        ));
    }

    #[test]
    fn neither_file_follows_a_link() {
        let tmp = tempfile::tempdir().unwrap();
        let p = StatePaths::new(tmp.path());
        let target = tmp.path().join("elsewhere");
        std::os::unix::fs::symlink(&target, p.manager_lock()).unwrap();
        std::os::unix::fs::symlink(&target, p.heartbeat()).unwrap();
        assert!(matches!(
            ManagerLock::acquire(&p.manager_lock(), 1),
            Err(LockError::Io(_))
        ));
        assert!(write_heartbeat(&p.heartbeat(), 1, 0.0).is_err());
        assert!(!target.exists());
    }

    #[test]
    fn heartbeat_is_pid_and_seconds() {
        let tmp = tempfile::tempdir().unwrap();
        let p = StatePaths::new(tmp.path());
        write_heartbeat(&p.heartbeat(), 77, 1_765_400_000.4).unwrap();
        assert_eq!(
            std::fs::read_to_string(p.heartbeat()).unwrap(),
            "77 1765400000\n"
        );
        write_heartbeat(&p.heartbeat(), 77, 1_765_400_001.6).unwrap();
        assert_eq!(
            std::fs::read_to_string(p.heartbeat()).unwrap(),
            "77 1765400002\n"
        );
    }

    #[test]
    fn layout_and_env() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| (*v).to_string())
            }
        };
        let cwd = Path::new("/w");
        let p = StatePaths::from_env(env(&[("HOME", "/h")]), cwd, None).unwrap();
        assert_eq!(p.root, Path::new("/h/.local/state/agent-orchestrator"));
        assert_eq!(
            p.human_socket(),
            Path::new("/h/.local/state/agent-orchestrator/sockets/human/orch.sock")
        );
        let p = StatePaths::from_env(env(&[("HOME", "/h"), (STATE_ENV, "~/s")]), cwd, None);
        assert_eq!(p.unwrap().root, Path::new("/h/s"));
        let p = StatePaths::from_env(env(&[(STATE_ENV, "rel")]), cwd, None).unwrap();
        assert_eq!(p.root, Path::new("/w/rel"));
        let p = StatePaths::from_env(env(&[("HOME", "")]), cwd, Some("/db")).unwrap();
        assert_eq!(
            p.db(),
            Path::new("/db/.local/state/agent-orchestrator/orch.db")
        );
        assert!(StatePaths::from_env(env(&[]), cwd, None).is_none());
        // A `~` the shell left in place is expanded or refused, never a folder under `cwd`.
        let p = StatePaths::from_env(env(&[("HOME", "/h"), (STATE_ENV, "~")]), cwd, None);
        assert_eq!(p.unwrap().root, Path::new("/h"));
        let p = StatePaths::from_env(env(&[("HOME", "/h"), (STATE_ENV, "~user/s")]), cwd, None);
        assert_eq!(p, None);
        let p = StatePaths::from_env(env(&[(STATE_ENV, "~/s")]), cwd, None);
        assert_eq!(p, None);
        let p = StatePaths::from_env(env(&[(STATE_ENV, "~")]), cwd, None);
        assert_eq!(p, None);
        let p = StatePaths::from_env(env(&[(STATE_ENV, "~user")]), cwd, None);
        assert_eq!(p, None);
        // A `~` that is not leading is an explicit relative path, as in the client's `resolve`.
        let p = StatePaths::from_env(env(&[(STATE_ENV, "./~literal/s")]), cwd, None);
        assert_eq!(p.unwrap().root, cwd.join("./~literal/s"));
    }

    #[test]
    fn a_root_of_another_user_or_one_that_points_to_one_is_not_owned() {
        use std::os::unix::fs::{MetadataExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let me = dir.path().metadata().unwrap().uid();
        let mine = dir.path().join("mine");
        std::fs::create_dir(&mine).unwrap();
        assert!(owned_or_absent_by(&mine, me));
        assert!(!owned_or_absent_by(&mine, me + 1));
        // Not there yet: the manager makes it.
        assert!(owned_or_absent_by(&dir.path().join("none"), me + 1));
        // Any other failure to read it is not: the reference stops there too.
        let file = dir.path().join("file");
        std::fs::write(&file, "").unwrap();
        assert!(!owned_or_absent_by(&file.join("root"), me));
        // A link of this user to this user's folder.
        let to_mine = dir.path().join("to-mine");
        symlink(&mine, &to_mine).unwrap();
        assert!(owned_or_absent_by(&to_mine, me));
        // A link of this user to a folder of another: `/` is the superuser's.
        let to_root = dir.path().join("to-root");
        symlink("/", &to_root).unwrap();
        let superuser = Path::new("/").metadata().unwrap().uid();
        if superuser != me {
            assert!(!owned_or_absent_by(&to_root, me));
            assert!(!owned_or_absent_by(Path::new("/"), me));
            // The link is this user's, not the superuser's, however its name ends.
            let link_as = |end: &str| PathBuf::from(format!("{}{end}", to_root.display()));
            for end in ["", "/", "/.", "//", "/./", "/./."] {
                assert!(!owned_or_absent_by(&link_as(end), superuser), "{end:?}");
            }
            // `..` is kept: `to-usr/..` is the parent of `/usr`, not this folder.
            let to_usr = dir.path().join("to-usr");
            symlink("/usr", &to_usr).unwrap();
            assert!(!owned_or_absent_by(&to_usr.join(".."), me));
        }
        // A link that points nowhere yet is its owner's.
        let dangling = dir.path().join("dangling");
        symlink(dir.path().join("later"), &dangling).unwrap();
        assert!(owned_or_absent_by(&dangling, me));
        assert!(!owned_or_absent_by(&dangling, me + 1));
        assert!(root_owned_or_absent(&mine));
    }

    #[test]
    fn the_configuration_root_follows_its_variable_and_the_home() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| (*v).to_string())
            }
        };
        let cwd = Path::new("/w");
        let dir = |pairs, db| config_root_from_env(env(pairs), cwd, db);
        assert_eq!(
            dir(&[("HOME", "/h")], None).unwrap(),
            Path::new("/h/.config/agent-orchestrator")
        );
        // The state override does not move the configuration.
        assert_eq!(
            dir(&[("HOME", "/h"), (STATE_ENV, "/s")], None).unwrap(),
            Path::new("/h/.config/agent-orchestrator")
        );
        assert_eq!(
            dir(&[("HOME", "/h"), (CONFIG_ENV, "/c")], None).unwrap(),
            Path::new("/c")
        );
        assert_eq!(
            dir(&[("HOME", "/h"), (CONFIG_ENV, "")], None).unwrap(),
            Path::new("/h/.config/agent-orchestrator")
        );
        assert_eq!(
            dir(&[("HOME", "/h"), (CONFIG_ENV, "~/c")], None).unwrap(),
            Path::new("/h/c")
        );
        assert_eq!(
            dir(&[(CONFIG_ENV, "rel")], None).unwrap(),
            Path::new("/w/rel")
        );
        assert_eq!(
            dir(&[("HOME", "")], Some("/db")).unwrap(),
            Path::new("/db/.config/agent-orchestrator")
        );
        assert_eq!(dir(&[], None), None);
        assert_eq!(dir(&[(CONFIG_ENV, "~/c")], None), None);
        assert_eq!(dir(&[("HOME", "/h"), (CONFIG_ENV, "~user/c")], None), None);
    }
}
