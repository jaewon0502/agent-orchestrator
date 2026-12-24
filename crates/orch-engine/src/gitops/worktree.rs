//! Work trees of `src/orch/gitops.py` (§7.1): writing files into an empty directory
//! without following symlinks, extracting an archive for a read-only snapshot, and reading
//! a worker's files for collection. Every unsafe call is in the [`sys`] module at the end.
//!
//! Work-tree paths are bytes, as tree paths are; messages show them as the globs see them.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::blobhash::{BlobHasher, ObjectFormat};
use super::canonical::{CanonicalError, TreeEntry, glob_text, realpath};
use super::runner::absolute;
use super::{EXEC_MODE, FILE_MODE, SYMLINK_MODE};
use crate::pystr::py_repr;

/// Largest file collection reads (P1a-DEFAULT).
pub const DEFAULT_MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Most paths one collection takes (P1a-DEFAULT).
pub const DEFAULT_MAX_FILES: usize = 200_000;
/// Bytes of new content (blobs not yet stored, each counted once) one collection may write.
pub const DEFAULT_MAX_NEW_BYTES: u64 = 1024 * 1024 * 1024;
/// Bytes of new or changed files one collection reads and hashes, stored or not.
pub const DEFAULT_MAX_READ_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// `fastimport.unpackLimit` of the collector's fast-import: always loose objects.
pub const FAST_IMPORT_UNPACK_LIMIT: u64 = 1_000_000_000;
/// Bytes of `ls-files --others` output one collection reads before it gives up.
pub const MAX_LIST_BYTES: usize = 64 * 1024 * 1024;
/// Untracked paths collection never takes, whatever the repository's .gitignore says.
pub const UNTRACKED_EXCLUDES: &[&str] = &["**/__pycache__/*.py[co]"];
/// Timeout of listing untracked files (a FIFO git opens blocks it until then).
pub const LIST_TIMEOUT: Duration = Duration::from_secs(60);
/// How often a path that changes type while it is read is read again.
pub const TYPE_CHANGE_TRIES: usize = 3;
/// Paths [`super::Canonical::uncollected`] names, and entries it walks to add up bytes.
pub const UNCOLLECTED_MAX_PATHS: usize = 20;
pub const UNCOLLECTED_WALK_MAX: usize = 10_000;
/// Tool caches a worker's test run leaves: not reported as uncollected.
pub const UNCOLLECTED_SKIP_DIRS: &[&str] =
    &["__pycache__", ".pytest_cache", ".mypy_cache", ".ruff_cache"];
/// [`super::Canonical::wholly_ignored`] checks nothing in a tree with more .gitignore files.
pub const IGNORE_CHECK_MAX_FILES: usize = 1000;

/// The work tree cannot be collected. `refused`: the tree itself is the cause (over a
/// limit, a path the manager may not read, a FIFO `.gitignore`), so collecting it again
/// fails the same way; otherwise a retry can pass (a listing timeout, a racing path).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollectError {
    pub refused: bool,
    pub message: String,
}

impl CollectError {
    pub(crate) fn retry(message: impl Into<String>) -> Self {
        Self {
            refused: false,
            message: message.into(),
        }
    }

    pub(crate) fn refused(message: impl Into<String>) -> Self {
        Self {
            refused: true,
            message: message.into(),
        }
    }
}

impl fmt::Display for CollectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CollectError {}

/// A tree or archive cannot be written safely, or does not match its tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotError(pub String);

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SnapshotError {}

/// One collector snapshot (§7.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WipSnapshot {
    pub commit: String,
    pub tree: String,
    /// The tree differs from the previous snapshot (or the start tree on the first one).
    pub changed: bool,
}

/// Work-tree paths a snapshot leaves out (DN-22): untracked ignored files and directories
/// (`dir/`) and nested repositories (`dir/`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Uncollected {
    /// The first few, sorted.
    pub paths: Vec<OsString>,
    /// How many more were found.
    pub more: usize,
    /// Regular files among all of them (directories walked up to a cap).
    pub bytes: u64,
}

impl Uncollected {
    #[must_use]
    pub fn count(&self) -> usize {
        self.paths.len() + self.more
    }
}

