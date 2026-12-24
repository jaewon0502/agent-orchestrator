//! Manager-owned CLI copies (cliver.py, §4.7). [`resolve`] reads the current one: no
//! discovery, probes, fallback to PATH, or changes to the pin state. [`pin`] makes the
//! first one, of a version this build was tested with or of a newer one that takes the flags the
//! adapter needs.

use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::{File, Metadata};
use std::io::{self, Read, Write as _};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use orch_harness::{WorkerAdapter, version};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::ports::WorkerFailure::{self, Drift, Transient};
use crate::state::StatePaths;

pub mod follow;

const MAX_STATE_BYTES: u64 = 1 << 20;
const MAX_LINKS: usize = 8;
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
    let hex = crate::hex::encode(&hash.finalize());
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

/// Keep the copy `exe` from being removed as long as the result lives: a run keeps the version
/// it was started with to its end (§4.7).
///
/// # Errors
/// [`Transient`] when the copy is gone: another version was taken meanwhile.
pub fn hold(exe: &Path) -> Result<File, WorkerFailure> {
    let copy = File::open(exe).map_err(|_| Transient)?;
    copy.lock_shared().map_err(|_| Transient)?;
    // It may have been removed while this waited for the lock.
    exe.symlink_metadata().map_err(|_| Transient)?;
    Ok(copy)
}

fn current(paths: &StatePaths, harness: &str, tested: &str) -> Result<PathBuf, WorkerFailure> {
    let dir = folder(paths, harness)?;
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
    if st["v"] != 1 || st["harness"] != harness {
        return Err(Drift);
    }
    kept(
        paths,
        harness,
        tested,
        &st,
        st["current"].as_str().ok_or(Drift)?,
    )
}

/// The folder of this harness's copies, each step of the way checked.
fn folder(paths: &StatePaths, harness: &str) -> Result<File, WorkerFailure> {
    if !valid_name(harness)
        || !paths.root.is_absolute()
        || paths.root.components().any(|c| c == Component::ParentDir)
    {
        return Err(Drift);
    }
    let root = open_at(None, paths.root.to_str().ok_or(Drift)?, true)?;
    let cli = open_at(Some(&root), "cli", true)?;
    open_at(Some(&cli), harness, true)
}

/// The executable of the copy of `v`, when the record in `st` still allows it.
fn kept(
    paths: &StatePaths,
    harness: &str,
    tested: &str,
    st: &Value,
    v: &str,
) -> Result<PathBuf, WorkerFailure> {
    let dir = folder(paths, harness)?;
    let parsed = version::parse_version(v).ok_or(Drift)?;
    if version::version_text(parsed) != v {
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
    let copy = paths.root.join("cli").join(harness).join(v);
    let parts = exe
        .strip_prefix(&copy)
        .ok()
        .and_then(|inside| {
            inside
                .iter()
                .map(|p| p.to_str())
                .collect::<Option<Vec<_>>>()
        })
        .ok_or(Drift)?;
    let (name, folders) = parts.split_last().ok_or(Drift)?;
    let expected = parts.iter().fold(copy, |path, part| path.join(part));
    if !(folders.is_empty() || in_bundle(folders))
        || !parts.iter().all(|part| valid_name(part))
        || exe.as_os_str() != expected.as_os_str()
    {
        return Err(Drift);
    }
    let mut folder = open_at(Some(&dir), v, true)?;
    for part in folders {
        folder = open_at(Some(&folder), part, true)?;
    }
    verify(open_at(Some(&folder), name, false)?, entry)?;
    Ok(expected)
}

/// The version whose copy `exe` is: the folder under the harness, however deep the executable
/// is below it.
pub(super) fn version_at<'a>(paths: &StatePaths, harness: &str, exe: &'a Path) -> Option<&'a str> {
    let dir = paths.root.join("cli").join(harness);
    exe.strip_prefix(dir).ok()?.iter().next()?.to_str()
}

/// Whether `folders` lead from an app bundle to its executables.
fn in_bundle(folders: &[&str]) -> bool {
    matches!(folders, [app, "Contents", "MacOS"] if app.ends_with(".app"))
}

/// Why [`pin`] made no copy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoPin {
    /// The CLI does not run, or prints no version.
    Unusable,
    /// The installed version, when it cannot be taken: it is older than the tested ones, lacks
    /// a flag orch needs, or was rejected before.
    Untested(String),
    /// Its files cannot be read, or the copy cannot be written.
    Io,
}

