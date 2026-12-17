//! The per-repository lock (`repo_lock` in `src/orch/gitops.py`, §2.1): `flock` on
//! `<canonical>.lock`. It serializes collector snapshots, bundle fetches, archives and merge
//! commits on one canonical repository across threads and processes, since every call opens
//! its own file description. It is not re-entrant: a nested call in the same thread waits
//! for itself and times out.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::runner::absolute;

/// How long [`repo_lock`] waits by default.
pub const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(60);
/// How often a waiting [`repo_lock`] tries again.
pub const LOCK_POLL: Duration = Duration::from_millis(50);

/// `<canonical>.lock`, next to the repository.
#[must_use]
pub fn lock_path_for(canonical: &Path) -> PathBuf {
    let p = absolute(canonical);
    let mut name = p
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_default();
    name.push(".lock");
    p.with_file_name(name)
}

/// [`repo_lock`] did not get the lock.
#[derive(Debug)]
pub enum LockError {
    /// Another holder kept it past the timeout.
    Busy(PathBuf),
    /// The lock file could not be opened or locked.
    Io(io::Error),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(p) => write!(f, "repository lock busy: {}", p.display()),
            Self::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for LockError {}

/// Held while it lives; dropping it unlocks and closes the file.
#[derive(Debug)]
pub struct RepoLock {
    file: File,
}

impl Drop for RepoLock {
    fn drop(&mut self) {
        // SAFETY: `file` owns a valid descriptor for the call.
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Takes the lock of the canonical repository at `canonical`, waiting up to `timeout`.
pub fn repo_lock(canonical: &Path, timeout: Duration) -> Result<RepoLock, LockError> {
    repo_lock_with(
        canonical,
        timeout,
        LOCK_POLL,
        Instant::now,
        std::thread::sleep,
    )
}

/// [`repo_lock`] with its clock and sleep given, for tests.
pub fn repo_lock_with(
    canonical: &Path,
    timeout: Duration,
    poll: Duration,
    mut clock: impl FnMut() -> Instant,
    mut sleep: impl FnMut(Duration),
) -> Result<RepoLock, LockError> {
    let path = lock_path_for(canonical);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .map_err(LockError::Io)?;
    let start = clock();
    loop {
        // SAFETY: `file` owns a valid descriptor for the call.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(RepoLock { file });
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EWOULDBLOCK) {
            return Err(LockError::Io(e));
        }
        if clock().saturating_duration_since(start) >= timeout {
            return Err(LockError::Busy(path));
        }
        sleep(poll);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_holder_waits_and_times_out_then_gets_it_after_release() {
        let dir = tempfile::tempdir().expect("tempdir");
        let canon = dir.path().join("canon.git");
        let first = repo_lock(&canon, Duration::ZERO).expect("first");
        assert!(dir.path().join("canon.git.lock").is_file());
        let now = std::cell::Cell::new(Instant::now());
        let slept = std::cell::Cell::new(0);
        let err = repo_lock_with(
            &canon,
            Duration::from_secs(1),
            Duration::from_millis(300),
            || now.get(),
            |d| {
                slept.set(slept.get() + 1);
                now.set(now.get() + d);
            },
        )
        .expect_err("busy");
        assert!(matches!(err, LockError::Busy(_)));
        assert_eq!(slept.get(), 4);
        drop(first);
        drop(repo_lock(&canon, Duration::ZERO).expect("free again"));
    }

    #[test]
    fn the_lock_file_is_never_followed_through_a_symlink() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("elsewhere");
        std::os::unix::fs::symlink(&target, dir.path().join("canon.git.lock")).expect("symlink");
        let err = repo_lock(&dir.path().join("canon.git"), Duration::ZERO).expect_err("refused");
        assert!(matches!(err, LockError::Io(_)));
        assert!(!target.exists());
    }
}