/// What a read-only snapshot wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotResult {
    /// Regular files written.
    pub files: Vec<OsString>,
    /// Symlinks, hardlinks, devices and FIFOs (§7.1 R0).
    pub skipped: Vec<OsString>,
}

/// `.git` in any letter case. No non-ASCII letter case-folds to one of these, so the ASCII
/// comparison is the reference's `casefold`.
pub(crate) fn is_git_component(comp: &[u8]) -> bool {
    comp.eq_ignore_ascii_case(b".git")
}

/// A path as messages show it.
pub(crate) fn shown(path: &[u8]) -> String {
    glob_text(OsStr::from_bytes(path)).into_owned()
}

fn shown_repr(path: &[u8]) -> String {
    py_repr(&shown(path))
}

/// The components of a tree path; refuses anything a valid tree cannot hold.
pub(crate) fn tree_parts(path: &[u8]) -> Result<Vec<&[u8]>, SnapshotError> {
    let parts: Vec<&[u8]> = path.split(|b| *b == b'/').collect();
    for comp in &parts {
        if matches!(*comp, b"" | b"." | b"..") || comp.contains(&0) || is_git_component(comp) {
            return Err(SnapshotError(format!(
                "unsafe path in tree: {}",
                shown_repr(path)
            )));
        }
    }
    Ok(parts)
}

/// `strerror` of an OS error, as `OSError.strerror` gives it.
fn strerror(e: &io::Error) -> String {
    let text = e.to_string();
    match text.rfind(" (os error ") {
        Some(i) => text[..i].to_owned(),
        None => text,
    }
}