/// How long a CLI may take to print its version.
const VERSION_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a copy made just now may take: macOS checks all of a new program before it runs
/// it, some 300 MB of Claude Code.
const FIRST_RUN: Duration = Duration::from_secs(60);

/// The `X.Y.Z` that `exe --version` prints, with `env` set. `None` when it does not start,
/// fails or takes too long.
#[must_use]
pub fn version_of(exe: &Path, env: &[(&str, &str)]) -> Option<String> {
    version_within(exe, env, VERSION_TIMEOUT)
}

fn version_within(exe: &Path, env: &[(&str, &str)], limit: Duration) -> Option<String> {
    let version = version::parse_version(&printed(exe, &["--version"], env, limit)?)?;
    Some(version::version_text(version))
}

/// The free commands of `harness` whose help lists options. The first has those its adapter
/// passes: Codex takes them after `exec`, and the help of a CLI does not list those of its
/// commands.
fn helps(harness: &str) -> &'static [&'static [&'static str]] {
    match harness {
        "codex" => &[&["exec", "--help"]],
        "agy" => &[
            &["--help"],
            &["usage", "--help"],
            &["models", "--help"],
            &["acp", "--help"],
        ],
        _ => &[&["--help"]],
    }
}

/// The options that the help of `exe` lists, those of a further command after its name.
/// `None` when its first help cannot be read.
fn options(exe: &Path, harness: &str, env: &[(&str, &str)]) -> Option<BTreeSet<String>> {
    let mut all = BTreeSet::new();
    for (i, args) in helps(harness).iter().enumerate() {
        let help = printed(exe, args, env, VERSION_TIMEOUT);
        if i == 0 && help.is_none() {
            return None;
        }
        let scope = if i == 0 {
            String::new()
        } else {
            format!("{} ", args[0])
        };
        // A flag that a description only mentions is not one the CLI takes: an option's line
        // starts with a dash, and its description comes after a gap.
        all.extend(
            help.unwrap_or_default()
                .lines()
                .map(str::trim)
                .filter(|line| line.starts_with('-'))
                .flat_map(|line| {
                    line.split("  ")
                        .next()
                        .unwrap_or_default()
                        .split([',', ' ', '=', '['])
                })
                .filter(|word| word.starts_with('-'))
                .map(|flag| format!("{scope}{flag}")),
        );
    }
    Some(all)
}

/// Those of `flags` that are not among `options`.
fn lacks(options: Option<&BTreeSet<String>>, flags: &[&str]) -> Vec<String> {
    flags
        .iter()
        .filter(|flag| !options.is_some_and(|all| all.contains(**flag)))
        .map(|flag| (*flag).to_owned())
        .collect()
}

/// What the free command `exe args` prints on either stream (agy's help goes to stderr).
/// `None` when it does not start, fails or takes too long.
fn printed(exe: &Path, args: &[&str], env: &[(&str, &str)], limit: Duration) -> Option<String> {
    let mut command = Command::new(exe);
    command.args(args).envs(env.iter().copied());
    let (ok, bytes) = crate::platform::outcome(&mut command, "", limit).ok()?;
    ok.then(|| String::from_utf8_lossy(&bytes).into_owned())
}

/// What the first screen and `orch doctor` say of one adapter's CLI (§23.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    /// What the found CLI prints, within the detection's 3 s.
    pub version: Option<String>,
    /// The manager has a usable copy: it runs that one, whatever is installed.
    pub pinned: bool,
    /// The installed version is one this build was tested with.
    pub tested: bool,
}

/// The versions of this adapter's CLI this build was tested with.
#[must_use]
pub fn tested_range(adapter: &impl WorkerAdapter) -> &'static str {
    adapter.capability().tested_versions
}

/// What this build knows of the adapter's CLI, for the manager that follows it.
#[must_use]
pub fn capability(adapter: &impl WorkerAdapter) -> orch_harness::Capability {
    adapter.capability().clone()
}

/// The environment that keeps a CLI from updating itself (§4.7).
pub fn no_update_env(adapter: &impl WorkerAdapter) -> &'static [(&'static str, &'static str)] {
    adapter.capability().autoupdate_env
}

