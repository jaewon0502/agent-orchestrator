//! The Google CLI, its usage probe and the Python login tool share the same
//! numbered directory lock. Never read a credential to discover a login.

use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use super::{Drift, LoginRequired, Transient, WorkerFailure};
use crate::manager::runtime::owned;
use crate::state::StatePaths;

/// One numbered login home of agy, held so that one process at a time uses it.
#[derive(Debug)]
pub(in crate::manager) struct Seat {
    pub path: PathBuf,
    identity: (u64, u64),
    lock: File,
}

fn identity(path: &Path, directory: bool) -> Result<(u64, u64), WorkerFailure> {
    if !owned(path, directory) {
        return Err(LoginRequired);
    }
    let m = path.symlink_metadata().map_err(|_| LoginRequired)?;
    Ok((m.dev(), m.ino()))
}

impl Seat {
    /// Holds home `number`; `None` while another process has it.
    ///
    /// # Errors
    /// A home that is missing or not private, or one that changed meanwhile.
    pub fn acquire(paths: &StatePaths, number: u8) -> Result<Option<Self>, WorkerFailure> {
        let root = paths.root.join("agy-homes");
        if !owned(&paths.root, true) || !owned(&root, true) || !(1..=8).contains(&number) {
            return Err(LoginRequired);
        }
        let path = root.join(number.to_string());
        let id = identity(&path, true)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path.with_extension("lock"))
            .map_err(|_| LoginRequired)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(_)) => return Err(Transient),
        }
        let seat = Self {
            path,
            identity: id,
            lock,
        };
        seat.check()?;
        Ok(Some(seat))
    }

    /// Whether the home and its lock are still those that were taken.
    ///
    /// # Errors
    /// They were swapped.
    // A home or lock that changed under the lease breaks the worker and
    // judge memory separation. Report drift, never a missing login, which
    // would only ask for a new login or move on to the next seat.
    pub fn check(&self) -> Result<(), WorkerFailure> {
        let metadata = self.lock.metadata().map_err(|_| Drift)?;
        if !self.path.parent().is_some_and(|p| owned(p, true))
            || identity(&self.path, true) != Ok(self.identity)
            || identity(&self.path.with_extension("lock"), false)
                != Ok((metadata.dev(), metadata.ino()))
        {
            return Err(Drift);
        }
        Ok(())
    }
}

impl Drop for Seat {
    // Release the lock itself, not only this descriptor. A thread between
    // fork and exec holds a copy of every descriptor, and the flock lasts
    // until the last copy closes, so the next turn would see a busy seat.
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};

    fn seats() -> (tempfile::TempDir, StatePaths, PathBuf) {
        let temp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let paths = StatePaths::new(temp.path().to_owned());
        let root = paths.root.join("agy-homes");
        for path in [&root, &root.join("1")] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        (temp, paths, root)
    }

    #[test]
    fn a_dropped_lease_frees_the_seat_while_a_descriptor_copy_lives() {
        let (_temp, paths, _) = seats();
        let lease = Seat::acquire(&paths, 1).unwrap().unwrap();
        // Another thread between fork and exec holds a copy like this one.
        let copy = lease.lock.try_clone().unwrap();
        drop(lease);
        assert!(Seat::acquire(&paths, 1).unwrap().is_some());
        drop(copy);
    }

    #[test]
    fn a_home_or_lock_changed_under_the_lease_is_drift_not_a_lost_login() {
        let (_temp, paths, root) = seats();
        let lease = Seat::acquire(&paths, 1).unwrap().unwrap();
        fs::rename(root.join("1"), root.join("away")).unwrap();
        assert_eq!(lease.check(), Err(Drift));
        fs::rename(root.join("away"), root.join("1")).unwrap();
        lease.check().unwrap();
        fs::set_permissions(root.join("1.lock"), fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(lease.check(), Err(Drift));
        fs::remove_file(root.join("1.lock")).unwrap();
        assert_eq!(lease.check(), Err(Drift));
    }

    #[test]
    fn an_earlier_lease_never_authorizes_a_replacement() {
        let (_temp, paths, root) = seats();
        let slot = root.join("1");
        let lease = Seat::acquire(&paths, 1).unwrap().unwrap();
        assert!(Seat::acquire(&paths, 1).unwrap().is_none());
        fs::rename(&slot, root.join("old")).unwrap();
        fs::DirBuilder::new().mode(0o700).create(&slot).unwrap();
        assert_eq!(lease.check(), Err(Drift));
        drop(lease);
        let lease = Seat::acquire(&paths, 1).unwrap().unwrap();
        fs::rename(root.join("1.lock"), root.join("moved")).unwrap();
        symlink(root.join("moved"), root.join("1.lock")).unwrap();
        assert_eq!(lease.check(), Err(Drift));
        assert!(Seat::acquire(&paths, 1).is_err());
        assert!(Seat::acquire(&paths, 9).is_err());
    }
}