/// `str(OSError)` of a call on `path`.
pub(crate) fn os_error_text(e: &io::Error, path: &Path) -> String {
    match e.raw_os_error() {
        Some(n) => format!(
            "[Errno {n}] {}: {}",
            strerror(e),
            py_repr(&glob_text(path.as_os_str()))
        ),
        None => e.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Safe writing into an empty directory

/// `dest` made absolute; created with `mode` when missing, refused when it is anything but
/// an empty real directory.
pub(crate) fn prepare_empty_dir(dest: &Path, mode: u32) -> Result<PathBuf, CanonicalError> {
    let dest = absolute(dest);
    match sys::lstat_path(&dest) {
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
            std::fs::create_dir(&dest)?;
            sys::chmod_path(&dest, mode)?;
            return Ok(dest);
        }
        Err(e) => return Err(e.into()),
        Ok(st) if st.kind != Kind::Dir => {
            return Err(SnapshotError(format!(
                "destination is not a directory: {}",
                dest.display()
            ))
            .into());
        }
        Ok(_) => {}
    }
    if std::fs::read_dir(&dest)?.next().is_some() {
        return Err(SnapshotError(format!("destination is not empty: {}", dest.display())).into());
    }
    Ok(dest)
}

/// Creates files, directories and symlinks under a root without following symlinks:
/// directories are entered with `O_NOFOLLOW|O_DIRECTORY` relative to their parent, files
/// are created with `O_EXCL|O_NOFOLLOW`. Only the chain of the current directory is open.
pub(crate) struct DirWriter {
    root: OwnedFd,
    dir_mode: u32,
    stack: Vec<(Vec<u8>, OwnedFd)>,
    /// The name the last call that can fail was made on (none for `fchmod`), so an error
    /// reads as the reference's `OSError` with its file name.
    at: Option<Vec<u8>>,
}

impl DirWriter {
    pub(crate) fn new(root: &Path, dir_mode: u32) -> io::Result<Self> {
        Ok(Self {
            root: sys::open_path(root, sys::O_DIR)?,
            dir_mode,
            stack: Vec::new(),
            at: None,
        })
    }

    fn enter(&mut self, parts: &[&[u8]]) -> io::Result<RawFd> {
        let keep = self
            .stack
            .iter()
            .zip(parts)
            .take_while(|((name, _), part)| name.as_slice() == **part)
            .count();
        self.stack.truncate(keep);
        for comp in &parts[keep..] {
            let fd = self.current();
            self.at = Some(comp.to_vec());
            let created = match sys::mkdir_at(fd, comp, 0o700) {
                Ok(()) => true,
                Err(e) if e.raw_os_error() == Some(libc::EEXIST) => false,
                Err(e) => return Err(e),
            };
            let next = sys::open_at(fd, comp, sys::O_DIR, 0)?;
            if created {
                self.at = None;
                sys::fchmod(&next, self.dir_mode)?;
            }
            self.stack.push((comp.to_vec(), next));
        }
        Ok(self.current())
    }

    fn current(&self) -> RawFd {
        self.stack
            .last()
            .map_or(self.root.as_raw_fd(), |(_, fd)| fd.as_raw_fd())
    }

    pub(crate) fn mkdir(&mut self, parts: &[&[u8]]) -> io::Result<()> {
        self.enter(parts).map(|_| ())
    }

    /// A new file at `parts`, `mode` set; an existing name fails with `EEXIST`.
    pub(crate) fn create(&mut self, parts: &[&[u8]], mode: u32) -> io::Result<File> {
        let (leaf, dirs) = parts.split_last().ok_or(io::ErrorKind::InvalidInput)?;
        let parent = self.enter(dirs)?;
        self.at = Some(leaf.to_vec());
        let fd = sys::open_at(parent, leaf, sys::O_NEW_FILE, 0o600)?;
        self.at = None;
        sys::fchmod(&fd, mode)?;
        Ok(File::from(fd))
    }

    pub(crate) fn symlink(&mut self, parts: &[&[u8]], target: &[u8]) -> io::Result<()> {
        let (leaf, dirs) = parts.split_last().ok_or(io::ErrorKind::InvalidInput)?;
        let parent = self.enter(dirs)?;
        self.at = Some(leaf.to_vec());
        sys::symlink_at(target, parent, leaf)
    }

    /// `e`, from the last call, as `str(OSError)` reads.
    pub(crate) fn error_text(&self, e: &io::Error) -> String {
        match (&self.at, e.raw_os_error()) {
            (Some(name), _) => os_error_text(e, Path::new(OsStr::from_bytes(name))),
            (None, Some(n)) => format!("[Errno {n}] {}", strerror(e)),
            (None, None) => e.to_string(),
        }
    }
}

/// The components of an archive member's name.
fn tar_parts(name: &[u8]) -> Result<Vec<&[u8]>, SnapshotError> {
    if name.starts_with(b"/") {
        return Err(SnapshotError(format!(
            "absolute name in archive: {}",
            shown_repr(name)
        )));
    }
    let parts: Vec<&[u8]> = name
        .split(|b| *b == b'/')
        .filter(|c| !matches!(*c, b"" | b"."))
        .collect();
    if parts.iter().any(|c| *c == b"..") {
        return Err(SnapshotError(format!(
            "'..' in archive name: {}",
            shown_repr(name)
        )));
    }
    if parts.iter().any(|c| c.contains(&0) || is_git_component(c)) {
        return Err(SnapshotError(format!(
            "unsafe name in archive: {}",
            shown_repr(name)
        )));
    }
    Ok(parts)
}

/// Extracts a tar stream into an empty `dest` for an R0 snapshot (§7.1). Regular files
/// become 0644, directories 0755; symlinks, hardlinks, devices and FIFOs are skipped. An
/// absolute name or `..` fails before anything is written for that member. With
/// `expected` (path to blob id), every file written must have exactly that content.
///
/// # Errors
/// [`SnapshotError`] for an unsafe or duplicate name or a mismatch; the archive or the
/// file system failing.
pub fn safe_extract_tar(
    reader: impl Read,
    dest: &Path,
    expected: Option<&BTreeMap<OsString, String>>,
    format: ObjectFormat,
) -> Result<SnapshotResult, CanonicalError> {
    let root = prepare_empty_dir(dest, 0o755)?;
    let mut written = Vec::new();
    let mut skipped = Vec::new();
    let mut writer = DirWriter::new(&root, 0o755)?;
    let mut archive = tar::Archive::new(reader);
    for member in archive.entries()? {
        let mut member = member?;
        let flag = member.header().as_old().linkflag[0];
        if flag == b'g' {
            // A pax global header describes the archive, not a member.
            continue;
        }
        let name = member.path_bytes().into_owned();
        let parts = tar_parts(&name)?;
        if parts.is_empty() {
            continue;
        }
        let path = parts.join(&b'/');
        if flag == b'5' || (flag == 0 && name.ends_with(b"/")) {
            writer.mkdir(&parts)?;
            continue;
        }
        if !matches!(flag, 0 | b'0' | b'7' | b'S') {
            skipped.push(OsString::from_vec(path));
            continue;
        }
        let mut out = writer.create(&parts, 0o644).map_err(|e| {
            if e.raw_os_error() == Some(libc::EEXIST) {
                SnapshotError(format!("duplicate name in archive: {}", shown_repr(&path)))
            } else {
                SnapshotError(format!(
                    "cannot write {}: {}",
                    shown_repr(&path),
                    writer.error_text(&e)
                ))
            }
        })?;
        let mut hasher = BlobHasher::new(format, member.size());
        let mut buf = vec![0u8; 65536];
        loop {
            let n = member.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n])?;
        }
        drop(out);
        let path = OsString::from_vec(path);
        if let Some(expected) = expected
            && expected.get(&path) != Some(&hasher.hexdigest())
        {
            return Err(SnapshotError(format!(
                "archive does not match the tree at {}",
                shown_repr(path.as_bytes())
            ))
            .into());
        }
        written.push(path);
    }
    Ok(SnapshotResult {
        files: written,
        skipped,
    })
}