/// Look at the CLI `found` of `adapter` and at the manager's copy. Nothing is written.
#[must_use]
pub fn installed(
    paths: &StatePaths,
    adapter: &impl WorkerAdapter,
    found: Option<&Path>,
) -> Installed {
    let cap = adapter.capability();
    look(
        paths,
        cap.harness,
        cap.tested_versions,
        cap.autoupdate_env,
        found,
    )
}

fn look(
    paths: &StatePaths,
    harness: &str,
    tested: &str,
    env: &[(&str, &str)],
    found: Option<&Path>,
) -> Installed {
    let version = found.and_then(|exe| version_within(exe, env, Duration::from_secs(3)));
    let in_range = version
        .as_deref()
        .is_some_and(|v| version::version_in_range(version::parse_version(v), tested) == Ok(true));
    Installed {
        version,
        pinned: current(paths, harness, tested).is_ok(),
        tested: in_range,
    }
}

/// Pin a copy of the CLI `found` (as PATH names it) when the manager has no usable one, and
/// give the pinned version. Claude Code updates itself and keeps older builds beside the new
/// one: the newest tested one of those is taken when the installed one is not tested. Without
/// one, an installed version above the tested range is taken when its help lists every
/// flag the adapter needs (§4.7, owner decision 2026-12-08).
///
/// # Errors
/// See [`NoPin`]; the pin state is then as it was.
pub fn pin(
    paths: &StatePaths,
    adapter: &impl WorkerAdapter,
    found: &Path,
) -> Result<String, NoPin> {
    let cap = adapter.capability();
    pin_tested(
        paths,
        cap.harness,
        cap.tested_versions,
        cap.required_flags,
        cap.autoupdate_env,
        found,
    )
}

fn pin_tested(
    paths: &StatePaths,
    harness: &str,
    tested: &str,
    flags: &[&str],
    env: &[(&str, &str)],
    found: &Path,
) -> Result<String, NoPin> {
    let dir = paths.root.join("cli").join(harness);
    if let Ok(exe) = current(paths, harness, tested) {
        let version = version_at(paths, harness, &exe).ok_or(NoPin::Io)?;
        return Ok(version.to_owned());
    }
    let installed = version_of(found, env).ok_or(NoPin::Unusable)?;
    let real = found.canonicalize().map_err(|_| NoPin::Io)?;
    let name = named(found, harness)?;
    make_private(&dir)?;
    let state = read_state(&dir, harness)?;
    let was = state["current"].as_str().unwrap_or_default();
    // The vendor turned the current one away: only a newer one helps.
    let floor = (state["versions"][was]["stopped"]["why"] == "upgrade")
        .then(|| version::parse_version(was))
        .flatten();
    let takes = |v: &str| !refused(&state, v, tested) && version::parse_version(v) > floor;
    let previous = state["previous"].as_str().unwrap_or_default();
    let (version, source, how) = if in_range(&installed, tested) && takes(&installed) {
        (installed, real, "code_range")
    } else if takes(previous) && kept(paths, harness, tested, &state, previous).is_ok() {
        let previous = previous.to_owned();
        let _lock = locked(&dir)?;
        let mut state = read_state(&dir, harness)?;
        state["current"] = json!(previous);
        state["previous"] = Value::Null;
        save_state(&dir, &state)?;
        return Ok(previous);
    } else if let Some((version, build)) = older_builds(found)
        .into_iter()
        .find(|(v, _)| in_range(v, tested) && takes(v))
    {
        (version, build, "code_range")
    } else if above(&installed, tested) && takes(&installed) {
        (installed, real, "auto_free_check")
    } else {
        return Err(NoPin::Untested(installed));
    };
    let staged = Staged::new(&dir, &source, name, &version, env)?;
    let options = options(&staged.exe(), harness, env);
    // The bytes that are kept are the ones checked.
    if how == "auto_free_check" {
        let had = noted(&state, &version).unwrap_or_default();
        let keeps = options.as_ref().is_some_and(|takes| had.is_subset(takes));
        if !keeps || !lacks(options.as_ref(), flags).is_empty() {
            return Err(NoPin::Untested(version));
        }
    }
    let _lock = locked(&dir)?;
    let mut state = read_state(&dir, harness)?;
    staged.keep(&dir, &mut state, &version, &source, how, options)?;
    state["previous"] = Value::Null;
    state["current"] = json!(version);
    save_state(&dir, &state)?;
    current(paths, harness, tested).map_err(|_| NoPin::Io)?;
    Ok(version)
}

