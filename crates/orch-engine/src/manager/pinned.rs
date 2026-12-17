//! Read an existing manager-owned CLI copy (cliver.py, §4.7). No discovery,
//! probes, fallback to PATH, or changes to the manager's pin state.

use std::ffi::CString;
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use orch_harness::{WorkerAdapter, version};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::ports::WorkerFailure::{self, Drift, Transient};
use crate::state::StatePaths;

const MAX_STATE_BYTES: u64 = 1 << 20;
const READ: i32 = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;

fn valid_name(name: &str) -> bool {
    name.as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn unavailable(err: io::Error) -> WorkerFailure {
    match err.raw_os_error() {
        Some(libc::ELOOP | libc::ENOTDIR) => Drift,
        _ => Transient,
    }
}

// Resolve each managed component relative to its already checked directory.
// O_NONBLOCK prevents a substituted FIFO from stalling the manager.
fn open_at(parent: Option<&File>, name: &str, directory: bool) -> Result<File, WorkerFailure> {
    let dir = parent.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd);
    let name = CString::new(name).map_err(|_| Drift)?;
    let flags = READ | if directory { libc::O_DIRECTORY } else { 0 };
    // SAFETY: parent and the nul-terminated name live through the call. No creation flags.
    let fd = unsafe { libc::openat(dir, name.as_ptr(), flags) };
    if fd < 0 {
        return Err(unavailable(io::Error::last_os_error()));
    }
    // SAFETY: openat returned a new descriptor that this file takes ownership of.
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata().map_err(unavailable)?;
    // SAFETY: getuid has no preconditions.
    if meta.uid() != unsafe { libc::getuid() }
        || (directory && meta.mode() & 0o7777 != 0o700)
        || (!directory && (!meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o7022 != 0))
    {
        return Err(Drift);
    }
    Ok(file)
}

fn mtime_ns(meta: &Metadata) -> Option<i64> {
    meta.mtime()
        .checked_mul(1_000_000_000)?
        .checked_add(meta.mtime_nsec())
}

fn verify(mut file: File, entry: &Value) -> Result<(), WorkerFailure> {
    let meta = file.metadata().map_err(unavailable)?;
    if meta.mode() & 0o100 == 0
        || entry["size"].as_u64() != Some(meta.len())
        || entry["mtime_ns"].as_i64() != Some(mtime_ns(&meta).ok_or(Drift)?)
    {
        return Err(Drift);
    }
    let mut hash = Sha256::new();
    let mut block = [0; 64 * 1024];
    loop {
        let n = file.read(&mut block).map_err(unavailable)?;
        if n == 0 {
            break;
        }
        hash.update(&block[..n]);
    }
    let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if entry["sha256"] != format!("sha256:{hex}") {
        return Err(Drift);
    }
    Ok(())
}

/// Resolve only the current, usable copy belonging to this adapter.
///
/// # Errors
/// A missing or unreadable file is transient. An invalid record, disallowed
/// version, or changed executable is harness drift.
pub fn resolve(paths: &StatePaths, adapter: &impl WorkerAdapter) -> Result<PathBuf, WorkerFailure> {
    let cap = adapter.capability();
    if adapter.harness() != cap.harness {
        return Err(Drift);
    }
    current(paths, cap.harness, cap.tested_versions)
}