// ---------------------------------------------------------------------------
// Work tree reading (collector, §7.1 R1)

/// A directory on the way that is gone or no longer a directory: the path is not there.
fn gone(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
    )
}

fn unreadable(path: &[u8], e: &io::Error) -> CollectError {
    let message = format!(
        "cannot read {} in the work tree: {}",
        shown(path),
        strerror(e)
    );
    if e.raw_os_error() == Some(libc::EACCES) {
        CollectError::refused(message)
    } else {
        CollectError::retry(message)
    }
}

/// The directory holding a path.
enum Parent {
    Root,
    Opened(OwnedFd),
    Gone,
}

/// The directory holding `path`, each component opened with `O_NOFOLLOW` (a symlinked
/// directory is never entered). Any error but a gone directory is a [`CollectError`].
fn parent_dir(root: RawFd, path: &[u8]) -> Result<Parent, CollectError> {
    let comps: Vec<&[u8]> = path.split(|b| *b == b'/').collect();
    let mut cur = Parent::Root;
    for comp in &comps[..comps.len() - 1] {
        let fd = match &cur {
            Parent::Opened(fd) => fd.as_raw_fd(),
            _ => root,
        };
        match sys::open_at(fd, comp, sys::O_DIR, 0) {
            Ok(next) => cur = Parent::Opened(next),
            Err(e) if gone(&e) => return Ok(Parent::Gone),
            Err(e) => return Err(unreadable(path, &e)),
        }
    }
    Ok(cur)
}