/// The options noted of the newest copy up to `version` that was not turned away.
fn noted(state: &Value, version: &str) -> Option<BTreeSet<String>> {
    let upto = version::parse_version(version);
    let flags = |entry: &Value| serde_json::from_value(entry["flags"].clone()).ok();
    let known = state["versions"].as_object()?.iter();
    known
        .filter(|(_, entry)| entry["rejected"].is_null())
        .map(|(v, entry)| (version::parse_version(v), entry))
        .filter(|(v, _)| v.is_some() && *v <= upto)
        .filter_map(|(v, entry)| Some((v, flags(entry)?)))
        .max_by_key(|(v, _)| *v)
        .map(|(_, flags)| flags)
}

fn in_range(v: &str, tested: &str) -> bool {
    version::version_in_range(version::parse_version(v), tested).is_ok_and(|inside| inside)
}

/// Whether the copy of `v` was turned away or stopped. A version rejected while it was not a
/// tested one is taken again once this build was tested with it (§4.7).
fn refused(state: &Value, v: &str, tested: &str) -> bool {
    let entry = &state["versions"][v];
    let since_tested = entry["rejected_in_range"] == false && in_range(v, tested);
    (!entry["rejected"].is_null() && !since_tested) || !entry["stopped"].is_null()
}

/// The name the copy of `found` gets.
fn named<'a>(found: &'a Path, harness: &str) -> Result<&'a str, NoPin> {
    found
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| valid_name(n) && valid_name(harness))
        .ok_or(NoPin::Unusable)
}

/// The pin state in `dir`. One this version cannot read, such as one another tool is writing,
/// stays as it is.
fn read_state(dir: &Path, harness: &str) -> Result<Value, NoPin> {
    match std::fs::read(dir.join("state.json")) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
            .ok()
            .filter(|s| s["v"] == 1 && s["harness"] == harness && s["versions"].is_object())
            .ok_or(NoPin::Io),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(
            json!({"v": 1, "harness": harness, "current": null, "previous": null, "versions": {}}),
        ),
        Err(_) => Err(NoPin::Io),
    }
}

fn save_state(dir: &Path, state: &Value) -> Result<(), NoPin> {
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|_| NoPin::Io)?;
    file.write_all(format!("{state:#}\n").as_bytes())
        .and_then(|()| file.as_file().sync_all())
        .map_err(|_| NoPin::Io)?;
    file.persist(dir.join("state.json"))
        .map_err(|_| NoPin::Io)?;
    Ok(())
}

/// Hold the pin state of `dir`, as the reference does, until the result is dropped. Nobody
/// runs a CLI or copies one while holding it.
fn locked(dir: &Path) -> Result<File, NoPin> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir.join(".lock"))
        .map_err(|_| NoPin::Io)?;
    file.lock().map_err(|_| NoPin::Io)?;
    Ok(file)
}

/// A copy of a build that runs, not yet among the kept ones.
struct Staged {
    stage: tempfile::TempDir,
    inside: PathBuf,
    sha256: String,
}

