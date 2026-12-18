//! The launcher alone holds this lock. An abandoned record is never live.
//! The observer is best effort and must not prevent a worker from running.
use super::{manager::launched_worker, private, valid};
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
        if named(&self.file, &self.path) {
            let _ = fs::remove_file(&self.path);
        }
        let _ = self.file.unlock();
    }
}

// A locked handle alone survives unlink and rename. A reading must still
// belong to the private file at the expected name after sampling the tree.
fn named(file: &File, path: &Path) -> bool {
    let (Ok(held), Ok(current)) = (file.metadata(), path.symlink_metadata()) else {
        return false;
    };
    private(&current, false) && (held.dev(), held.ino()) == (current.dev(), current.ino())
}

fn path(root: &Path, attempt: &str) -> Option<PathBuf> {
    valid(attempt, Kind::Attempt).then(|| root.join(format!(".worker-{attempt}")))
}

fn locked(file: &File) -> bool {
    match file.try_lock_shared() {
        Ok(()) => {
            // A concurrent fork can keep the descriptor alive after this probe.
            // Release our shared lock before the launcher tries to take it.
            let _ = file.unlock();
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(_) => false,
    }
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
    (content.len() <= 256 && content.ends_with('\n') && named(&file, path))
        .then_some((file, content))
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
/// The PID must lead its own process group in this attempt's worktree and
/// be a direct child of this manager. Register before writing the prompt.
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
    let born = launched_worker(root, attempt, pid.try_into().ok()?)?.started()?;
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
    path: PathBuf,
    owner: u32,
    db: (u64, u64),
}

impl Pin {
    pub(super) fn live(&self, root: &Path) -> bool {
        // A worker may change its cwd after registration. Its birth, group
        // and parent must still match when accounting for the sampled tree.
        i32::try_from(self.owner).is_ok_and(|owner| self.process.is_group_child(owner))
            && manager(root) == Some(self.owner)
            && database(root) == Some(self.db)
            && locked(&self.file)
            && named(&self.file, &self.path)
    }
}

pub(super) fn pin(root: &Path, card: &str, attempt: &str, harness: &str) -> Option<Pin> {
    let path = path(root, attempt)?;
    let (file, text) = record(&path)?;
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
        path,
        owner,
        db,
    };
    pin.live(root).then_some(pin)
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use std::{
        os::unix::{
            fs::{PermissionsExt, symlink},
            process::CommandExt,
        },
        process::{Command, Stdio},
    };

    #[test]
    fn probing_an_idle_lease_releases_the_lock_even_if_a_descriptor_copy_lives() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manager.lock");
        let manager = File::create(&path).unwrap();
        let observer = File::open(&path).unwrap();
        // A concurrent fork can keep a copy until the child calls exec.
        let inherited = observer.try_clone().unwrap();
        assert!(!locked(&observer));
        drop(observer);
        manager.try_lock().unwrap();
        assert!(locked(&inherited));
    }

    #[test]
    fn reject_wrong_birth_replaced_database_and_unlocked_or_linked_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let owner = std::process::id();
        let mut worker = Command::new("/bin/cat")
            .process_group(0)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = worker.id();
        let born = Process::open(pid as i32).unwrap().started().unwrap();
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
        let record = |start| format!("{owner} C00001 A1 {pid} {start} {dev} {ino}\n");
        fs::write(&dest, record(born + 1)).unwrap();
        assert_eq!(read(), None);
        fs::write(&dest, record(born).replace(" A1 ", " A2 ")).unwrap();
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
        let pinned = pin(root, "C00001", "A1", "codex").unwrap();
        let moved = root.join("unrelated");
        fs::rename(&dest, &moved).unwrap();
        assert!(!pinned.live(root));
        let replacement = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&dest)
            .unwrap();
        replacement.try_lock().unwrap();
        write!(&replacement, "{}", record(born)).unwrap();
        assert!(!pinned.live(root));
        fs::remove_file(&dest).unwrap();
        symlink(moved, dest).unwrap();
        assert!(!pinned.live(root));
        assert_eq!(read(), None);
        assert!(path(root, "../A1").is_none());
        assert!(worker.wait().unwrap().success());
    }
}