/// What one work-tree path holds: its mode and content.
pub(crate) type Leaf = (&'static str, Vec<u8>);

enum LeafError {
    TypeChanged,
    Collect(CollectError),
}

impl From<CollectError> for LeafError {
    fn from(e: CollectError) -> Self {
        Self::Collect(e)
    }
}

/// The mode and content of one path, or `None` when it is gone or is not a file or a
/// symlink. A symlink is read as its target. A path that cannot be read is an error, not
/// a deletion: collecting it as deleted would lose the work when the worktree goes.
pub(crate) fn read_worktree_entry(
    root: RawFd,
    path: &[u8],
    max_bytes: u64,
) -> Result<Option<Leaf>, CollectError> {
    let parent = parent_dir(root, path)?;
    let fd = match &parent {
        Parent::Gone => return Ok(None),
        Parent::Root => root,
        Parent::Opened(fd) => fd.as_raw_fd(),
    };
    let name = path.rsplit(|b| *b == b'/').next().unwrap_or(path);
    for _ in 0..TYPE_CHANGE_TRIES {
        match read_leaf(fd, name, path, max_bytes) {
            Ok(got) => return Ok(got),
            Err(LeafError::TypeChanged) => {}
            Err(LeafError::Collect(e)) => return Err(e),
        }
    }
    Err(CollectError::retry(format!(
        "{} kept changing type while it was read",
        shown(path)
    )))
}

fn read_leaf(
    dir: RawFd,
    name: &[u8],
    path: &[u8],
    max_bytes: u64,
) -> Result<Option<Leaf>, LeafError> {
    let st = match sys::lstat_at(dir, name) {
        Ok(st) => st,
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(None),
        Err(e) => return Err(unreadable(path, &e).into()),
    };
    if st.kind == Kind::Link {
        return match sys::readlink_at(dir, name) {
            Ok(target) => Ok(Some((SYMLINK_MODE, target))),
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(None),
            // No longer a symlink.
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Err(LeafError::TypeChanged),
            Err(e) => Err(unreadable(path, &e).into()),
        };
    }
    if st.kind != Kind::File {
        return Ok(None);
    }
    let fd = match sys::open_at(dir, name, sys::O_FILE, 0) {
        Ok(fd) => fd,
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(None),
        // Replaced by a symlink meanwhile.
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(LeafError::TypeChanged),
        Err(e) => return Err(unreadable(path, &e).into()),
    };
    let fst = sys::fstat(&fd).map_err(|e| unreadable(path, &e))?;
    if fst.kind != Kind::File {
        return Err(LeafError::TypeChanged);
    }
    if fst.size > max_bytes {
        return Err(CollectError::refused(format!(
            "file too large to collect: {} ({} bytes)",
            shown(path),
            fst.size
        ))
        .into());
    }
    let mut file = File::from(fd);
    let mut data = Vec::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = match file.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(unreadable(path, &e).into()),
        };
        if n == 0 {
            break;
        }
        if (data.len() + n) as u64 > max_bytes {
            return Err(CollectError::refused(format!(
                "file too large to collect: {}",
                shown(path)
            ))
            .into());
        }
        data.extend_from_slice(&buf[..n]);
    }
    #[allow(clippy::useless_conversion, reason = "mode_t is u16 on macOS")]
    let exec = fst.mode & u32::from(libc::S_IXUSR) != 0;
    let mode = if exec { EXEC_MODE } else { FILE_MODE };
    Ok(Some((mode, data)))
}

/// A `.gitignore` in a directory of the start tree that is a FIFO, socket or device: git
/// opens it to list untracked files, and a FIFO blocks until a writer appears. Only the
/// start tree's directories are looked at; the listing timeout bounds what is missed.
pub(crate) fn blocking_ignore_file<'a>(
    root: RawFd,
    tracked: impl IntoIterator<Item = &'a OsString>,
) -> Option<String> {
    let mut dirs: BTreeSet<Vec<u8>> = BTreeSet::from([Vec::new()]);
    for p in tracked {
        let mut d = parent_of(p.as_bytes()).to_vec();
        while !dirs.contains(&d) {
            let up = parent_of(&d).to_vec();
            dirs.insert(d);
            d = up;
        }
    }
    for d in dirs {
        let path = if d.is_empty() {
            b".gitignore".to_vec()
        } else {
            [d.as_slice(), b"/.gitignore"].concat()
        };
        // Gone or unreadable: the listing reports an unreadable directory.
        let st = match parent_dir(root, &path) {
            Ok(Parent::Root) => sys::lstat_at(root, b".gitignore"),
            Ok(Parent::Opened(fd)) => sys::lstat_at(fd.as_raw_fd(), b".gitignore"),
            Ok(Parent::Gone) | Err(_) => continue,
        };
        if st.is_ok_and(|st| !matches!(st.kind, Kind::File | Kind::Dir | Kind::Link)) {
            return Some(shown(&path));
        }
    }
    None
}

/// Everything before the last `/` (empty for a top-level name).
fn parent_of(path: &[u8]) -> &[u8] {
    path.iter()
        .rposition(|b| *b == b'/')
        .map_or(&path[..0], |i| &path[..i])
}

pub(crate) fn under_any<'a>(path: &[u8], dirs: impl IntoIterator<Item = &'a OsString>) -> bool {
    dirs.into_iter().any(|d| {
        let d = d.as_bytes();
        path.len() > d.len() && path.starts_with(d) && path[d.len()] == b'/'
    })
}

/// `posixpath.normpath`.
pub(crate) fn normpath(path: &[u8]) -> Vec<u8> {
    if path.is_empty() {
        return b".".to_vec();
    }
    let initial = if path.starts_with(b"//") && !path.starts_with(b"///") {
        2
    } else {
        usize::from(path.starts_with(b"/"))
    };
    let mut comps: Vec<&[u8]> = Vec::new();
    for comp in path.split(|b| *b == b'/') {
        if matches!(comp, b"" | b".") {
            continue;
        }
        if comp != b".." || (initial == 0 && comps.is_empty()) || comps.last() == Some(&&b".."[..])
        {
            comps.push(comp);
        } else if !comps.is_empty() {
            comps.pop();
        }
    }
    let mut out = vec![b'/'; initial];
    out.extend_from_slice(&comps.join(&b'/'));
    if out.is_empty() { b".".to_vec() } else { out }
}