impl Staged {
    fn new(
        dir: &Path,
        source: &Path,
        name: &str,
        version: &str,
        env: &[(&str, &str)],
    ) -> Result<Self, NoPin> {
        let stage = tempfile::Builder::new()
            .prefix(".stage-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(dir)
            .map_err(|_| NoPin::Io)?;
        let (inside, sha256) = copy_build(source, name, stage.path()).map_err(|_| NoPin::Io)?;
        let staged = Self {
            stage,
            inside,
            sha256,
        };
        // The copy itself must run: a script that needs the files around it does not.
        if version_within(&staged.exe(), env, FIRST_RUN).as_deref() != Some(version) {
            return Err(NoPin::Unusable);
        }
        Ok(staged)
    }

    fn exe(&self) -> PathBuf {
        self.stage.path().join(&self.inside)
    }

    /// Move it to its place and record it in `state`.
    fn keep(
        self,
        dir: &Path,
        state: &mut Value,
        version: &str,
        source: &Path,
        how: &str,
        options: Option<BTreeSet<String>>,
    ) -> Result<(), NoPin> {
        let version_dir = dir.join(version);
        make_private(&version_dir)?;
        let top = self.inside.iter().next().ok_or(NoPin::Io)?;
        let kept = version_dir.join(top);
        // A bundle whose record was lost: a folder is not replaced by a rename as a file is.
        if kept.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            // A run needs the files of its bundle to the end (§4.7). A later look tries again.
            let old = File::open(version_dir.join(&self.inside)).ok();
            let runs = old.as_ref().map(File::try_lock);
            if matches!(runs, Some(Err(std::fs::TryLockError::WouldBlock))) {
                return Err(NoPin::Io);
            }
            std::fs::rename(&kept, self.stage.path().join(".old")).map_err(|_| NoPin::Io)?;
        }
        std::fs::rename(self.stage.path().join(top), &kept).map_err(|_| NoPin::Io)?;
        let exe = version_dir.join(&self.inside);
        let meta = exe.metadata().map_err(|_| NoPin::Io)?;
        state["versions"][version] = json!({
            "mode": "copy",
            "exe": exe.to_str().ok_or(NoPin::Io)?,
            "source_path": source.to_str(),
            "size": meta.len(),
            "mtime_ns": mtime_ns(&meta).ok_or(NoPin::Io)?,
            "sha256": self.sha256,
            "how": how,
            "promoted_at": utc_now().ok_or(NoPin::Io)?,
            "rejected": null,
            "stopped": null,
            "attempts": 0,
            "flags": options,
        });
        Ok(())
    }
}

/// The time now as the reference records it, `2026-12-22T09:00:00Z`.
fn utc_now() -> Option<String> {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let seconds = libc::time_t::try_from(since.ok()?.as_secs()).ok()?;
    // SAFETY: `tm` is plain data, and both pointers are valid for the call.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        (!libc::gmtime_r(&seconds, &mut tm).is_null()).then_some(tm)
    }?;
    Some(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    ))
}

/// Whether `v` is newer than every version `tested` holds.
fn above(v: &str, tested: &str) -> bool {
    // At or past every bound: outside the range, that is past its upper end.
    let newer = |clause: &str| {
        let clause = clause.trim();
        let bound = clause.trim_start_matches(['<', '>', '=']);
        let at_least = format!(">={bound}");
        version::version_in_range(version::parse_version(v), &at_least) == Ok(true)
    };
    version::parse_version(v).is_some() && tested.split(',').all(newer)
}

/// The other builds in the folder where Claude Code keeps them, each under its version, the
/// newest first. `found` leads there through its links; a build is a file or a link into an
/// app bundle.
fn older_builds(found: &Path) -> Vec<(String, PathBuf)> {
    let named = |path: &Path| {
        let name = path.file_name()?.to_str()?;
        let version = version::parse_version(name)?;
        (version::version_text(version) == name).then_some(version)
    };
    let next = |path: &PathBuf| Some(path.parent()?.join(path.read_link().ok()?));
    let installed = std::iter::successors(Some(found.to_owned()), next)
        .take(MAX_LINKS)
        .find(|path| named(path).is_some());
    let Some((installed, dir)) = installed.as_deref().and_then(|p| Some((p, p.parent()?))) else {
        return Vec::new();
    };
    let mut builds: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path != installed && path.is_file())
        .filter_map(|path| Some((named(&path)?, path.canonicalize().ok()?)))
        .collect();
    builds.sort_by_key(|b| std::cmp::Reverse(b.0));
    builds
        .into_iter()
        .map(|(v, path)| (version::version_text(v), path))
        .collect()
}

fn make_private(dir: &Path) -> Result<(), NoPin> {
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            open_at(None, dir.to_str().ok_or(NoPin::Io)?, true)
                .map(drop)
                .map_err(|_| NoPin::Io)
        }
        Err(_) => Err(NoPin::Io),
    }
}