fn current(paths: &StatePaths, harness: &str, tested: &str) -> Result<PathBuf, WorkerFailure> {
    if !valid_name(harness)
        || !paths.root.is_absolute()
        || paths.root.components().any(|c| c == Component::ParentDir)
    {
        return Err(Drift);
    }
    let root = open_at(None, paths.root.to_str().ok_or(Drift)?, true)?;
    let cli = open_at(Some(&root), "cli", true)?;
    let dir = open_at(Some(&cli), harness, true)?;
    let state = open_at(Some(&dir), "state.json", false)?;
    let mut bytes = Vec::new();
    state
        .take(MAX_STATE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(unavailable)?;
    if bytes.len() as u64 > MAX_STATE_BYTES {
        return Err(Drift);
    }
    let st: Value = serde_json::from_slice(&bytes).map_err(|_| Drift)?;
    let v = st["current"].as_str().ok_or(Drift)?;
    let parsed = version::parse_version(v).ok_or(Drift)?;
    if st["v"] != 1 || st["harness"] != harness || version::version_text(parsed) != v {
        return Err(Drift);
    }
    let entry = &st["versions"][v];
    if entry["mode"] != "copy" || !entry["rejected"].is_null() || !entry["stopped"].is_null() {
        return Err(Drift);
    }
    let promoted = matches!(
        entry["how"].as_str(),
        Some("auto_free_check" | "paid_conformance")
    ) && entry["promoted_at"].as_str().is_some_and(|s| !s.is_empty());
    if !version::version_allowed(Some(parsed), tested, promoted.then_some(v)).map_err(|_| Drift)? {
        return Err(Drift);
    }
    let exe = Path::new(entry["exe"].as_str().ok_or(Drift)?);
    let name = exe.file_name().and_then(|n| n.to_str()).ok_or(Drift)?;
    let expected = paths.root.join("cli").join(harness).join(v).join(name);
    if !valid_name(name) || exe.as_os_str() != expected.as_os_str() {
        return Err(Drift);
    }
    let version_dir = open_at(Some(&dir), v, true)?;
    verify(open_at(Some(&version_dir), name, false)?, entry)?;
    Ok(expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};

    const VERSION: &str = "1.2.3";
    const TESTED: &str = ">=1.2,<1.3";

    struct Pin {
        root: tempfile::TempDir,
        exe: PathBuf,
        path: PathBuf,
        state: Value,
    }

    impl Pin {
        fn new() -> Self {
            let root = tempfile::Builder::new()
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir()
                .unwrap();
            let dir = root.path().join("cli/fake");
            let exe = dir.join(VERSION).join("fake-worker");
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(exe.parent().unwrap())
                .unwrap();
            fs::write(&exe, b"abc").unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
            let modified = exe
                .metadata()
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap();
            let path = dir.join("state.json");
            let state = json!({
                "v": 1, "harness": "fake", "current": VERSION,
                "versions": { (VERSION): {
                    "mode": "copy", "exe": exe, "size": 3, "mtime_ns": modified.as_nanos(),
                    "sha256": "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
                    "rejected": null, "how": "code_range"
                }}
            });
            let pin = Self {
                root,
                exe,
                path,
                state,
            };
            pin.save(&pin.state);
            pin
        }

        fn save(&self, value: &Value) {
            fs::write(&self.path, value.to_string()).unwrap();
            fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600)).unwrap();
        }

        fn read(&self, tested: &str) -> Result<PathBuf, WorkerFailure> {
            current(&StatePaths::new(self.root.path()), "fake", tested)
        }
    }

    #[test]
    fn only_a_promoted_copy_can_run_outside_the_tested_range() {
        let pin = Pin::new();
        assert_eq!(pin.read(TESTED).unwrap(), pin.exe);
        for how in ["auto_free_check", "paid_conformance"] {
            let mut state = pin.state.clone();
            state["versions"][VERSION]["how"] = json!(how);
            pin.save(&state);
            assert_eq!(pin.read("<1"), Err(Drift));
            state["versions"][VERSION]["promoted_at"] = json!("2026-12-11T00:00:00Z");
            pin.save(&state);
            assert_eq!(pin.read("<1").unwrap(), pin.exe);
            assert_eq!(pin.read("bad range"), Err(Drift));
        }
    }

    #[test]
    fn unusable_current_never_falls_back_to_another_file() {
        let pin = Pin::new();
        for (key, bad) in [
            ("mode", json!("path")),
            ("exe", json!(pin.root.path().join("elsewhere"))),
            ("stopped", json!({"why": "drift"})),
            ("rejected", json!("unsupported")),
            ("size", json!(4)),
            ("mtime_ns", json!(0)),
            ("sha256", json!("wrong")),
        ] {
            let mut state = pin.state.clone();
            state["versions"][VERSION][key] = bad;
            pin.save(&state);
            assert_eq!(pin.read(TESTED), Err(Drift), "{key}");
        }
        pin.save(&pin.state);
        fs::set_permissions(&pin.exe, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(pin.read(TESTED), Err(Drift));
    }

    #[test]
    fn rejects_foreign_broken_and_oversize_state() {
        let pin = Pin::new();
        for (key, bad) in [
            ("v", json!(2)),
            ("harness", json!("other")),
            ("current", json!("../1.2.3")),
        ] {
            let mut state = pin.state.clone();
            state[key] = bad;
            pin.save(&state);
            assert_eq!(pin.read(TESTED), Err(Drift));
        }
        fs::write(&pin.path, b"{").unwrap();
        assert_eq!(pin.read(TESTED), Err(Drift));
        let padded = format!("{}{}", pin.state, " ".repeat(MAX_STATE_BYTES as usize));
        fs::write(&pin.path, padded).unwrap();
        assert_eq!(pin.read(TESTED), Err(Drift));
    }

    #[test]
    fn loss_of_privacy_or_of_the_managed_copy_stops_resolution() {
        let pin = Pin::new();
        fs::set_permissions(pin.root.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(pin.read(TESTED), Err(Drift));
        fs::set_permissions(pin.root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_file(&pin.exe).unwrap();
        assert_eq!(pin.read(TESTED), Err(Transient));
    }

    #[test]
    fn links_cannot_substitute_a_valid_copy_or_control_record() {
        let pin = Pin::new();
        for path in [
            &pin.exe,
            &pin.path,
            pin.exe.parent().unwrap(),
            pin.path.parent().unwrap(),
        ] {
            let moved = pin.root.path().join("moved");
            fs::rename(path, &moved).unwrap();
            symlink(&moved, path).unwrap();
            assert!(pin.read(TESTED).is_err());
            fs::remove_file(path).unwrap();
            fs::rename(&moved, path).unwrap();
        }
        fs::hard_link(&pin.exe, pin.root.path().join("other")).unwrap();
        assert_eq!(pin.read(TESTED), Err(Drift));
    }
}