/// `os.path.abspath`.
fn abspath(path: &Path) -> Vec<u8> {
    let p = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|d| d.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    normpath(p.as_os_str().as_bytes())
}

fn real(path: &Path) -> Vec<u8> {
    realpath(path).into_os_string().into_vec()
}

/// The symlink `path` of the work tree `root` (target `target`) points into one of `dirs`
/// and not into `root`: as written, or as the file system resolves it now. Both sides are
/// compared as given and resolved (`/var` and `/private/var`).
pub(crate) fn link_into(root: &Path, path: &[u8], target: &[u8], dirs: &[PathBuf]) -> bool {
    if dirs.is_empty() {
        return false;
    }
    // os.path.join: an absolute target replaces what comes before it.
    let joined = if target.starts_with(b"/") {
        target.to_vec()
    } else {
        let mut j = root.as_os_str().as_bytes().to_vec();
        for part in [parent_of(path), target] {
            if !j.ends_with(b"/") {
                j.push(b'/');
            }
            j.extend_from_slice(part);
        }
        j
    };
    let roots = [abspath(root), real(root)];
    let guarded: Vec<Vec<u8>> = dirs.iter().flat_map(|g| [abspath(g), real(g)]).collect();
    let inside = |p: &[u8], base: &[u8]| {
        let mut b = base.to_vec();
        while b.last() == Some(&b'/') {
            b.pop();
        }
        b.push(b'/');
        p == base || p.starts_with(&b)
    };
    let joined_path = Path::new(OsStr::from_bytes(&joined));
    for wh in [normpath(&joined), real(joined_path)] {
        if roots.iter().any(|r| inside(&wh, r)) {
            continue;
        }
        if guarded.iter().any(|g| inside(&wh, g)) {
            return true;
        }
    }
    false
}

/// The hidden entries collection keeps, less those the collected `entries` collide with:
/// a path that is a folder of a collected path, or lies under a collected leaf. The
/// worker's own files win.
pub(crate) fn kept_without_collisions(
    kept: &BTreeMap<OsString, TreeEntry>,
    entries: &BTreeMap<OsString, TreeEntry>,
) -> BTreeMap<OsString, TreeEntry> {
    if kept.is_empty() {
        return BTreeMap::new();
    }
    let folders = |p: &[u8]| -> Vec<Vec<u8>> {
        p.iter()
            .enumerate()
            .filter(|(_, c)| **c == b'/')
            .map(|(i, _)| p[..i].to_vec())
            .collect()
    };
    let all_folders: BTreeSet<Vec<u8>> =
        entries.keys().flat_map(|p| folders(p.as_bytes())).collect();
    let mut out = BTreeMap::new();
    for (path, e) in kept {
        let bytes = path.as_bytes();
        if entries.contains_key(path)
            || all_folders.contains(bytes)
            || folders(bytes)
                .iter()
                .any(|a| entries.contains_key(OsStr::from_bytes(a)))
        {
            continue;
        }
        out.insert(path.clone(), e.clone());
    }
    out
}

/// A new descriptor of directory `path` under `root` (empty: the root itself), each
/// component opened with `O_NOFOLLOW`; `None` when it cannot be opened.
pub(super) fn open_dir(root: RawFd, path: &[u8]) -> Option<OwnedFd> {
    let mut fd = sys::dup(root).ok()?;
    if path.is_empty() {
        return Some(fd);
    }
    for comp in path.split(|b| *b == b'/') {
        fd = sys::open_at(fd.as_raw_fd(), comp, sys::O_DIR, 0).ok()?;
    }
    Some(fd)
}