/// Copy the build whose executable is `source` into the folder `into`: the executable as
/// `name`, or the whole app bundle it is in. macOS ends an executable at once that was signed
/// with its bundle and runs without it. Gives where the executable is in `into`, and its hash.
fn copy_build(source: &Path, name: &str, into: &Path) -> io::Result<(PathBuf, String)> {
    let parts: Vec<&str> = source.iter().filter_map(|p| p.to_str()).collect();
    let bundled = parts
        .len()
        .checked_sub(4)
        .is_some_and(|i| in_bundle(&parts[i..i + 3]) && parts[i..].iter().all(|p| valid_name(p)));
    let app = source.ancestors().nth(3).filter(|_| bundled);
    let Some((app, folder)) = app.and_then(|app| Some((app, app.parent()?))) else {
        return Ok((name.into(), copy_exe(source, &into.join(name))?));
    };
    let inside = |path: &Path| path.strip_prefix(folder).map(Path::to_owned);
    let exe = inside(source).map_err(io::Error::other)?;
    let mut hash = None;
    let mut left = vec![app.to_owned()];
    while let Some(path) = left.pop() {
        let copy = into.join(inside(&path).map_err(io::Error::other)?);
        let kind = path.symlink_metadata()?.file_type();
        if kind.is_dir() {
            std::fs::DirBuilder::new().mode(0o700).create(copy)?;
            for entry in std::fs::read_dir(&path)? {
                left.push(entry?.path());
            }
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(path.read_link()?, copy)?;
        } else {
            let copied = copy_exe(&path, &copy)?;
            if path == source {
                hash = Some(copied);
            }
        }
    }
    Ok((exe, hash.ok_or(io::ErrorKind::NotFound)?))
}

/// Copy `source` to the new file `dest` (0700) and give the copy's `sha256:<hex>`.
fn copy_exe(source: &Path, dest: &Path) -> io::Result<String> {
    let mut from = File::open(source)?;
    let mut to = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(dest)?;
    let mut hash = Sha256::new();
    let mut block = vec![0; 1024 * 1024];
    loop {
        let n = from.read(&mut block)?;
        if n == 0 {
            break;
        }
        hash.update(&block[..n]);
        to.write_all(&block[..n])?;
    }
    to.sync_all()?;
    Ok(format!("sha256:{}", crate::hex::encode(&hash.finalize())))
}

#[cfg(test)]
mod tests {
    use super::*;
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

