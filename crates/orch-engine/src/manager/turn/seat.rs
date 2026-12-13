//! The Google CLI, its usage probe and the Python login tool share the same
//! numbered directory lock. Never read a credential to discover a login.

use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use super::{Drift, LoginRequired, Transient, WorkerFailure};
use crate::manager::runtime::owned;
use crate::state::StatePaths;

pub(super) struct Seat {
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

    pub fn check(&self) -> Result<(), WorkerFailure> {
        let metadata = self.lock.metadata().map_err(|_| Transient)?;
        if !self.path.parent().is_some_and(|p| owned(p, true))
            || identity(&self.path, true)? != self.identity
            || identity(&self.path.with_extension("lock"), false)?
                != (metadata.dev(), metadata.ino())
        {
            return Err(Drift);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};

    #[test]
    fn an_earlier_lease_never_authorizes_a_replacement() {
        let temp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let paths = StatePaths::new(temp.path().to_owned());
        let root = paths.root.join("agy-homes");
        let slot = root.join("1");
        for path in [&root, &slot] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        let lease = Seat::acquire(&paths, 1).unwrap().unwrap();
        assert!(Seat::acquire(&paths, 1).unwrap().is_none());
        fs::rename(&slot, root.join("old")).unwrap();
        fs::DirBuilder::new().mode(0o700).create(&slot).unwrap();
        assert_eq!(lease.check(), Err(Drift));
        drop(lease);
        let lease = Seat::acquire(&paths, 1).unwrap().unwrap();
        fs::rename(root.join("1.lock"), root.join("moved")).unwrap();
        symlink(root.join("moved"), root.join("1.lock")).unwrap();
        assert!(lease.check().is_err());
        assert!(Seat::acquire(&paths, 1).is_err());
        assert!(Seat::acquire(&paths, 9).is_err());
    }
}