/// Bytes of the regular files at `path` (a file, or everything under a directory; no link
/// followed) while `budget` entries are left. What cannot be read counts 0: the number is
/// a fact for the handoff, not a limit (DN-22).
pub(crate) fn path_bytes(root: RawFd, path: &[u8], budget: &mut usize) -> u64 {
    let mut total = 0;
    let mut start = path;
    while let Some(rest) = start.strip_suffix(b"/") {
        start = rest;
    }
    let mut todo = vec![start.to_vec()];
    while *budget > 0 {
        let Some(rel) = todo.pop() else { break };
        let (parent, leaf) = match rel.iter().rposition(|b| *b == b'/') {
            Some(i) => (&rel[..i], &rel[i + 1..]),
            None => (&rel[..0], &rel[..]),
        };
        let Some(pfd) = open_dir(root, parent) else {
            continue;
        };
        let Ok(st) = sys::lstat_at(pfd.as_raw_fd(), leaf) else {
            continue;
        };
        *budget -= 1;
        match st.kind {
            Kind::File => total += st.size,
            Kind::Dir => {
                let Ok(dfd) = sys::open_at(pfd.as_raw_fd(), leaf, sys::O_DIR, 0) else {
                    continue;
                };
                let Ok(names) = sys::list_dir(&dfd) else {
                    continue;
                };
                for n in names.iter().take(*budget) {
                    todo.push([rel.as_slice(), b"/", n.as_bytes()].concat());
                }
            }
            _ => {}
        }
    }
    total
}

/// The literal start of a repo-relative glob for `check-ignore`: `src/gen/` (a directory)
/// for `src/gen/**` or `src/gen/*.py`, the path itself for a literal glob, `None` when the
/// first segment has a wildcard.
#[must_use]
pub fn glob_root(glob: &str) -> Option<String> {
    let glob = if glob.ends_with('/') {
        format!("{glob}**")
    } else {
        glob.to_owned()
    };
    let parts: Vec<&str> = glob.split('/').collect();
    let lit: Vec<&str> = parts
        .iter()
        .take_while(|p| !p.contains(['*', '?', '[']))
        .copied()
        .collect();
    if lit.is_empty() {
        return None;
    }
    let joined = lit.join("/");
    Some(if lit.len() == parts.len() {
        joined
    } else {
        joined + "/"
    })
}

/// The type of a file as `lstat` sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Dir,
    Link,
    Other,
}

/// What collection needs of a `stat`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Stat {
    pub kind: Kind,
    pub mode: u32,
    pub size: u64,
}

/// The raw calls on directory descriptors; every `unsafe` of this module is here.
pub(crate) mod sys {
    use std::ffi::{CString, OsStr, OsString};
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::path::Path;

    use super::{Kind, Stat};

    pub const O_DIR: libc::c_int =
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    pub const O_FILE: libc::c_int =
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    pub const O_NEW_FILE: libc::c_int =
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;

    fn c_name(name: &[u8]) -> io::Result<CString> {
        CString::new(name).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
    }