    /// A CLI that prints `version`, at `path`. A shell writes it, so a test thread that forks
    /// meanwhile does not keep it open, which Linux refuses to run (ETXTBSY).
    fn cli(path: &Path, version: &str) {
        let text = format!("#!/bin/sh\necho '{version} (fake)'\n");
        let status = Command::new("sh")
            .args(["-c", r#"printf '%s' "$1" > "$2" && chmod 755 "$2""#, "sh"])
            .arg(text)
            .arg(path)
            .status();
        assert!(status.unwrap().success());
    }

    #[test]
    fn the_first_pin_is_a_tested_copy_that_stays() {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let base = root.path().canonicalize().unwrap();
        let paths = StatePaths::new(&base);
        fs::DirBuilder::new()
            .mode(0o700)
            .create(base.join("cli"))
            .unwrap();
        let builds = base.join("versions");
        fs::create_dir(&builds).unwrap();
        let found = base.join("fake");
        let pin = |tested| pin_tested(&paths, "fake", tested, &["--needed"], &[], &found);

        // The installed build is newer than the tested ones; the newest tested one is taken.
        for v in ["1.2.1", "1.2.3", "1.4.0"] {
            cli(&builds.join(v), v);
        }
        symlink(builds.join("1.4.0"), &found).unwrap();
        assert_eq!(pin("==9.0.0"), Err(NoPin::Untested("1.4.0".into())));
        assert_eq!(pin(TESTED), Ok("1.2.3".into()));
        let exe = current(&paths, "fake", TESTED).unwrap();
        assert_eq!(exe, base.join("cli/fake/1.2.3/fake"));

        // An update of the installed CLI changes nothing about the copy.
        fs::remove_dir_all(&builds).unwrap();
        assert_eq!(pin(TESTED), Ok("1.2.3".into()));

        // A damaged copy is made again; a version once rejected is not.
        fs::remove_file(&found).unwrap();
        cli(&found, "1.2.3");
        fs::write(&exe, "#!/bin/sh\n").unwrap();
        assert_eq!(pin(TESTED), Ok("1.2.3".into()));
        let state = base.join("cli/fake/state.json");
        let mut value: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
        value["versions"]["1.2.3"]["rejected"] = json!("drift");
        fs::write(&state, value.to_string()).unwrap();
        assert_eq!(pin(TESTED), Err(NoPin::Untested("1.2.3".into())));
    }

    /// Claude Code 2.1.349 and later: macOS ends a copy of the executable alone.
    #[test]
    fn a_cli_in_an_app_bundle_is_copied_with_its_bundle() {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let base = root.path().canonicalize().unwrap();
        let paths = StatePaths::new(&base);
        fs::DirBuilder::new()
            .mode(0o700)
            .create(base.join("cli"))
            .unwrap();
        let builds = base.join("versions");
        let found = base.join("fake");
        for v in ["1.2.3", "1.4.0"] {
            let app = builds.join(format!("bundles/{v}@ab12/fake.app"));
            let exe = app.join("Contents/MacOS/fake");
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            // As the signature does, it wants the files of its bundle.
            let text = format!(
                "#!/bin/sh\ncd \"$(dirname \"$(readlink -f \"$0\")\")/..\" && cat Info.plist Link >/dev/null && echo {v}\n"
            );
            fs::write(&exe, text).unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
            fs::write(app.join("Contents/Info.plist"), "plist").unwrap();
            symlink("Info.plist", app.join("Contents/Link")).unwrap();
            symlink(exe, builds.join(v)).unwrap();
        }
        symlink("versions/1.4.0", &found).unwrap();
        let pin = || pin_tested(&paths, "fake", TESTED, &[], &[], &found);

        // The installed build is not tested, so the older one beside it is taken.
        assert_eq!(pin(), Ok("1.2.3".into()));
        let copy = base.join("cli/fake/1.2.3/fake.app/Contents/MacOS/fake");
        assert_eq!(current(&paths, "fake", TESTED), Ok(copy.clone()));
        fs::remove_dir_all(&builds).unwrap();
        assert_eq!(version_of(&copy, &[]).as_deref(), Some("1.2.3"));
        assert_eq!(pin(), Ok("1.2.3".into()));

        // No link on the way to the executable, and nothing but a bundle in between.
        let macos = copy.parent().unwrap();
        let moved = base.join("moved");
        fs::rename(macos, &moved).unwrap();
        symlink(&moved, macos).unwrap();
        assert!(current(&paths, "fake", TESTED).is_err());
        fs::remove_file(macos).unwrap();
        fs::rename(&moved, macos).unwrap();
        assert!(current(&paths, "fake", TESTED).is_ok());
        let state = base.join("cli/fake/state.json");
        let text = fs::read_to_string(&state).unwrap();
        fs::write(&state, text.replace("fake.app/Contents", "fake.app/Other")).unwrap();
        assert_eq!(current(&paths, "fake", TESTED), Err(Drift));
    }

    #[test]
    fn a_bundle_whose_record_was_lost_is_pinned_again() {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let base = root.path().canonicalize().unwrap();
        let paths = StatePaths::new(&base);
        fs::DirBuilder::new()
            .mode(0o700)
            .create(base.join("cli"))
            .unwrap();
        let found = base.join("fake.app/Contents/MacOS/fake");
        fs::create_dir_all(found.parent().unwrap()).unwrap();
        cli(&found, "1.2.3");
        for _ in 0..2 {
            let pinned = pin_tested(&paths, "fake", TESTED, &[], &[], &found);
            assert_eq!(pinned, Ok("1.2.3".into()));
            fs::remove_file(base.join("cli/fake/state.json")).unwrap();
        }
        let left = fs::read_dir(base.join("cli/fake")).unwrap().count();
        assert_eq!(left, 2, "only the version folder and the lock");

        let copy = base.join("cli/fake/1.2.3/fake.app/Contents/MacOS/fake");
        let run = hold(&copy).unwrap();
        let pin = || pin_tested(&paths, "fake", TESTED, &[], &[], &found);
        assert_eq!(pin(), Err(NoPin::Io));
        assert!(copy.exists(), "a run still has the bundle");
        drop(run);
        assert_eq!(pin(), Ok("1.2.3".into()));
    }

    #[test]
    fn a_newer_cli_is_pinned_when_its_help_lists_the_needed_flags() {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let base = root.path().canonicalize().unwrap();
        let paths = StatePaths::new(&base);
        fs::DirBuilder::new()
            .mode(0o700)
            .create(base.join("cli"))
            .unwrap();
        let found = base.join("fake");
        let install = |version: &str, help: &str| {
            let script = format!(
                "#!/bin/sh\nif [ \"$1\" = --help ]; then\ncat >&2 <<'E'\n{help}\nE\nelse echo {version}; fi\n"
            );
            fs::write(&found, script).unwrap();
            fs::set_permissions(&found, fs::Permissions::from_mode(0o755)).unwrap();
        };
        let pin = || pin_tested(&paths, "fake", TESTED, &["-p", "--model"], &[], &found);
        let state = base.join("cli/fake/state.json");

        let help = "Usage: fake\n  -p, --print      Print\n  --model <name>   A model";
        // A flag that is gone, one only a description names, and an older version.
        for (version, help) in [
            ("1.4.0", "  -p, --print      Print"),
            ("1.4.0", "  -p, --print      Print\n  --other  See --model"),
            ("1.1.0", help),
        ] {
            install(version, help);
            assert_eq!(pin(), Err(NoPin::Untested(version.into())));
            assert!(!state.exists());
        }
        install("1.4.0", help);
        assert_eq!(pin(), Ok("1.4.0".into()));
        assert_eq!(
            current(&paths, "fake", TESTED).unwrap(),
            base.join("cli/fake/1.4.0/fake")
        );
        // With its copy lost, another build is compared with what was noted of it.
        fs::remove_dir_all(base.join("cli/fake/1.4.0")).unwrap();
        install("1.5.0", help);
        assert_eq!(pin(), Ok("1.5.0".into()));
        fs::remove_dir_all(base.join("cli/fake/1.5.0")).unwrap();
        let more = format!("{help}\n  --new   One more");
        install("1.5.0", &more);
        assert_eq!(pin(), Ok("1.5.0".into()));
        fs::remove_dir_all(base.join("cli/fake/1.5.0")).unwrap();
        for version in ["1.5.0", "1.6.0"] {
            install(version, help);
            assert_eq!(pin(), Err(NoPin::Untested(version.into())), "--new is gone");
        }
        install("1.6.0", &more);
        assert_eq!(pin(), Ok("1.6.0".into()));
        let value: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
        let entry = &value["versions"]["1.6.0"];
        assert_eq!(entry["how"], "auto_free_check");
        assert_eq!(entry["promoted_at"].as_str().unwrap().len(), 20);
    }

    /// Only Linux refuses to run a file that is open for writing.
    #[test]
    fn a_cli_that_is_still_open_for_writing_is_asked_again() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("fake");
        cli(&exe, "1.2.3");
        let open = fs::OpenOptions::new().append(true).open(&exe).unwrap();
        let closing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(open);
        });
        assert_eq!(version_of(&exe, &[]).as_deref(), Some("1.2.3"));
        closing.join().unwrap();
    }

    #[test]
    fn a_cli_whose_copy_does_not_run_is_not_pinned() {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let base = root.path().canonicalize().unwrap();
        let paths = StatePaths::new(&base);
        fs::DirBuilder::new()
            .mode(0o700)
            .create(base.join("cli"))
            .unwrap();
        let found = base.join("fake");
        cli(&base.join("inner"), "1.2.3");
        // It needs the file beside it.
        fs::write(&found, "#!/bin/sh\nexec \"$(dirname \"$0\")/inner\"\n").unwrap();
        fs::set_permissions(&found, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(version_of(&found, &[]).as_deref(), Some("1.2.3"));
        assert_eq!(
            pin_tested(&paths, "fake", TESTED, &[], &[], &found),
            Err(NoPin::Unusable)
        );
        assert!(!base.join("cli/fake/state.json").exists());
        assert_eq!(version_of(&base.join("missing"), &[]), None);
    }

    #[test]
    fn a_look_at_a_cli_tells_its_version_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StatePaths::new(dir.path().join("state"));
        let exe = dir.path().join("cli");
        for (prints, version, tested) in [
            ("1.2.9 (Fake)", Some("1.2.9"), true),
            ("9.0.0", Some("9.0.0"), false),
            ("no version", None, false),
        ] {
            std::fs::write(&exe, format!("#!/bin/sh\necho '{prints}'\n")).unwrap();
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
            let seen = look(&paths, "fake", TESTED, &[], Some(&exe));
            assert_eq!(seen.version.as_deref(), version);
            assert_eq!((seen.tested, seen.pinned), (tested, false));
        }
        assert!(!paths.root.exists());
        // The manager's own copy is what counts when nothing is installed.
        let pin = Pin::new();
        let seen = look(&StatePaths::new(pin.root.path()), "fake", TESTED, &[], None);
        assert_eq!(
            (seen.version, seen.tested, seen.pinned),
            (None, false, true)
        );
    }
}
