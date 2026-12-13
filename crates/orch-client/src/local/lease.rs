//! The launcher alone holds this lock. An abandoned record is never live.
//! The observer is best effort and must not prevent a worker from running.
use super::{private, valid};
use crate::process::Process;
use orch_contract::ids::Kind;
use rustix::fs::OFlags;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

struct Lease {
    file: File,
    path: PathBuf,
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let (Ok(held), Ok(current)) = (self.file.metadata(), self.path.symlink_metadata())
            && (held.dev(), held.ino()) == (current.dev(), current.ino())
        {
            let _ = fs::remove_file(&self.path);
        }
        let _ = self.file.unlock();
    }
}

fn path(root: &Path, attempt: &str) -> Option<PathBuf> {
    valid(attempt, Kind::Attempt).then(|| root.join(format!(".worker-{attempt}")))
}

fn locked(file: &File) -> bool {
    matches!(
        file.try_lock_shared(),
        Err(std::fs::TryLockError::WouldBlock)
    )
}

fn record(path: &Path) -> Option<(File, String)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !private(&meta, false) || meta.len() > 256 || !locked(&file) {
        return None;
    }
    let mut content = String::new();
    (&file).take(257).read_to_string(&mut content).ok()?;
    (content.len() <= 256 && content.ends_with('\n')).then_some((file, content))
}

pub(super) fn manager(root: &Path) -> Option<u32> {
    let (_file, text) = record(&root.join("manager.lock"))?;
    text.trim().parse().ok()
}

/// Called only for a worker, never for login or a probe. S5a gives each
/// attempt its own exact worktree name under the manager's private root.
/// The returned guard must be dropped before the child PID is reaped.
#[must_use]
pub fn observe_worker(
    root: &Path,
    card: &str,
    workdir: &Path,
    pid: u32,
) -> Option<impl Drop + use<>> {
    observe_agent(root, "codex", card, workdir, pid)
}

/// Install a worker-only pin for the harness selected by the trusted launcher.
/// Legacy seven-field records are reserved for the original Codex path.
#[must_use]
pub fn observe_agent(
    root: &Path,
    harness: &str,
    card: &str,
    workdir: &Path,
    pid: u32,
) -> Option<impl Drop + use<>> {
    if !matches!(harness, "codex" | "claude" | "agy")
        || !valid(card, Kind::Card)
        || !private(&root.symlink_metadata().ok()?, true)
        || manager(root)? != std::process::id()
    {
        return None;
    }
    let attempt = workdir.file_name()?.to_str()?;
    let dest = path(root, attempt)?;
    let parent = root.join("worktrees");
    if !private(&parent.symlink_metadata().ok()?, true)
        || parent.canonicalize().ok()?.join(attempt) != workdir
    {
        return None;
    }
    let (dev, ino) = database(root)?;
    let born = Process::open(pid.try_into().ok()?)?.started()?;
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&dest)
        .ok()?;
    let mut lease = Lease { file, path: dest };
    lease.file.try_lock().ok()?;
    let suffix = if harness == "codex" {
        String::new()
    } else {
        format!(" {harness}")
    };
    writeln!(
        lease.file,
        "{} {card} {attempt} {pid} {born} {dev} {ino}{suffix}",
        std::process::id()
    )
    .ok()?;
    Some(lease)
}

fn database(root: &Path) -> Option<(u64, u64)> {
    let db = root.join("orch.db").symlink_metadata().ok()?;
    private(&db, false).then_some((db.dev(), db.ino()))
}

/// Check the locked record, card, attempt, manager generation and process
/// birth time before charging any bytes. A file left by a crash has no lock.
pub(super) struct Pin {
    pub(super) process: Process,
    file: File,
    owner: u32,
    db: (u64, u64),
}

impl Pin {
    pub(super) fn live(&self, root: &Path) -> bool {
        locked(&self.file) && manager(root) == Some(self.owner) && database(root) == Some(self.db)
    }
}

pub(super) fn pin(root: &Path, card: &str, attempt: &str, harness: &str) -> Option<Pin> {
    let (file, text) = record(&path(root, attempt)?)?;
    let mut parts = text.split_ascii_whitespace();
    let owner = parts.next()?.parse::<u32>().ok()?;
    if parts.next()? != card || parts.next()? != attempt {
        return None;
    }
    let pid = parts.next()?.parse::<i32>().ok()?;
    let started = parts.next()?.parse::<u64>().ok()?;
    let db = (
        parts.next()?.parse::<u64>().ok()?,
        parts.next()?.parse::<u64>().ok()?,
    );
    if parts.next().unwrap_or("codex") != harness
        || pid <= 0
        || parts.next().is_some()
        || database(root)? != db
    {
        return None;
    }
    let p = Process::open(pid)?;
    if p.started()? != started {
        return None;
    }
    let pin = Pin {
        process: p,
        file,
        owner,
        db,
    };
    pin.live(root).then_some(pin)
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn reject_wrong_birth_replaced_database_and_unlocked_or_linked_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let owner = std::process::id();
        let born = Process::open(owner as i32).unwrap().started().unwrap();
        let db = root.join("orch.db");
        File::create(&db)
            .unwrap()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .unwrap();
        let (dev, ino) = database(root).unwrap();
        let manager = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(root.join("manager.lock"))
            .unwrap();
        manager.try_lock().unwrap();
        writeln!(&manager, "{owner}").unwrap();
        let dest = path(root, "A1").unwrap();
        let file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&dest)
            .unwrap();
        file.try_lock().unwrap();
        let read = || pin(root, "C00001", "A1", "codex").and_then(|p| p.process.bytes());
        let record = |start| format!("{owner} C00001 A1 {owner} {start} {dev} {ino}\n");
        fs::write(&dest, record(born + 1)).unwrap();
        assert_eq!(read(), None);
        fs::write(&dest, record(born).trim_end()).unwrap();
        assert_eq!(read(), None);
        fs::write(&dest, record(born)).unwrap();
        assert!(read().is_some());
        let old = root.join("old.db");
        fs::rename(&db, &old).unwrap();
        File::create(&db)
            .unwrap()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .unwrap();
        assert_eq!(read(), None);
        fs::rename(old, db).unwrap();
        file.unlock().unwrap();
        assert_eq!(read(), None);
        file.try_lock().unwrap();
        let moved = root.join("unrelated");
        fs::rename(&dest, &moved).unwrap();
        symlink(moved, dest).unwrap();
        assert_eq!(read(), None);
        assert!(path(root, "../A1").is_none());
    }
}