    fn check(rc: libc::c_int) -> io::Result<libc::c_int> {
        if rc == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(rc)
        }
    }

    fn owned(rc: libc::c_int) -> io::Result<OwnedFd> {
        let fd = check(rc)?;
        // SAFETY: a descriptor just returned by the kernel, owned by nobody else.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    #[allow(clippy::useless_conversion, reason = "mode_t is u16 on macOS")]
    fn to_stat(st: &libc::stat) -> Stat {
        let mode = u32::from(st.st_mode);
        let kind = match mode & u32::from(libc::S_IFMT) {
            m if m == u32::from(libc::S_IFREG) => Kind::File,
            m if m == u32::from(libc::S_IFDIR) => Kind::Dir,
            m if m == u32::from(libc::S_IFLNK) => Kind::Link,
            _ => Kind::Other,
        };
        Stat {
            kind,
            mode,
            size: u64::try_from(st.st_size).unwrap_or(0),
        }
    }

    pub fn open_at(dir: RawFd, name: &[u8], flags: libc::c_int, mode: u32) -> io::Result<OwnedFd> {
        let name = c_name(name)?;
        loop {
            // SAFETY: a valid C string; the kernel checks the descriptor.
            let rc = unsafe { libc::openat(dir, name.as_ptr(), flags, libc::c_uint::from(mode)) };
            match owned(rc) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                other => return other,
            }
        }
    }

    pub fn open_path(path: &Path, flags: libc::c_int) -> io::Result<OwnedFd> {
        open_at(libc::AT_FDCWD, path.as_os_str().as_bytes(), flags, 0)
    }

    pub fn mkdir_at(dir: RawFd, name: &[u8], mode: u32) -> io::Result<()> {
        let name = c_name(name)?;
        // SAFETY: a valid C string; the kernel checks the descriptor.
        check(unsafe { libc::mkdirat(dir, name.as_ptr(), mode as libc::mode_t) }).map(|_| ())
    }

    pub fn fchmod(fd: &OwnedFd, mode: u32) -> io::Result<()> {
        // SAFETY: a descriptor this process owns.
        check(unsafe { libc::fchmod(fd.as_raw_fd(), mode as libc::mode_t) }).map(|_| ())
    }

    pub fn chmod_path(path: &Path, mode: u32) -> io::Result<()> {
        let name = c_name(path.as_os_str().as_bytes())?;
        // SAFETY: a valid C string.
        check(unsafe { libc::chmod(name.as_ptr(), mode as libc::mode_t) }).map(|_| ())
    }

    pub fn lstat_at(dir: RawFd, name: &[u8]) -> io::Result<Stat> {
        let name = c_name(name)?;
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: a valid C string and a buffer of the right size.
        check(unsafe {
            libc::fstatat(
                dir,
                name.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })?;
        // SAFETY: fstatat succeeded, so it filled the buffer.
        Ok(to_stat(&unsafe { st.assume_init() }))
    }

    pub fn lstat_path(path: &Path) -> io::Result<Stat> {
        lstat_at(libc::AT_FDCWD, path.as_os_str().as_bytes())
    }

    pub fn fstat(fd: &OwnedFd) -> io::Result<Stat> {
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: a descriptor this process owns and a buffer of the right size.
        check(unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) })?;
        // SAFETY: fstat succeeded, so it filled the buffer.
        Ok(to_stat(&unsafe { st.assume_init() }))
    }

    pub fn readlink_at(dir: RawFd, name: &[u8]) -> io::Result<Vec<u8>> {
        let name = c_name(name)?;
        let mut size = 256;
        loop {
            let mut buf = vec![0u8; size];
            // SAFETY: a valid C string and a buffer of `size` bytes.
            let n = unsafe { libc::readlinkat(dir, name.as_ptr(), buf.as_mut_ptr().cast(), size) };
            let n = usize::try_from(n).map_err(|_| io::Error::last_os_error())?;
            if n < size {
                buf.truncate(n);
                return Ok(buf);
            }
            size *= 2;
        }
    }

    pub fn symlink_at(target: &[u8], dir: RawFd, name: &[u8]) -> io::Result<()> {
        let target = c_name(target)?;
        let name = c_name(name)?;
        // SAFETY: valid C strings; the kernel checks the descriptor.
        check(unsafe { libc::symlinkat(target.as_ptr(), dir, name.as_ptr()) }).map(|_| ())
    }

    pub fn dup(fd: RawFd) -> io::Result<OwnedFd> {
        // SAFETY: the kernel checks the descriptor.
        owned(unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) })
    }

    /// The names in a directory (not `.` or `..`), in the order the system gives them.
    pub fn list_dir(fd: &OwnedFd) -> io::Result<Vec<OsString>> {
        let own = dup(fd.as_raw_fd())?;
        let raw = own.as_raw_fd();
        // SAFETY: fdopendir takes over the duplicate, closed by closedir below.
        let dir = unsafe { libc::fdopendir(raw) };
        if dir.is_null() {
            return Err(io::Error::last_os_error());
        }
        std::mem::forget(own);
        // SAFETY: a stream fdopendir just opened.
        unsafe { libc::rewinddir(dir) };
        let mut names = Vec::new();
        loop {
            // SAFETY: a stream this function opened and has not closed.
            let ent = unsafe { libc::readdir(dir) };
            if ent.is_null() {
                break;
            }
            // SAFETY: readdir returned an entry whose name is a C string.
            let name = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
            let bytes = name.to_bytes();
            if bytes != b"." && bytes != b".." {
                names.push(OsStr::from_bytes(bytes).to_owned());
            }
        }
        // SAFETY: the stream is closed once, here.
        unsafe { libc::closedir(dir) };
        Ok(names
            .into_iter()
            .map(|n| OsString::from_vec(n.into_vec()))
            .collect())
    }
}
