//! Folder classification for Screen 0 and `orch "<sentence>"` (`ux_query("folder", {path})`,
//! DESIGN.md §25.1, §27.5, §27.7).
//!
//! The resident manager's working directory differs from the caller's, so relative paths are
//! always classified as [`FolderKind::Refused`]. Any path inside or an ancestor of the orch
//! state root or configuration root (including `/` and `$HOME`), a non-directory, an unreadable
//! directory, or a directory owned by another user is also [`FolderKind::Refused`], and so is a
//! repository whose git directory lies inside or encloses either root, or reaches into one
//! through a symlink or a borrowed object store.
//!
//! The folder may come from someone else (an unpacked archive with its `.git`), so no git run
//! here may start a program its repository names: the gitops safety options already stop hooks
//! and the fsmonitor, the Screen 0 environment stops transports and the fetches of missing
//! objects, and `git_dirty_files` stops filters.

use std::collections::{BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use orch_contract::{FolderInfo, FolderKind};

use super::git::{self, Limits, Opts, Unended};
use crate::gitops::CommitIdentity;

/// Maximum entries read per directory when scanning for manifests and languages.
const MAX_SCAN_ENTRIES: usize = 256;
/// Maximum symlink hops followed while resolving a forbidden root path.
const MAX_SYMLINK_HOPS: usize = 40;

/// Why [`check_repository`] keeps the manager out of the person's repository. The words are
/// fixed, so the event log and a failed test can carry them, and never name a path of theirs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unfit {
    /// The folder, or the repository in it, is not there.
    Gone(&'static str),
    /// What is there is not allowed, or cannot be told to be.
    NotAllowed(&'static str),
    /// `step` got no answer, which says nothing about the repository: git did not run to its
    /// own end, or the disk or the time ran out. A later look may pass.
    NoAnswer {
        step: &'static str,
        why: &'static str,
    },
}

impl Unfit {
    /// `step` ended with `err` from the disk.
    fn disk(step: &'static str, err: &std::io::Error) -> Self {
        let why = match err.raw_os_error() {
            Some(libc::EMFILE | libc::ENFILE) => "too many files are open",
            Some(
                libc::EIO
                | libc::EINTR
                | libc::EAGAIN
                | libc::ENOMEM
                | libc::ESTALE
                | libc::ETIMEDOUT,
            ) => "the disk did not answer",
            _ => return Self::NotAllowed(step),
        };
        Self::NoAnswer { step, why }
    }

    /// The git of `step` did not run to its own end.
    fn git(step: &'static str, unended: Unended) -> Self {
        let why = unended.why();
        match unended {
            // It is the config or a name of the repository that makes the answer so long.
            Unended::Output => Self::NotAllowed(why),
            _ => Self::NoAnswer { step, why },
        }
    }
}

/// Roots the engine uses to refuse self-overlapping directories and format `path_display`.
#[derive(Clone, Debug, Default)]
pub struct FolderGuard {
    /// Forbidden roots whose descendants and ancestors are refused (orch state & config roots).
    pub forbidden_roots: Vec<PathBuf>,
    /// User home directory used to abbreviate `path_display` as `~/...` when under home.
    pub home: Option<PathBuf>,
}

impl FolderGuard {
    /// Guard with the standard orch state root, config root, and optional user home.
    #[must_use]
    pub fn new(state_root: PathBuf, config_root: PathBuf, home: Option<PathBuf>) -> Self {
        Self {
            forbidden_roots: vec![state_root, config_root],
            home,
        }
    }

    fn is_forbidden(&self, canon: &Path) -> bool {
        if canon.parent().is_none() {
            return true;
        }
        if let Some(home) = &self.home {
            match resolve_following_symlinks(home) {
                Ok(canon_home) if canon == canon_home => return true,
                Err(_) => return true,
                Ok(_) => {}
            }
        }
        for root in &self.forbidden_roots {
            match resolve_following_symlinks(root) {
                Ok(canon_root)
                    if canon.starts_with(&canon_root) || canon_root.starts_with(canon) =>
                {
                    return true;
                }
                // Fail closed if a forbidden root cannot be safely resolved (e.g. symlink loop).
                Err(_) => return true,
                Ok(_) => {}
            }
        }
        self.is_forbidden_by_identity(canon)
    }

    /// The same checks by `(device, inode)`: a volume that ignores case or Unicode
    /// normalization gives one directory under many spellings, and a symlink may name any of
    /// them. `canon` is refused when it or one of its existing ancestors (for a path not there
    /// yet, the deepest existing one and up) is a forbidden root, or when it is the home
    /// directory or an ancestor of a forbidden root. A root not there yet has only its name.
    fn is_forbidden_by_identity(&self, canon: &Path) -> bool {
        let own = identity(canon);
        let around: Vec<(u64, u64)> = canon.ancestors().filter_map(identity).collect();
        if let (Some(own), Some(home)) = (own, self.home.as_deref().and_then(identity))
            && own == home
        {
            return true;
        }
        for root in &self.forbidden_roots {
            let Ok(canon_root) = resolve_following_symlinks(root) else {
                return true;
            };
            let Some(root_id) = identity(&canon_root) else {
                continue;
            };
            if around.contains(&root_id) {
                return true;
            }
            if let Some(own) = own
                && canon_root
                    .ancestors()
                    .filter_map(identity)
                    .any(|a| a == own)
            {
                return true;
            }
        }
        false
    }

    fn display(&self, path: &Path) -> String {
        if let Some(home) = &self.home
            && let Ok(canon_home) = resolve_following_symlinks(home)
            && let Ok(rel) = path.strip_prefix(&canon_home)
        {
            let rel_s = sanitize_display(&rel.to_string_lossy());
            return if rel_s.is_empty() {
                "~".to_owned()
            } else {
                format!("~/{rel_s}")
            };
        }
        sanitize_display(&path.to_string_lossy())
    }
}

/// The `(device, inode)` of what `path` names, symlinks followed; `None` when it is not there
/// or cannot be read.
fn identity(path: &Path) -> Option<(u64, u64)> {
    fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// Resolve symlinks along `path` even when the final target does not exist yet (e.g., a
/// dangling symlink from a config root into an existing project directory), failing closed on
/// symlink loops or unreadable link targets.
fn resolve_following_symlinks(path: &Path) -> std::io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path must be absolute",
        ));
    }
    let mut pending: VecDeque<OsString> = VecDeque::new();
    for comp in path.components() {
        match comp {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => pending.push_back(OsString::from("..")),
            Component::Normal(p) => pending.push_back(p.to_os_string()),
            Component::Prefix(_) => {}
        }
    }
    let mut resolved = PathBuf::from("/");
    let mut hops = 0usize;
    while let Some(part) = pending.pop_front() {
        if part == "." || part.is_empty() {
            continue;
        }
        if part == ".." {
            resolved.pop();
            continue;
        }
        resolved.push(&part);
        match fs::symlink_metadata(&resolved) {
            Ok(meta) if meta.file_type().is_symlink() => {
                hops += 1;
                if hops > MAX_SYMLINK_HOPS {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "too many symlink levels",
                    ));
                }
                let target = fs::read_link(&resolved)?;
                resolved.pop();
                let mut prepend = Vec::new();
                if target.is_absolute() {
                    resolved = PathBuf::from("/");
                }
                for comp in target.components() {
                    match comp {
                        Component::RootDir | Component::CurDir => {}
                        Component::ParentDir => prepend.push(OsString::from("..")),
                        Component::Normal(p) => prepend.push(p.to_os_string()),
                        Component::Prefix(_) => {}
                    }
                }
                for item in prepend.into_iter().rev() {
                    pending.push_front(item);
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(resolved)
}

/// Strip ASCII/Unicode control characters so untrusted path bytes never enter display strings.
fn sanitize_display(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

fn refused(path_display: String) -> FolderInfo {
    FolderInfo {
        path_display,
        kind: FolderKind::Refused,
        default_branch: None,
        dirty_files: None,
        manifests: Vec::new(),
        languages: Vec::new(),
    }
}

/// A screen waits two seconds for a query (`orch-client`), the way there and back included.
const ANSWER_WITHIN: Duration = Duration::from_millis(1500);

/// Inspect `raw_path` and classify it for Phase 0 (`ux_query("folder", {path})`).
///
/// Relative paths, paths containing NUL bytes, non-directories, directories owned by another
/// user, and paths inside or enclosing any forbidden root in `guard` return
/// [`FolderKind::Refused`].
#[must_use]
pub fn inspect(raw_path: &str, guard: &FolderGuard) -> FolderInfo {
    inspect_within(raw_path, guard, git::STATUS.timeout)
}

/// [`inspect`] for somebody who waits for the answer: the changed files of a large work tree
/// stay unknown when they are not counted by then.
pub(crate) fn inspect_soon(raw_path: &str, guard: &FolderGuard) -> FolderInfo {
    inspect_within(raw_path, guard, ANSWER_WITHIN)
}

/// [`inspect`], with the changed files counted only until `count_within` after it began.
pub(crate) fn inspect_within(
    raw_path: &str,
    guard: &FolderGuard,
    count_within: Duration,
) -> FolderInfo {
    let began = Instant::now();
    if raw_path.trim().is_empty() || raw_path.contains('\0') {
        return refused(sanitize_display(raw_path));
    }
    let path = Path::new(raw_path);
    if !path.is_absolute() {
        return refused(sanitize_display(raw_path));
    }
    let Ok(canon) = path.canonicalize() else {
        let display = resolve_following_symlinks(path)
            .map(|p| guard.display(&p))
            .unwrap_or_else(|_| sanitize_display(raw_path));
        return refused(display);
    };
    let display = guard.display(&canon);
    let Ok(meta) = fs::metadata(&canon) else {
        return refused(display);
    };
    if !meta.is_dir() || !owned_by_current_user(&meta) || guard.is_forbidden(&canon) {
        return refused(display);
    }
    // Check directory readability before invoking git so unreadable repos are refused.
    let Ok(mut entries) = fs::read_dir(&canon) else {
        return refused(display);
    };
    let has_any = entries.next().is_some();

    if let Ok(toplevel) = git_toplevel(&canon) {
        if repository_allowed(&canon, &toplevel, guard).is_err() {
            return refused(display);
        }
        let default_branch = git_default_branch(&canon);
        let (manifests, languages) = scan_project(&canon);
        let limits = Limits {
            timeout: count_within.saturating_sub(began.elapsed()),
            ..git::STATUS
        };
        let dirty_files = (!limits.timeout.is_zero())
            .then(|| git_dirty_files(&canon, limits, guard.home.as_deref()))
            .flatten();
        return FolderInfo {
            path_display: display,
            kind: FolderKind::Git,
            default_branch,
            dirty_files,
            manifests,
            languages,
        };
    }

    // Refuse broken git metadata at or above `canon` (e.g. a `.git` file pointing to a missing
    // worktree) so Screen 0 never offers `git init` or `here` inside a broken checkout.
    if matches!(has_git_metadata(&canon), Ok(true)) {
        return refused(display);
    }

    if !has_any {
        return FolderInfo {
            path_display: display,
            kind: FolderKind::Empty,
            default_branch: None,
            dirty_files: None,
            manifests: Vec::new(),
            languages: Vec::new(),
        };
    }

    let (manifests, languages) = scan_project(&canon);
    FolderInfo {
        path_display: display,
        kind: FolderKind::Plain,
        default_branch: None,
        dirty_files: None,
        manifests,
        languages,
    }
}

/// Whether there is a `.git` at or above `canon`, a broken one too.
///
/// # Errors
/// None was found, but not every place could be looked at: why the first could not.
fn has_git_metadata(canon: &Path) -> std::io::Result<bool> {
    let mut unseen = Ok(false);
    for ancestor in canon.ancestors() {
        match ancestor.join(".git").symlink_metadata() {
            Ok(_) => return Ok(true),
            Err(e) if is_missing(&e) => {}
            Err(e) => unseen = unseen.and(Err(e)),
        }
    }
    unseen
}

/// Whether `err` says that nothing is at a path.
fn is_missing(err: &std::io::Error) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    matches!(err.kind(), NotFound | NotADirectory)
}

/// The check Seed makes right before it fetches from the folder at `path`, and landing right
/// before it runs any git in it, that the folder still passes what [`inspect`] checked of it as
/// a git repository: the person may have changed it since Screen 0.
///
/// # Errors
/// `path` is no longer a directory of this user's outside the orch roots inside a work tree, or
/// the repository fails [`repository_allowed`].
pub(crate) fn check_repository(path: &Path, guard: &FolderGuard) -> Result<(), Unfit> {
    let lost = |err: std::io::Error| {
        if is_missing(&err) {
            Unfit::Gone("the folder is not there")
        } else {
            Unfit::disk("the folder cannot be reached", &err)
        }
    };
    let canon = path.canonicalize().map_err(lost)?;
    let meta = fs::metadata(&canon).map_err(lost)?;
    if !meta.is_dir() {
        return Err(Unfit::Gone("a file is in place of the folder"));
    }
    if !owned_by_current_user(&meta) {
        return Err(Unfit::NotAllowed("the folder belongs to another user"));
    }
    if guard.is_forbidden(&canon) {
        return Err(Unfit::NotAllowed("the folder overlaps a folder of orch"));
    }
    let top = git_toplevel(&canon).map_err(|unfit| match unfit {
        // Git says the same of a folder it cannot look into, so its word is no sign that the
        // repository is gone.
        Unfit::NotAllowed(_) => match has_git_metadata(&canon) {
            Ok(true) => unfit,
            Ok(false) => Unfit::Gone("the folder is no repository any more"),
            Err(e) => Unfit::disk("the folder cannot be looked into", &e),
        },
        _ => unfit,
    })?;
    repository_allowed(&canon, &top, guard)
}

/// That the repository git finds from `dir`, whose work tree is `toplevel`, keeps clear of
/// the orch roots: the work tree (which must be this user's too), the git directory and common
/// directory, and all [`reaches_no_orch_root`] walks from them. A `.git` file or a linked
/// worktree's `commondir` can put the repository anywhere, a symlink inside it can send any of
/// its files anywhere, a hardlink can share a file git writes in place with one anywhere
/// ([`writes_in_place_stay_in_place`]), and Seed reads the repository and landing writes its
/// refs. git already refuses a repository owned by another user; the guard is ours to apply.
/// Every Screen 0 git here turns off the hooks the folder's config names, and fails when it
/// cannot ([`hook_overrides`]), so such a repository is refused too.
fn repository_allowed(dir: &Path, toplevel: &Path, guard: &FolderGuard) -> Result<(), Unfit> {
    let step = "the work tree cannot be reached";
    let canon_top = toplevel.canonicalize().map_err(|e| Unfit::disk(step, &e))?;
    let top_meta = fs::metadata(&canon_top).map_err(|e| Unfit::disk(step, &e))?;
    if !owned_by_current_user(&top_meta) {
        return Err(Unfit::NotAllowed("the work tree belongs to another user"));
    }
    if guard.is_forbidden(&canon_top) {
        return Err(Unfit::NotAllowed("the work tree overlaps a folder of orch"));
    }
    let [git_dir, common_dir] = git_dirs(dir)?;
    let real = |dir: PathBuf| {
        dir.canonicalize()
            .map_err(|e| Unfit::disk("the git directory cannot be reached", &e))
    };
    let (git_dir, common_dir) = (real(git_dir)?, real(common_dir)?);
    if guard.is_forbidden(&git_dir) || guard.is_forbidden(&common_dir) {
        return Err(Unfit::NotAllowed(
            "the git directory overlaps a folder of orch",
        ));
    }
    let deadline = Instant::now() + git::REF.timeout;
    reaches_no_orch_root(&git_dir, &common_dir, guard, MAX_GIT_DIR_ENTRIES, deadline)?;
    writes_in_place_stay_in_place(&git_dir, &common_dir, MAX_GIT_DIR_ENTRIES, deadline)?;
    if is_partial_clone(dir)? {
        return Err(Unfit::NotAllowed("it is a partial clone"));
    }
    if is_shallow(dir)? {
        return Err(Unfit::NotAllowed("it is a shallow clone"));
    }
    Ok(())
}

/// The bounds of a walk: an error once it has read more than `max` entries or runs past
/// `deadline`.
fn within(entries: usize, max: usize, deadline: Instant) -> Result<(), Unfit> {
    if entries > max {
        return Err(Unfit::NotAllowed("the git directory holds too many files"));
    }
    if Instant::now() >= deadline {
        return Err(Unfit::NoAnswer {
            step: "the git directory cannot be read whole",
            why: "it took too long",
        });
    }
    Ok(())
}

/// That the files git writes in place, not through a lock file it renames over them, are
/// the repository's alone: `FETCH_HEAD`, which a fetch rewrites, and the reflogs under `logs/`,
/// which every ref update appends to, in the canonical `git_dir` and `common_dir`. One with
/// more than one link, symlinks followed, is a hardlink of a file elsewhere, maybe in an orch
/// root, which would take those writes. An error too when a `logs` directory cannot be read, but
/// for one that git dropped meanwhile ([`went_away`]), or the walk reads more than `max_entries`
/// entries or runs past `deadline`. A dangling symlink is left to [`reaches_no_orch_root`],
/// which guards where it points. Hardlinks elsewhere are fine: `git clone --local` links the
/// object files, which git never writes again.
fn writes_in_place_stay_in_place(
    git_dir: &Path,
    common_dir: &Path,
    max_entries: usize,
    deadline: Instant,
) -> Result<(), Unfit> {
    const SHARED: Unfit = Unfit::NotAllowed("a file git writes in place is hardlinked elsewhere");
    let unread = |e| Unfit::disk("the reflogs cannot be read", &e);
    let mut pending = Vec::new();
    for dir in [git_dir, common_dir] {
        match fs::metadata(dir.join("FETCH_HEAD")) {
            Ok(meta) if meta.is_file() && meta.nlink() > 1 => return Err(SHARED),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Unfit::disk("FETCH_HEAD cannot be read", &e)),
        }
        match dir.join("logs").canonicalize() {
            Ok(logs) => pending.push((logs, false)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(unread(e)),
        }
    }
    let mut walked = BTreeSet::new();
    let mut entries = 0usize;
    while let Some((dir, listed)) = pending.pop() {
        if walked.contains(&dir) {
            continue;
        }
        let list = match open_dir(&dir) {
            Ok(list) => list,
            Err(e) if listed && went_away(&dir, &e) => continue,
            Err(e) => return Err(unread(e)),
        };
        walked.insert(dir.clone());
        for entry in list {
            entries += 1;
            within(entries, max_entries, deadline)?;
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) if listed && went_away(&dir, &e) => break,
                Err(e) => return Err(unread(e)),
            };
            match fs::metadata(entry.path()) {
                Ok(meta) if meta.is_dir() => match entry.path().canonicalize() {
                    Ok(real) => {
                        let listed = real == entry.path();
                        pending.push((real, listed));
                    }
                    Err(e) if went_away(&entry.path(), &e) => {}
                    Err(e) => return Err(unread(e)),
                },
                Ok(meta) if meta.is_file() && meta.nlink() > 1 => return Err(SHARED),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(unread(e)),
            }
        }
    }
    Ok(())
}

/// Most directory entries [`reaches_no_orch_root`] reads: far more than a git directory holds
/// (git packs loose objects long before), and a bound on a walk a symlink sends into a large
/// tree.
const MAX_GIT_DIR_ENTRIES: usize = 1 << 20;
/// Most object stores a repository may borrow from through `objects/info/alternates`.
const MAX_OBJECT_STORES: usize = 64;
/// Longest `objects/info/alternates` read.
const MAX_ALTERNATES_BYTES: u64 = 64 * 1024;

/// The git-annex and git-lfs stores, right under a git or common directory. Core git never
/// reads them, and with every filter off nothing run here does either, but the user's git-lfs
/// and git-annex, run on the folder elsewhere, write through a symlink there. So the walk
/// guards them like the rest, last, but leaves their entries out of its cap, which heavy LFS
/// and annex repositories would pass, unless a path git reads leads into them: a symlink that
/// names a path inside them is walked and counted as it is found, and one that names a git or
/// common directory, or a directory around one, makes them count too.
const UNCOUNTED_STORES: [&str; 2] = ["annex", "lfs"];

/// The socket git's own fsmonitor daemon keeps in the git directory. Screen 0 never talks to
/// it (the safety options turn the fsmonitor off), and git reads it as no file.
const FSMONITOR_SOCKET: &str = "fsmonitor--daemon.ipc";

/// That nothing git reaches from the canonical `git_dir` and `common_dir`, both already
/// guarded, lies in an orch root or is a file git cannot read safely.
///
/// git follows a symlink anywhere under them, to read and to write: landing's `update-ref`
/// locks a branch inside a symlinked `refs/heads`, `packed-refs` is rewritten where its symlink
/// points even when nothing is there yet, a fetch writes loose objects into a symlinked
/// `objects/ab`. So every symlink is resolved, a dangling one too, and guarded, and a
/// directory it names is walked in turn. The object store also reads the stores
/// [`object_stores`] lists, which are guarded and walked alike. A device, FIFO or socket, or a
/// symlink to one, is refused: git reading one as a ref waits forever or, for `/dev/zero`,
/// takes bytes until memory runs out. An error too when a directory cannot be read, but for one
/// the walk found itself and git dropped since ([`went_away`]), or the walk reads more than
/// `max_entries` entries or runs past `deadline` (a slow or huge tree a symlink leads into).
/// [`UNCOUNTED_STORES`] count only when a path git reads leads into them.
fn reaches_no_orch_root(
    git_dir: &Path,
    common_dir: &Path,
    guard: &FolderGuard,
    max_entries: usize,
    deadline: Instant,
) -> Result<(), Unfit> {
    const SPECIAL: Unfit =
        Unfit::NotAllowed("the git directory holds a device, a pipe or a socket");
    let unread = |e| Unfit::disk("the git directory cannot be read", &e);
    let objects = common_dir
        .join("objects")
        .canonicalize()
        .map_err(|e| Unfit::disk("the object store cannot be reached", &e))?;
    let stores = object_stores(objects, guard)?;
    let roots = [git_dir.to_owned(), common_dir.to_owned()];
    // Each with whether the walk found it as a directory by itself, which may go away again.
    let named = |dir| (dir, false);
    let mut pending: Vec<(PathBuf, bool)> = roots.iter().cloned().map(named).collect();
    pending.extend(stores.into_iter().map(named));
    let mut walked = BTreeSet::new();
    let (mut uncounted, mut in_stores, mut reentered) = (Vec::new(), false, false);
    let mut entries = 0usize;
    loop {
        let Some((dir, listed)) = pending.pop() else {
            if uncounted.is_empty() {
                break;
            }
            // Last, so that `reentered` already tells whether git reaches them.
            in_stores = true;
            pending.append(&mut uncounted);
            continue;
        };
        if walked.contains(&dir) {
            continue;
        }
        let list = match open_dir(&dir) {
            Ok(list) => list,
            Err(e) if listed && went_away(&dir, &e) => continue,
            Err(e) => return Err(unread(e)),
        };
        walked.insert(dir.clone());
        let at_root = roots.contains(&dir);
        let counted = !in_stores || reentered;
        for entry in list {
            if counted {
                entries += 1;
            }
            within(entries, max_entries, deadline)?;
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) if listed && went_away(&dir, &e) => break,
                Err(e) => return Err(unread(e)),
            };
            // Some file systems leave the type out of a listing, and the entry is asked for it.
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(e) if went_away(&entry.path(), &e) => continue,
                Err(e) => return Err(unread(e)),
            };
            let name = entry.file_name();
            if kind.is_dir() {
                if at_root && UNCOUNTED_STORES.iter().any(|n| name == *n) {
                    uncounted.push((entry.path(), true));
                } else {
                    pending.push((entry.path(), true));
                }
            } else if kind.is_symlink() {
                let real = resolve_following_symlinks(&entry.path()).map_err(|e| {
                    Unfit::disk("a symlink in the git directory cannot be followed", &e)
                })?;
                if guard.is_forbidden(&real) {
                    return Err(Unfit::NotAllowed(
                        "a symlink in the git directory leads into a folder of orch",
                    ));
                }
                match fs::metadata(&real) {
                    Ok(meta) if is_special(meta.file_type()) => return Err(SPECIAL),
                    Ok(meta) if meta.is_dir() => {
                        reentered |= roots.iter().any(|r| r.starts_with(&real));
                        pending.push((real, false));
                    }
                    _ => {}
                }
            } else if is_special(kind) && !(at_root && kind.is_socket() && name == FSMONITOR_SOCKET)
            {
                return Err(SPECIAL);
            }
        }
    }
    Ok(())
}

/// `fs::read_dir`. A test may change the disk right before it (`tests::about_to_read`).
fn open_dir(dir: &Path) -> std::io::Result<fs::ReadDir> {
    #[cfg(test)]
    tests::about_to_read(dir);
    fs::read_dir(dir)
}

/// Whether `err`, from a look at `path`, only says that git dropped it since a walk listed it:
/// `git gc` packs the loose objects of `objects/ab` and removes it, and the directories of a
/// deleted branch go with it. A walk that came a moment later would not have seen it, so leaving
/// it out makes no check weaker. A symlink that took its place, or the place of a directory
/// above it, is not that: a dangling one gives the same error, and git would write where it
/// points. So nothing may be at `path`, and what is left of the way there must be directories
/// and no symlink.
fn went_away(path: &Path, err: &std::io::Error) -> bool {
    if err.kind() != std::io::ErrorKind::NotFound {
        return false;
    }
    for left in path.ancestors() {
        match fs::symlink_metadata(left) {
            Ok(_) => {
                return left != path && left.canonicalize().is_ok_and(|real| real == left);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
    }
    false
}

/// A block or character device, a FIFO or a socket.
fn is_special(kind: fs::FileType) -> bool {
    kind.is_block_device() || kind.is_char_device() || kind.is_fifo() || kind.is_socket()
}

/// The canonical object store `objects` and every store its `objects/info/alternates` names,
/// relative to it or absolute, and theirs in turn, canonical when they exist. Each entry is
/// guarded where git would open it: at its real path, as git resolves an entry today (a `..`
/// after a symlink leaves the symlink's target), and with `.` and `..` taken away by name
/// first, in case a git version does that; an entry that does not exist yet is guarded too, as
/// git reads it once it does. git's `GIT_ALTERNATE_OBJECT_DIRECTORIES` never reaches a Screen 0
/// or Seed git, as gitops clears the environment. An error when an entry lies in an orch root,
/// an alternates file is not a regular file or is longer than [`MAX_ALTERNATES_BYTES`], an
/// entry is quoted (git unquotes it; no store of ours needs that) or climbs past `/` by name,
/// or there are more than [`MAX_OBJECT_STORES`] stores.
fn object_stores(objects: PathBuf, guard: &FolderGuard) -> Result<Vec<PathBuf>, Unfit> {
    use std::io::Read as _;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let unread = |e| Unfit::disk("a list of borrowed object stores cannot be read", &e);
    let odd = Unfit::NotAllowed("a list of borrowed object stores is not one git would write");
    let mut stores = vec![objects];
    let mut next = 0;
    while let Some(store) = stores.get(next).cloned() {
        next += 1;
        // Non-blocking, so a FIFO in its place cannot hold the open.
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(store.join("info/alternates"));
        let file = match file {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(unread(e)),
        };
        if !file.metadata().map_err(unread)?.is_file() {
            return Err(odd);
        }
        let mut list = Vec::new();
        file.take(MAX_ALTERNATES_BYTES + 1)
            .read_to_end(&mut list)
            .map_err(unread)?;
        if list.len() as u64 > MAX_ALTERNATES_BYTES {
            return Err(odd);
        }
        for line in list.split(|&b| b == b'\n') {
            match line.first() {
                None | Some(b'#') => continue,
                Some(b'"') => return Err(odd),
                Some(_) => {}
            }
            let entry = store.join(std::ffi::OsStr::from_bytes(line));
            let by_name = lexically_normal(&entry).ok_or(odd)?;
            for path in [entry, by_name] {
                let real = resolve_following_symlinks(&path)
                    .map_err(|e| Unfit::disk("a borrowed object store cannot be reached", &e))?;
                if guard.is_forbidden(&real) {
                    return Err(Unfit::NotAllowed(
                        "a borrowed object store overlaps a folder of orch",
                    ));
                }
                if real.is_dir() && !stores.contains(&real) {
                    if stores.len() == MAX_OBJECT_STORES {
                        return Err(Unfit::NotAllowed("it borrows from too many object stores"));
                    }
                    stores.push(real);
                }
            }
        }
    }
    Ok(stores)
}

/// The absolute `path` with `.` and `..` taken away by name; `None` when a `..` climbs past
/// `/`.
fn lexically_normal(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::from("/");
    for comp in path.components() {
        match comp {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::Normal(p) => out.push(p),
            Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

fn owned_by_current_user(meta: &fs::Metadata) -> bool {
    // SAFETY: geteuid is always safe and has no preconditions.
    let euid = unsafe { libc::geteuid() };
    meta.uid() == euid
}

/// The stdout of a Screen 0 git command under [`git::REF`] that has to exit 0; `step` says what
/// is not known otherwise. `--no-optional-locks` keeps every such command from writing in the
/// person's folder.
fn git_answer(dir: &Path, args: &[&str], step: &'static str) -> Result<Vec<u8>, Unfit> {
    screen0_outcome(dir, args, git::REF, &[], step)?.map_err(|_| Unfit::NotAllowed(step))
}

/// A Screen 0 git command in the folder at `dir` ([`git::outcome`]), with every hook its
/// config names turned off ([`hook_overrides`]) and `config` after that. An error as for
/// [`git::outcome`], about `step`, and when the hooks cannot be listed or turned off.
fn screen0_outcome(
    dir: &Path,
    args: &[&str],
    limits: Limits,
    config: &[String],
    step: &'static str,
) -> Result<Result<Vec<u8>, i32>, Unfit> {
    let hooks = hook_overrides(dir)?;
    let config: Vec<&str> = hooks.iter().chain(config).map(String::as_str).collect();
    git::outcome(dir, args, screen0_opts(limits, &config)).map_err(|e| Unfit::git(step, e))
}

/// Screen 0 fetches nothing, so its git may use no transport and fetch no missing object. A
/// partial clone fetches an object it lacks from its promisor remote (a `rev-parse` of a ref, a
/// `status` of `HEAD`), and that fetch runs a program the folder's config names: the
/// `remote.<name>.uploadpack` of a local path, the `core.sshCommand` of an ssh url, the command
/// of an `ext::` url. Config cannot keep it closed, since git takes the folder's own
/// `protocol.<scheme>.allow` before the `protocol.allow` gitops gives, but the environment can:
/// an empty `GIT_ALLOW_PROTOCOL` allows no scheme whatever the config says, and
/// `GIT_NO_LAZY_FETCH` (git 2.44 and later) stops the fetch itself. Both replace any value the
/// gitops environment gives.
const SCREEN0_ENV: &[(&str, &str)] = &[("GIT_ALLOW_PROTOCOL", ""), ("GIT_NO_LAZY_FETCH", "1")];

fn screen0_opts<'a>(limits: Limits, config: &'a [&'a str]) -> Opts<'a> {
    Opts {
        limits,
        read_only: true,
        config,
        env: SCREEN0_ENV,
    }
}

/// The repository's git directory and common directory, absolute; they differ in a linked
/// worktree. An error when git fails or a path is not one line of UTF-8.
fn git_dirs(dir: &Path) -> Result<[PathBuf; 2], Unfit> {
    let step = "git does not name the git directory";
    let args = [
        "rev-parse",
        "--path-format=absolute",
        "--git-dir",
        "--git-common-dir",
    ];
    let odd = Unfit::NotAllowed(step);
    let text = String::from_utf8(git_answer(dir, &args, step)?).map_err(|_| odd)?;
    let mut lines = text.strip_suffix('\n').ok_or(odd)?.split('\n');
    match (lines.next(), lines.next(), lines.next()) {
        (Some(git_dir), Some(common), None) if !git_dir.is_empty() && !common.is_empty() => {
            Ok([PathBuf::from(git_dir), PathBuf::from(common)])
        }
        _ => Err(odd),
    }
}

fn git_toplevel(dir: &Path) -> Result<PathBuf, Unfit> {
    let step = "git finds no work tree in the folder";
    let inside = git_answer(dir, &["rev-parse", "--is-inside-work-tree"], step)?;
    if String::from_utf8_lossy(&inside).trim() != "true" {
        return Err(Unfit::NotAllowed(step));
    }
    let out = git_answer(dir, &["rev-parse", "--show-toplevel"], step)?;
    let top = String::from_utf8(out).map_err(|_| Unfit::NotAllowed(step))?;
    match top.trim_end_matches(['\r', '\n']) {
        "" => Err(Unfit::NotAllowed(step)),
        top => Ok(PathBuf::from(top)),
    }
}

/// A `--quiet` ref lookup: `Some(Some(stdout))` when git exits 0, `Some(None)` when it exits 1
/// (no such ref), `None` when git fails in any other way, runs past its deadline or prints past
/// its cap.
fn git_lookup(dir: &Path, args: &[&str]) -> Option<Option<String>> {
    match screen0_outcome(dir, args, git::REF, &[], "a ref cannot be looked up").ok()? {
        Ok(out) => Some(Some(String::from_utf8_lossy(&out).trim().to_owned())),
        Err(1) => Some(None),
        Err(_) => None,
    }
}

/// What `origin/HEAD` names when the repository has that branch itself, else the branch `HEAD` is
/// on, else `main` or `master`. A ref git says is not there moves on to the next; a lookup that fails
/// leaves the branch unknown (`None`), since moving on would name a lower-ranked branch.
fn git_default_branch(dir: &Path) -> Option<String> {
    let origin_head = ["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"];
    if let Some(full) = git_lookup(dir, &origin_head)?
        && let Some(branch) = full.strip_prefix("refs/remotes/origin/")
        && !branch.is_empty()
    {
        // The Seed and a landing use the branch itself: after `git clone -b develop` there is
        // only the remote's `main`.
        let commit = format!("refs/heads/{branch}^{{commit}}");
        if git_lookup(dir, &["rev-parse", "--verify", "--quiet", &commit])?.is_some() {
            return Some(branch.to_owned());
        }
        if !lacks_branch(dir, branch) {
            return None;
        }
    }
    if let Some(head) = git_lookup(dir, &["symbolic-ref", "--quiet", "HEAD"])?
        && let Some(branch) = head.strip_prefix("refs/heads/")
        && !branch.is_empty()
    {
        return Some(branch.to_owned());
    }
    for candidate in ["main", "master"] {
        let full = format!("refs/heads/{candidate}");
        if git_lookup(dir, &["show-ref", "--verify", "--quiet", &full])?.is_some() {
            return Some(candidate.to_owned());
        }
    }
    None
}

/// `git config -z --includes <args>` in `dir` under [`git::REF`], for a `--get-regexp`: its
/// stdout, empty when it exits 1 (no key matches). An error about `step` when git fails in any
/// other way, runs past its deadline or prints past its cap. Reading config runs nothing, no
/// hook either.
fn config_listing(dir: &Path, args: &[&str], step: &'static str) -> Result<Vec<u8>, Unfit> {
    let mut argv = vec!["config", "-z", "--includes"];
    argv.extend_from_slice(args);
    match git::outcome(dir, &argv, screen0_opts(git::REF, &[])) {
        Ok(Ok(out)) => Ok(out),
        Ok(Err(1)) => Ok(Vec::new()),
        Ok(Err(_)) => Err(Unfit::NotAllowed(step)),
        Err(unended) => Err(Unfit::git(step, unended)),
    }
}

/// Whether git takes the repository at `dir` for a partial clone, includes followed:
/// `extensions.partialClone` is set, or some `remote.<name>.promisor` is true. A partial clone
/// fetches each object it lacks from such a remote, through a program its config may name.
/// The Screen 0 environment stops that, but `GIT_NO_LAZY_FETCH` needs git 2.44, and the
/// upload-pack of git 2.38 to 2.45.0 fetches lazily within Seed's fetch from the folder, so
/// such a folder is refused. git looks at nothing else: a `pack-*.promisor` file without that
/// config fetches nothing. An error when a listing fails.
fn is_partial_clone(dir: &Path) -> Result<bool, Unfit> {
    let step = "git cannot say whether it is a partial clone";
    let extension = ["--get-regexp", r"^extensions\.partialclone$"];
    if !config_listing(dir, &extension, step)?.is_empty() {
        return Ok(true);
    }
    // `--type=bool` gives each value as `true` or `false`, after `<key>\n`.
    let promisors = ["--type=bool", "--get-regexp", r"^remote\..*\.promisor$"];
    Ok(config_listing(dir, &promisors, step)?
        .split(|&b| b == 0)
        .any(|entry| entry.ends_with(b"\ntrue")))
}

/// Whether the repository at `dir` is a shallow clone. git refuses to take its branch into the
/// canonical repository, so nothing could be prepared from it. An error when git fails.
fn is_shallow(dir: &Path) -> Result<bool, Unfit> {
    let step = "git cannot say whether it is a shallow clone";
    let answer = git_answer(dir, &["rev-parse", "--is-shallow-repository"], step)?;
    Ok(String::from_utf8_lossy(&answer).trim() != "false")
}

/// The top of the work tree `dir` is in, for a folder [`inspect`] called a Git repository.
pub(crate) fn toplevel(dir: &Path) -> Option<PathBuf> {
    git_toplevel(dir).ok()?.canonicalize().ok()
}

/// Whether the repository at `dir` has a commit on its branch `branch`. `false` when git fails
/// too, which [`lacks_branch`] tells apart.
pub(crate) fn has_branch(dir: &Path, branch: &str) -> bool {
    let commit = format!("refs/heads/{branch}^{{commit}}");
    let args = ["rev-parse", "--verify", "--quiet", &commit];
    git_lookup(dir, &args).flatten().is_some()
}

/// Whether git says that the repository at `dir` has no branch `branch`. `false` when git fails,
/// or cannot read the branch or its commit: for those two `rev-parse` alone says 1 as well. An
/// alias (a symbolic ref) of a branch that is not there is none either.
pub(crate) fn lacks_branch(dir: &Path, branch: &str) -> bool {
    let leads_to = |name: &str| git_lookup(dir, &["symbolic-ref", "--quiet", "--", name]);
    let mut full = format!("refs/heads/{branch}");
    match leads_to(&full) {
        // Git followed the alias to its end, which has to be looked at itself.
        Some(Some(end)) if leads_to(&end) == Some(None) => full = end,
        Some(None) => {}
        _ => return false,
    }
    git_lookup(dir, &["rev-parse", "--verify", "--quiet", &full]) == Some(None)
}

/// Whether git says that the repository at `dir` holds no commit, on its `HEAD` or on any
/// branch. `false` when git fails: that is no sign of an empty project.
pub(crate) fn has_no_commit(dir: &Path) -> bool {
    let head = ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"];
    let branches = ["for-each-ref", "--count=1", "refs/heads"];
    git_lookup(dir, &head) == Some(None)
        && git_lookup(dir, &branches).flatten().as_deref() == Some("")
}

/// The person's own ignore file, which `git add` by them would follow: the last
/// `core.excludesFile` of the global config files under `home`, else git's default place. The
/// manager's git reads no global config, so it has to be named. `None` when a config file
/// cannot be read.
fn global_excludes(dir: &Path, home: &Path, xdg: Option<OsString>) -> Option<OsString> {
    let xdg = xdg
        .filter(|v| !v.is_empty())
        .map_or_else(|| home.join(".config"), PathBuf::from)
        .join("git");
    let home_env = [("HOME", home.to_str()?)];
    // git reads both, `~/.gitconfig` last.
    for file in [home.join(".gitconfig"), xdg.join("config")] {
        if !file.exists() {
            continue;
        }
        let args = [
            "config",
            "-z",
            "--includes",
            "--type=path",
            "--file",
            file.to_str()?,
            "--get",
            "core.excludesFile",
        ];
        let opts = Opts {
            limits: git::REF,
            read_only: true,
            config: &[],
            env: &home_env,
        };
        match git::outcome(dir, &args, opts).ok()? {
            Ok(out) => {
                let value = out.strip_suffix(b"\0").unwrap_or(&out);
                return Some(OsString::from_vec(value.to_vec()));
            }
            Err(1) => {}
            Err(_) => return None,
        }
    }
    Some(xdg.join("ignore").into_os_string())
}

/// Who the commits are by that land in the repository `repo` (DESIGN.md §9.1): the `user.name`
/// and `user.email` its git config gives, with the config of the person at `home` below its
/// own. [`CommitIdentity::manager`] when git knows none.
pub(crate) fn person_identity(repo: &Path, home: Option<&Path>) -> CommitIdentity {
    identity_under(repo, home, std::env::var_os("XDG_CONFIG_HOME"))
}

fn identity_under(repo: &Path, home: Option<&Path>, xdg: Option<OsString>) -> CommitIdentity {
    // Each read has the repository's own config over one of the two files of the person, the
    // stronger one first. Without any, the repository's own config is left.
    let home = home.and_then(Path::to_str).unwrap_or_default();
    let mut files = Vec::new();
    if !home.is_empty() {
        let xdg = xdg
            .filter(|v| !v.is_empty())
            .map_or_else(|| Path::new(home).join(".config"), PathBuf::from);
        files.extend([Path::new(home).join(".gitconfig"), xdg.join("git/config")]);
    }
    let mut reads: Vec<_> = files
        .iter()
        .filter(|file| file.exists())
        .filter_map(|file| Some(vec![("HOME", home), ("GIT_CONFIG_GLOBAL", file.to_str()?)]))
        .collect();
    if reads.is_empty() {
        reads.push(Vec::new());
    }
    let (mut name, mut email) = (None, None);
    for env in &reads {
        let args = ["config", "-z", "--get-regexp", "^user\\.(name|email)$"];
        let opts = Opts {
            env,
            ..screen0_opts(git::REF, &[])
        };
        let out = git::run(repo, &args, opts).unwrap_or_default();
        let (mut its_name, mut its_email) = (None, None);
        // The last value of a key is the one that counts.
        for entry in String::from_utf8_lossy(&out).split('\0') {
            match entry.split_once('\n') {
                Some(("user.name", v)) => its_name = Some(v.to_owned()),
                Some(("user.email", v)) => its_email = Some(v.to_owned()),
                _ => {}
            }
        }
        name = name.or(its_name);
        email = email.or(its_email);
    }
    name.zip(email)
        .and_then(|(name, email)| CommitIdentity::person(&name, &email))
        .unwrap_or_else(CommitIdentity::manager)
}

/// The files that hold secrets by their name and that a project's `.gitignore` usually lists,
/// as git pathspecs. A Keynote file is a `*.key` too: to leave one out, and say so, is better
/// than to commit the key of a server.
const SECRET_FILES: &[&str] = &[
    ":(glob)**/.env",
    ":(glob)**/.env.*",
    ":(glob)**/.envrc",
    ":(glob)**/.git-credentials",
    ":(glob)**/.netrc",
    ":(glob)**/.npmrc",
    ":(glob)**/.pypirc",
    ":(glob)**/credentials.json",
    ":(glob)**/*.key",
    ":(glob)**/*.pem",
    ":(glob)**/*.p12",
    ":(glob)**/*.pfx",
    ":(glob)**/id_dsa",
    ":(glob)**/id_rsa",
    ":(glob)**/id_ecdsa",
    ":(glob)**/id_ed25519",
    ":(exclude,glob)**/.env.example",
    ":(exclude,glob)**/.env.sample",
    ":(exclude,glob)**/.env.template",
];

/// Keep the [`SECRET_FILES`] of the new repository at `dir` out of git with its own exclude
/// file, and give their paths. `None` when that cannot be done.
fn leave_out_secrets(dir: &Path, opts: Opts<'_>) -> Option<Vec<String>> {
    let mut args = vec!["ls-files", "-z", "--others", "--exclude-standard", "--"];
    args.extend_from_slice(SECRET_FILES);
    let found = git::run(dir, &args, opts)?;
    let (mut rules, mut names) = (Vec::new(), Vec::new());
    for path in found.split(|&b| b == 0).filter(|p| !p.is_empty()) {
        // The exclude file has one rule on each line.
        if path.iter().any(u8::is_ascii_control) {
            return None;
        }
        rules.push(b'/');
        for &b in path {
            if b"\\*?[ ".contains(&b) {
                rules.push(b'\\');
            }
            rules.push(b);
        }
        rules.push(b'\n');
        names.push(String::from_utf8_lossy(path).into_owned());
    }
    let info = dir.join(".git/info");
    fs::create_dir_all(&info).ok()?;
    fs::write(info.join("exclude"), rules).ok()?;
    Some(names)
}

/// Make the plain folder `dir` a repository whose one commit on `main` holds its files (§25.1
/// `git_init`), but neither those that the ignore file of the person at `home` lists nor the
/// [`SECRET_FILES`], whose paths it gives. `None` when git failed: the folder is then as it was.
pub(crate) fn make_repository(dir: &Path, home: Option<&Path>) -> Option<Vec<String>> {
    let dot_git = dir.join(".git");
    if dot_git.symlink_metadata().is_ok() {
        return None;
    }
    let excludes =
        match home.map(|home| global_excludes(dir, home, std::env::var_os("XDG_CONFIG_HOME"))) {
            None => None,
            // Committing what the person keeps out of git (a `.env`) is worse than no commit.
            Some(None) => return None,
            Some(Some(file)) => Some(format!("core.excludesFile={}", file.to_str()?)),
        };
    let excludes: Vec<&str> = excludes.as_deref().into_iter().collect();
    let who = person_identity(dir, home).env(None);
    let env: Vec<(&str, &str)> = SCREEN0_ENV
        .iter()
        .copied()
        .chain(who.iter().map(|(key, value)| (*key, value.as_str())))
        .collect();
    let opts = |limits, config| Opts {
        limits,
        read_only: false,
        config,
        env: &env,
    };
    let init = ["init", "-q", "--template=", "-b", "main"];
    // A `.gitignore` in the folder outranks the exclude file, and may take a secret back in.
    let unstage = ["rm", "-q", "-f", "--cached", "--ignore-unmatch", "--"];
    let unstage = [&unstage[..], SECRET_FILES].concat();
    let commit = ["commit", "-q", "--allow-empty", "-m", "Start"];
    let made = git::run(dir, &init, opts(git::PLUMBING, &[]))
        .and_then(|_| leave_out_secrets(dir, opts(git::STATUS, &excludes)))
        .filter(|_| git::run(dir, &["add", "-A"], opts(git::WHOLE_REPO, &excludes)).is_some())
        .filter(|_| git::run(dir, &unstage, opts(git::WHOLE_REPO, &[])).is_some())
        .filter(|_| git::run(dir, &commit, opts(git::WHOLE_REPO, &[])).is_some());
    if made.is_none() {
        let _ = fs::remove_dir_all(&dot_git);
    }
    made
}

/// Make the folder `dir` a repository without a commit, whose files stay as they are and
/// untracked. `false` when git failed.
pub(crate) fn begin_repository(dir: &Path, branch: &str) -> bool {
    let args = ["init", "-q", "--template=", "-b", branch];
    git::run(
        dir,
        &args,
        Opts {
            limits: git::PLUMBING,
            read_only: false,
            config: &[],
            env: SCREEN0_ENV,
        },
    )
    .is_some()
}

/// Make a new empty folder in the plain folder `dir` for the project (§25.1 `subdir`), at a
/// path that is not `known` as the folder of another project, there or gone.
///
/// # Errors
/// It cannot be made, or every name is taken.
pub(crate) fn make_subfolder(
    dir: &Path,
    known: impl Fn(&Path) -> bool,
) -> std::io::Result<PathBuf> {
    for n in 1..100 {
        let name = match n {
            1 => "orch-project".to_owned(),
            n => format!("orch-project-{n}"),
        };
        let path = dir.join(name);
        if known(&path) {
            continue;
        }
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}

/// The Screen 0 dirty count of the work tree at `dir` ([`git_dirty_files`] under
/// [`git::STATUS`]), for everyone who counts the person's changes: it runs no program the
/// folder names and writes nothing. `None` when unknown.
pub(crate) fn dirty_files(dir: &Path, guard: &FolderGuard) -> Option<i64> {
    git_dirty_files(dir, git::STATUS, guard.home.as_deref())
}

/// Whether the config of the repository at `dir`, includes followed, defines any filter driver,
/// whose smudge or process program a checkout would run; an error when the drivers cannot be
/// listed or named (see [`filter_overrides`]).
pub(crate) fn defines_filter_driver(dir: &Path) -> Result<bool, Unfit> {
    filter_overrides(dir).map(|overrides| !overrides.is_empty())
}

/// Changed and untracked paths of the work tree; `None` (unknown) when `git status` fails,
/// runs past `limits.timeout` or lists more than `limits.max_stdout` bytes, or when the filter
/// drivers cannot be listed or turned off (see [`filter_overrides`]).
///
/// `git status` re-reads a tracked file whose stat data changed, and reads it through the
/// clean or process filter its attributes name. With every driver the folder's config defines
/// turned off, git fails instead of reading such a file, so the count is either the one a
/// status running those filters would give, or unknown. `--ignore-submodules=dirty`, which
/// the repository's `submodule.<name>.ignore` cannot override, keeps git from running a status
/// inside each populated submodule, with that submodule's own filters: a submodule checked out
/// at another commit still counts, changes inside one do not.
///
/// What the ignore file of the person at `home` lists is no change to them (a `.DS_Store`), as
/// in their own `git status`. It counts when that file cannot be found out.
fn git_dirty_files(dir: &Path, limits: Limits, home: Option<&Path>) -> Option<i64> {
    let mut overrides = filter_overrides(dir).ok()?;
    let excludes = home
        .and_then(|home| global_excludes(dir, home, std::env::var_os("XDG_CONFIG_HOME")))
        .and_then(|file| file.into_string().ok());
    overrides.extend(excludes.map(|file| format!("core.excludesFile={file}")));
    let out = screen0_outcome(
        dir,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=dirty",
        ],
        limits,
        &overrides,
        "git status failed",
    )
    .ok()?
    .ok()?;
    let mut count: i64 = 0;
    let mut iter = out.split(|&b| b == 0);
    while let Some(entry) = iter.next() {
        if entry.is_empty() {
            continue;
        }
        count += 1;
        // Rename/copy porcelain v1 -z entries emit a second NUL-terminated original path
        // when either the index (X) or worktree (Y) status column is R or C.
        if entry.len() >= 2 && (matches!(entry[0], b'R' | b'C') || matches!(entry[1], b'R' | b'C'))
        {
            let _ = iter.next();
        }
    }
    Some(count)
}

/// `-c` options that turn off every filter driver the folder's config defines, includes
/// followed as `git status` follows them: for each driver `<d>`, `filter.<d>.process=` leaves
/// it no program (git takes `clean` only while `process` is unset, and an empty one is set),
/// `filter.<d>.clean=` would too if that changed, and `filter.<d>.required=true` makes git fail
/// rather than take a file's bytes unfiltered. Reading config runs nothing.
///
/// An error when the listing fails, runs past [`git::REF`] or prints past its cap, or names a
/// driver that `-c` cannot carry (see [`subsections`]).
fn filter_overrides(dir: &Path) -> Result<Vec<String>, Unfit> {
    let step = "the filter drivers its config names cannot be listed";
    let out = config_listing(dir, &["--name-only", "--get-regexp", r"^filter\."], step)?;
    Ok(subsections(&out, "filter")
        .ok_or(Unfit::NotAllowed(
            "its config names filter drivers that cannot be turned off",
        ))?
        .into_iter()
        .flat_map(|d| ["clean=", "process=", "required=true"].map(|v| format!("filter.{d}.{v}")))
        .collect())
}

/// `-c` options that turn off every hook the folder's config names, includes followed: for
/// each `hook.<name>.*` key, `hook.<name>.enabled=false`. Recent git (seen on 2.54 and 2.56)
/// runs the `hook.<name>.command` of each hook on every `hook.<name>.event`
/// (`reference-transaction` on each ref update, `post-merge`, `post-checkout`,
/// `post-index-change`), besides the scripts in `core.hooksPath`, which the safety options
/// point at `/dev/null` and which covers none of them; not every such git reads an event-wide
/// `hook.<event>.enabled` (2.54 does not). A git without config hooks reads no `hook.*` key,
/// so the options change nothing there. Reading config runs nothing.
///
/// An error when the listing fails, runs past [`git::REF`] or prints past its cap, or names a
/// hook that `-c` cannot carry (see [`subsections`]): every git that runs in the folder then
/// fails, a check refuses it and a count is unknown.
pub(crate) fn hook_overrides(dir: &Path) -> Result<Vec<String>, Unfit> {
    // The first git of every look, so a repository that git cannot read ends here.
    let step = "git cannot read the repository and its config";
    let out = config_listing(dir, &["--name-only", "--get-regexp", r"^hook\."], step)?;
    Ok(subsections(&out, "hook")
        .ok_or(Unfit::NotAllowed(
            "its config names hooks that cannot be turned off",
        ))?
        .into_iter()
        .map(|name| format!("hook.{name}.enabled=false"))
        .collect())
}

/// The subsections of `section` that a `--name-only -z` listing of `<section>.*` keys names:
/// in `<section>.<name>.<variable>`, everything between the first and the last dot, its case
/// kept, as only the section and variable names of a key are case-insensitive;
/// `<section>.<variable>` names none. `None` when a name cannot go into a `-c` option: one
/// with `=` (git splits `-c` at the first one) or not UTF-8.
fn subsections<'a>(listing: &'a [u8], section: &str) -> Option<BTreeSet<&'a str>> {
    let mut names = BTreeSet::new();
    for key in listing.split(|&b| b == 0).filter(|k| !k.is_empty()) {
        let rest = std::str::from_utf8(key)
            .ok()?
            .strip_prefix(section)?
            .strip_prefix('.')?;
        let Some((name, _)) = rest.rsplit_once('.') else {
            continue;
        };
        if name.contains('=') {
            return None;
        }
        names.insert(name);
    }
    Some(names)
}

fn scan_project(dir: &Path) -> (Vec<String>, Vec<String>) {
    let mut manifests = BTreeSet::new();
    let mut languages = BTreeSet::new();
    let mut has_tsconfig = false;
    let mut has_package_json = false;

    if let Ok(rd) = fs::read_dir(dir) {
        for entry in rd.take(MAX_SCAN_ENTRIES).flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            match name.as_str() {
                "Cargo.toml" => {
                    manifests.insert(name);
                    languages.insert("rust".to_owned());
                }
                "pyproject.toml" | "setup.py" | "setup.cfg" | "requirements.txt" | "Pipfile"
                | "uv.lock" => {
                    manifests.insert(name);
                    languages.insert("python".to_owned());
                }
                "package.json" => {
                    manifests.insert(name);
                    has_package_json = true;
                }
                "tsconfig.json" => {
                    manifests.insert(name);
                    has_tsconfig = true;
                    languages.insert("typescript".to_owned());
                }
                "go.mod" => {
                    manifests.insert(name);
                    languages.insert("go".to_owned());
                }
                "pom.xml" | "build.gradle" => {
                    manifests.insert(name);
                    languages.insert("java".to_owned());
                }
                "build.gradle.kts" => {
                    manifests.insert(name);
                    languages.insert("kotlin".to_owned());
                }
                "Gemfile" => {
                    manifests.insert(name);
                    languages.insert("ruby".to_owned());
                }
                "composer.json" => {
                    manifests.insert(name);
                    languages.insert("php".to_owned());
                }
                "mix.exs" => {
                    manifests.insert(name);
                    languages.insert("elixir".to_owned());
                }
                "Package.swift" => {
                    manifests.insert(name);
                    languages.insert("swift".to_owned());
                }
                "pubspec.yaml" => {
                    manifests.insert(name);
                    languages.insert("dart".to_owned());
                }
                "CMakeLists.txt" | "Makefile" => {
                    manifests.insert(name);
                }
                _ => {}
            }
        }
    }

    if has_package_json && !has_tsconfig {
        languages.insert("javascript".to_owned());
    }

    if languages.is_empty() {
        scan_extensions(dir, &mut languages);
        let src = dir.join("src");
        if src.is_dir() {
            scan_extensions(&src, &mut languages);
        }
    }

    (
        manifests.into_iter().collect(),
        languages.into_iter().collect(),
    )
}

fn scan_extensions(dir: &Path, languages: &mut BTreeSet<String>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.take(MAX_SCAN_ENTRIES).flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let path = entry.path();
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let lang = match ext {
            "rs" => "rust",
            "py" => "python",
            "ts" | "tsx" => "typescript",
            "js" | "jsx" | "mjs" | "cjs" => "javascript",
            "go" => "go",
            "java" => "java",
            "kt" | "kts" => "kotlin",
            "rb" => "ruby",
            "c" | "h" => "c",
            "cpp" | "cc" | "cxx" | "hpp" => "cpp",
            "sh" => "shell",
            _ => continue,
        };
        languages.insert(lang.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_program::install;
    use std::os::unix::fs::symlink;
    use std::process::Command;

    fn run_git(dir: &Path, args: &[&str]) {
        let out = git::run(
            dir,
            args,
            Opts {
                limits: git::WHOLE_REPO,
                read_only: true,
                config: &["user.name=test", "user.email=test@example.com"],
                env: &[],
            },
        );
        assert!(out.is_some(), "git {args:?} failed");
    }

    fn guard_in(root: &Path) -> FolderGuard {
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        FolderGuard::new(
            home.join(".local/state/agent-orchestrator"),
            home.join(".config/agent-orchestrator"),
            Some(home),
        )
    }

    #[test]
    fn refuses_relative_missing_file_root_home_and_orch_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let state = &guard.forbidden_roots[0];
        let config = &guard.forbidden_roots[1];
        fs::create_dir_all(state.join("nested")).unwrap();
        fs::create_dir_all(config.join("control")).unwrap();

        let file = tmp.path().join("plain.txt");
        fs::write(&file, "hi").unwrap();
        let home = guard.home.as_ref().unwrap();
        let link_to_state = home.join("sneaky");
        symlink(state, &link_to_state).unwrap();

        for bad in [
            "".to_owned(),
            "relative/dir".to_owned(),
            "/tmp/has\0nul".to_owned(),
            tmp.path()
                .join("does-not-exist")
                .to_string_lossy()
                .into_owned(),
            file.to_string_lossy().into_owned(),
            "/".to_owned(),
            home.to_string_lossy().into_owned(),
            home.join(".local").to_string_lossy().into_owned(),
            home.join(".config").to_string_lossy().into_owned(),
            state.to_string_lossy().into_owned(),
            state.join("nested").to_string_lossy().into_owned(),
            config.to_string_lossy().into_owned(),
            config.join("control").to_string_lossy().into_owned(),
            link_to_state.to_string_lossy().into_owned(),
        ] {
            let info = inspect(&bad, &guard);
            assert_eq!(info.kind, FolderKind::Refused, "path {bad:?} -> {info:?}");
            assert_eq!(info.default_branch, None);
            assert_eq!(info.dirty_files, None);
            assert!(info.manifests.is_empty());
            assert!(info.languages.is_empty());
        }

        // Missing path under $HOME still formats path_display with ~/ prefix (§27.7).
        let missing_home = home.join("missing");
        let missing_info = inspect(missing_home.to_str().unwrap(), &guard);
        assert_eq!(missing_info.kind, FolderKind::Refused);
        assert_eq!(missing_info.path_display, "~/missing");
    }

    #[test]
    fn classifies_empty_and_plain_folders_with_home_display() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let home = guard.home.as_ref().unwrap();

        let empty = home.join("work/new-app");
        fs::create_dir_all(&empty).unwrap();
        let info = inspect(empty.to_str().unwrap(), &guard);
        assert_eq!(info.kind, FolderKind::Empty);
        assert_eq!(info.path_display, "~/work/new-app");
        assert_eq!(info.default_branch, None);
        assert_eq!(info.dirty_files, None);
        assert!(info.manifests.is_empty());
        assert!(info.languages.is_empty());

        let plain = home.join("work/demo");
        fs::create_dir_all(&plain).unwrap();
        fs::write(plain.join("package.json"), "{}\n").unwrap();
        let info = inspect(plain.to_str().unwrap(), &guard);
        assert_eq!(info.kind, FolderKind::Plain);
        assert_eq!(info.path_display, "~/work/demo");
        assert_eq!(info.default_branch, None);
        assert_eq!(info.dirty_files, None);
        assert_eq!(info.manifests, vec!["package.json"]);
        assert_eq!(info.languages, vec!["javascript"]);

        // Adding tsconfig.json upgrades detection to typescript.
        fs::write(plain.join("tsconfig.json"), "{}\n").unwrap();
        let ts_info = inspect(plain.to_str().unwrap(), &guard);
        assert_eq!(ts_info.manifests, vec!["package.json", "tsconfig.json"]);
        assert_eq!(ts_info.languages, vec!["typescript"]);
    }

    #[test]
    fn classifies_git_repo_branch_dirty_count_and_manifests() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let repo = tmp.path().join("proj");
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "master"]);
        fs::write(repo.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        run_git(&repo, &["add", "Cargo.toml"]);
        run_git(&repo, &["commit", "-q", "-m", "init"]);

        let clean = inspect(repo.to_str().unwrap(), &guard);
        assert_eq!(clean.kind, FolderKind::Git);
        assert_eq!(clean.default_branch.as_deref(), Some("master"));
        assert_eq!(clean.dirty_files, Some(0));
        assert_eq!(clean.manifests, vec!["Cargo.toml"]);
        assert_eq!(clean.languages, vec!["rust"]);

        // One modified tracked file + one untracked file -> dirty_files == 2.
        fs::write(repo.join("Cargo.toml"), "[package]\nname = \"y\"\n").unwrap();
        fs::write(repo.join("notes.txt"), "draft\n").unwrap();
        let dirty = inspect(repo.to_str().unwrap(), &guard);
        assert_eq!(dirty.kind, FolderKind::Git);
        assert_eq!(dirty.dirty_files, Some(2));

        // Renamed staged file still counts as 1 dirty entry, not 2.
        run_git(&repo, &["add", "notes.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "add notes"]);
        run_git(&repo, &["mv", "notes.txt", "renamed.txt"]);
        let renamed = inspect(repo.to_str().unwrap(), &guard);
        assert_eq!(renamed.dirty_files, Some(2));

        // Untracked files inside a new directory are counted individually (--untracked-files=all).
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join("src/a.rs"), "fn a() {}\n").unwrap();
        fs::write(repo.join("src/b.rs"), "fn b() {}\n").unwrap();
        let with_untracked = inspect(repo.to_str().unwrap(), &guard);
        assert_eq!(with_untracked.dirty_files, Some(4));

        // A tag with the same name as the branch still yields "master" (not "heads/master").
        run_git(&repo, &["tag", "master"]);
        let tagged = inspect(repo.to_str().unwrap(), &guard);
        assert_eq!(tagged.default_branch.as_deref(), Some("master"));

        // refs/remotes/origin/HEAD naming a branch that is not here falls back to HEAD.
        run_git(
            &repo,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/gone",
            ],
        );
        let dangling_remote = inspect(repo.to_str().unwrap(), &guard);
        assert_eq!(dangling_remote.default_branch.as_deref(), Some("master"));

        // Subdirectory of a healthy git repository is classified as Git.
        let healthy_sub = inspect(repo.join("src").to_str().unwrap(), &guard);
        assert_eq!(healthy_sub.kind, FolderKind::Git, "{healthy_sub:?}");
        assert_eq!(healthy_sub.default_branch.as_deref(), Some("master"));

        // Broken `.git` file pointing to a missing worktree is Refused at root and in subdirs.
        let broken = tmp.path().join("broken-wt");
        fs::create_dir_all(broken.join("src")).unwrap();
        fs::create_dir_all(broken.join("empty")).unwrap();
        fs::write(broken.join(".git"), "gitdir: ../nonexistent-worktree\n").unwrap();
        fs::write(broken.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        fs::write(broken.join("src/a.rs"), "fn a() {}\n").unwrap();
        for path in [broken.clone(), broken.join("src"), broken.join("empty")] {
            let broken_info = inspect(path.to_str().unwrap(), &guard);
            assert_eq!(
                broken_info.kind,
                FolderKind::Refused,
                "path {path:?} -> {broken_info:?}"
            );
        }

        // Plain and empty folders outside the broken checkout keep their normal classification.
        let outside_plain = tmp.path().join("outside-plain");
        let outside_empty = tmp.path().join("outside-empty");
        fs::create_dir_all(&outside_plain).unwrap();
        fs::create_dir_all(&outside_empty).unwrap();
        fs::write(outside_plain.join("notes.txt"), "ok\n").unwrap();
        assert_eq!(
            inspect(outside_plain.to_str().unwrap(), &guard).kind,
            FolderKind::Plain
        );
        assert_eq!(
            inspect(outside_empty.to_str().unwrap(), &guard).kind,
            FolderKind::Empty
        );
    }

    #[test]
    fn counts_staged_and_intent_to_add_renames_as_single_dirty_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let repo = tmp.path().join("rename-repo");
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        let body = "alpha\nbeta\ngamma\ndelta\n";
        fs::write(repo.join("old.txt"), body).unwrap();
        run_git(&repo, &["add", "old.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "add old"]);

        // Worktree rename with `git add -N` produces ` R new.txt\0old.txt\0` (Y == 'R').
        fs::rename(repo.join("old.txt"), repo.join("new.txt")).unwrap();
        run_git(&repo, &["add", "-N", "new.txt"]);
        assert_eq!(inspect(repo.to_str().unwrap(), &guard).dirty_files, Some(1));

        // Adding a separate untracked file brings dirty count to 2.
        fs::write(repo.join("extra.txt"), "extra\n").unwrap();
        assert_eq!(inspect(repo.to_str().unwrap(), &guard).dirty_files, Some(2));
        fs::remove_file(repo.join("extra.txt")).unwrap();

        // Staged rename (`R  new.txt\0old.txt\0`, X == 'R') also counts as 1.
        run_git(&repo, &["add", "-A"]);
        assert_eq!(inspect(repo.to_str().unwrap(), &guard).dirty_files, Some(1));
    }

    #[test]
    fn inspect_does_not_modify_git_index_and_isolates_git_env() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let repo = tmp.path().join("clean-repo");
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        let tracked = repo.join("README.md");
        fs::write(&tracked, "hello\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(&repo, &["commit", "-q", "-m", "init"]);

        // Shift tracked file's mtime so git status without GIT_OPTIONAL_LOCKS=0 would refresh index.
        let file = fs::OpenOptions::new().write(true).open(&tracked).unwrap();
        let shifted = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        file.set_modified(shifted).unwrap();
        drop(file);

        let index_path = repo.join(".git/index");
        let before = fs::read(&index_path).unwrap();
        let info = inspect(repo.to_str().unwrap(), &guard);
        let after = fs::read(&index_path).unwrap();
        assert_eq!(info.kind, FolderKind::Git);
        assert_eq!(info.dirty_files, Some(0));
        assert_eq!(
            before, after,
            "read-only folder inspect must not rewrite .git/index"
        );

        // Run inspect() in a child process whose real OS environment has GIT_DIR / GIT_WORK_TREE
        // pointing at a second repository on another branch, and verify neither repo is affected.
        let other = tmp.path().join("other-repo");
        fs::create_dir_all(&other).unwrap();
        run_git(&other, &["init", "-q", "-b", "other-branch"]);
        fs::write(other.join("other.txt"), "x\n").unwrap();
        run_git(&other, &["add", "other.txt"]);
        run_git(&other, &["commit", "-q", "-m", "other"]);
        let other_index_before = fs::read(other.join(".git/index")).unwrap();
        let other_head_before = fs::read(other.join(".git/HEAD")).unwrap();

        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "phase0::folder::tests::child_inspect_under_polluted_git_env",
                "--nocapture",
            ])
            .env("GIT_DIR", other.join(".git"))
            .env("GIT_WORK_TREE", &other)
            .env("ORCH_TEST_POLLUTED_REPO", &repo)
            .env("ORCH_TEST_POLLUTED_ROOT", tmp.path())
            .status()
            .unwrap();
        assert!(status.success(), "child process check failed");
        assert_eq!(
            fs::read(other.join(".git/index")).unwrap(),
            other_index_before
        );
        assert_eq!(
            fs::read(other.join(".git/HEAD")).unwrap(),
            other_head_before
        );
        assert_eq!(fs::read(&index_path).unwrap(), before);
    }

    #[test]
    fn a_folder_is_known_before_its_changed_files_are_counted() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        committed_repo(&repo, &[("old.txt", "x")]);
        fs::write(repo.join("new.txt"), "x").unwrap();
        let (path, guard) = (repo.to_str().unwrap(), guard_in(tmp.path()));
        let counted = inspect(path, &guard);
        assert_eq!(counted.dirty_files, Some(1), "{counted:?}");
        let in_time = inspect_within(path, &guard, Duration::ZERO);
        let unknown = FolderInfo {
            dirty_files: None,
            ..counted
        };
        assert_eq!(in_time, unknown);
    }

    #[test]
    fn child_inspect_under_polluted_git_env() {
        let Ok(repo) = std::env::var("ORCH_TEST_POLLUTED_REPO") else {
            return;
        };
        let root = PathBuf::from(std::env::var("ORCH_TEST_POLLUTED_ROOT").unwrap());
        let guard = guard_in(&root);
        let info = inspect(&repo, &guard);
        assert_eq!(info.kind, FolderKind::Git, "{info:?}");
        assert_eq!(
            info.default_branch.as_deref(),
            Some("main"),
            "inherited GIT_DIR/GIT_WORK_TREE must not override target repo branch: {info:?}"
        );
        assert_eq!(info.dirty_files, Some(0));
    }

    #[test]
    fn a_ref_lookup_that_fails_leaves_the_default_branch_unknown_not_the_next_guess() {
        for case in [
            "origin-head-exits-128",
            "origin-head-never-exits",
            "show-ref-main-exits-128",
        ] {
            let fake = tempfile::tempdir().unwrap();
            assert!(
                git::testing::run_child_test(
                    "phase0::folder::tests::child_default_branch_under_a_failing_git",
                    fake.path(),
                    case,
                ),
                "{case}: the child test failed"
            );
        }
    }

    /// Git gives the exit code of a branch that is not there for it as well.
    #[test]
    fn a_branch_git_cannot_read_leaves_the_default_branch_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let repo = tmp.path().join("proj");
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        run_git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        run_git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let origin_head = ["refs/remotes/origin/HEAD", "refs/remotes/origin/main"];
        run_git(&repo, &["symbolic-ref", origin_head[0], origin_head[1]]);
        run_git(&repo, &["checkout", "-q", "-b", "topic"]);
        let found = || inspect(repo.to_str().unwrap(), &guard).default_branch;
        assert_eq!(found().as_deref(), Some("main"));
        let main = repo.join(".git/refs/heads/main");
        fs::write(&main, "junk\n").unwrap();
        assert_eq!(found(), None);
        fs::remove_file(&main).unwrap();
        assert_eq!(found().as_deref(), Some("topic"));
    }

    /// The test before that in a child process whose PATH starts with a fake git.
    #[test]
    fn child_default_branch_under_a_failing_git() {
        let Some((fake, case)) = git::testing::child_case() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let repo = tmp.path().join("proj");
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("a.txt"), "a\n").unwrap();
        run_git(&repo, &["add", "a.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "init"]);
        run_git(&repo, &["branch", "master"]);
        let words = match case.as_str() {
            // origin/HEAD names main while HEAD is on another branch.
            "origin-head-exits-128" | "origin-head-never-exits" => {
                run_git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
                let origin_head = ["refs/remotes/origin/HEAD", "refs/remotes/origin/main"];
                run_git(&repo, &["symbolic-ref", origin_head[0], origin_head[1]]);
                run_git(&repo, &["checkout", "-q", "-b", "feature"]);
                "symbolic-ref --quiet refs/remotes/origin/HEAD"
            }
            // A detached HEAD with both main and master.
            "show-ref-main-exits-128" => {
                run_git(&repo, &["checkout", "-q", "--detach"]);
                "show-ref --verify --quiet refs/heads/main"
            }
            other => panic!("unknown case {other}"),
        };
        let path = repo.to_str().unwrap();
        let healthy = inspect(path, &guard);
        assert_eq!(healthy.default_branch.as_deref(), Some("main"), "{case}");

        let hang = case.ends_with("never-exits");
        git::testing::fail_git(&fake, words, hang);
        let deadline = Duration::from_secs(2);
        let cap = hang.then(|| git::testing::cap_deadlines(deadline));
        let started = Instant::now();
        let failing = inspect(path, &guard);
        let took = started.elapsed();
        drop(cap);
        git::testing::heal_git(&fake);
        if hang {
            assert!(took >= deadline, "{case}: returned after {took:?}");
        }
        assert_eq!(failing.kind, FolderKind::Git, "{case}: {failing:?}");
        assert_eq!(failing.default_branch, None, "{case}: {failing:?}");
        assert_eq!(inspect(path, &guard), healthy, "{case}");
    }

    #[test]
    fn refuses_parent_of_dangling_symlink_config_root_and_unreadable_git_repo() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let project = tmp.path().join("project");
        fs::create_dir_all(home.join(".config")).unwrap();
        fs::create_dir_all(&project).unwrap();
        // Config root is a symlink pointing to a not-yet-created subdir inside `project`.
        let config_link = home.join(".config/agent-orchestrator");
        symlink(project.join("future"), &config_link).unwrap();
        let guard = FolderGuard::new(
            home.join(".local/state/agent-orchestrator"),
            config_link,
            Some(home),
        );
        let info = inspect(project.to_str().unwrap(), &guard);
        assert_eq!(
            info.kind,
            FolderKind::Refused,
            "parent of dangling symlink config root must be refused: {info:?}"
        );

        // Unreadable git repository must be refused before running git.
        let secret_repo = tmp.path().join("secret-repo");
        fs::create_dir_all(&secret_repo).unwrap();
        run_git(&secret_repo, &["init", "-q", "-b", "main"]);
        fs::set_permissions(&secret_repo, fs::Permissions::from_mode(0o000)).unwrap();
        let still_readable = fs::read_dir(&secret_repo).is_ok();
        if !still_readable {
            let info = inspect(secret_repo.to_str().unwrap(), &guard);
            fs::set_permissions(&secret_repo, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(info.kind, FolderKind::Refused, "{info:?}");
        } else {
            fs::set_permissions(&secret_repo, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    #[test]
    fn falls_back_to_source_file_extensions_without_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let dir = tmp.path().join("scripts");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/app.py"), "print(1)\n").unwrap();
        let info = inspect(dir.to_str().unwrap(), &guard);
        assert_eq!(info.kind, FolderKind::Plain);
        assert!(info.manifests.is_empty());
        assert_eq!(info.languages, vec!["python"]);
    }

    #[test]
    fn dirty_count_leaves_out_what_the_person_ignores_everywhere() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, home) = (tmp.path().join("repo"), tmp.path().join("home"));
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&home).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join(".DS_Store"), "x\n").unwrap();
        fs::write(home.join("ignored"), ".DS_Store\n").unwrap();
        let config = home.join(".gitconfig");
        fs::write(&config, "[core]\n\texcludesFile = ~/ignored\n").unwrap();
        let count = |home| git_dirty_files(&repo, git::STATUS, home);
        assert_eq!(count(Some(&home)), Some(0));
        assert_eq!(count(None), Some(1));
        fs::write(repo.join("new.md"), "x\n").unwrap();
        assert_eq!(count(Some(&home)), Some(1));
        // A config git cannot read: which files are ignored is not known.
        fs::write(&config, "[core\n").unwrap();
        assert_eq!(count(Some(&home)), Some(2));
    }

    #[test]
    fn dirty_count_is_unknown_when_status_prints_past_its_cap_or_never_exits() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        for i in 0..20 {
            fs::write(repo.join(format!("u{i:02}.txt")), "x\n").unwrap();
        }
        // Twenty `?? uNN.txt\0` records of 11 bytes: exactly 220 bytes fit, 219 do not.
        assert_eq!(git_dirty_files(&repo, git::STATUS, None), Some(20));
        let cap = |max_stdout| Limits {
            max_stdout,
            ..git::STATUS
        };
        assert_eq!(git_dirty_files(&repo, cap(220), None), Some(20));
        assert_eq!(git_dirty_files(&repo, cap(219), None), None);

        // A FIFO named .gitignore: git status blocks opening it, as no writer ever comes.
        let fifo = repo.join(".gitignore");
        git::testing::mkfifo(&fifo);
        let _release = git::testing::release_fifo_after(&fifo, Duration::from_secs(20));
        let limits = Limits {
            timeout: Duration::from_secs(1),
            ..git::STATUS
        };
        let started = Instant::now();
        assert_eq!(git_dirty_files(&repo, limits, None), None);
        let took = started.elapsed();
        assert!(
            took >= limits.timeout && took < limits.timeout + Duration::from_secs(8),
            "returned after {took:?}"
        );
        assert_eq!(git::testing::running_with(tmp.path()), Vec::<String>::new());
    }

    #[test]
    fn inspect_never_runs_the_fsmonitor_or_hooks_the_folder_config_names() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("a.txt"), "a\n").unwrap();
        run_git(&repo, &["add", "a.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "init"]);

        let marker = tmp.path().join("ran.log");
        let program = tmp.path().join("program.sh");
        install(
            &program,
            &format!("#!/bin/sh\necho \"$0\" >> '{}'\nexit 1\n", marker.display()),
        );
        let hooks = tmp.path().join("hooks");
        fs::create_dir_all(&hooks).unwrap();
        for hook in ["post-index-change", "reference-transaction"] {
            symlink(&program, hooks.join(hook)).unwrap();
        }
        let program = program.to_str().unwrap();
        run_git(&repo, &["config", "core.fsmonitor", program]);
        run_git(
            &repo,
            &["config", "core.hooksPath", hooks.to_str().unwrap()],
        );
        // A stale mtime makes git status refresh the index, which asks the fsmonitor.
        let file = fs::OpenOptions::new()
            .write(true)
            .open(repo.join("a.txt"))
            .unwrap();
        file.set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
        drop(file);

        let info = inspect(repo.to_str().unwrap(), &guard);
        assert_eq!(info.kind, FolderKind::Git, "{info:?}");
        assert_eq!(info.dirty_files, Some(0));
        assert!(
            !marker.exists(),
            "folder config ran: {:?}",
            fs::read_to_string(&marker)
        );
    }

    /// A program that appends its arguments to `marker`, then runs `then` (`exec cat` passes a
    /// filter's input through unchanged, so a git that runs it still answers).
    fn marker_program(dir: &Path, marker: &Path, then: &str) -> String {
        let path = dir.join("program.sh");
        install(
            &path,
            &format!("#!/bin/sh\necho \"$*\" >> '{}'\n{then}\n", marker.display()),
        );
        path.to_str().unwrap().to_owned()
    }

    /// Moves the mtime of `path` back by `secs`, so its stat data no longer matches the index.
    fn age(path: &Path, secs: u64) {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(std::time::SystemTime::now() - Duration::from_secs(secs))
            .unwrap();
    }

    /// `repo` on `main` with `files` committed and their stat data recorded an hour back, so no
    /// index entry is racy and `git status` reads no file's content until one changes.
    fn committed_repo(repo: &Path, files: &[(&str, &str)]) {
        fs::create_dir_all(repo).unwrap();
        run_git(repo, &["init", "-q", "-b", "main"]);
        for (name, body) in files {
            fs::write(repo.join(name), body).unwrap();
        }
        run_git(repo, &["add", "-A"]);
        run_git(repo, &["commit", "-q", "-m", "init"]);
        for (name, _) in files {
            age(&repo.join(name), 3600);
        }
        run_git(repo, &["update-index", "-q", "--refresh"]);
    }

    fn append(path: &Path, text: &[u8]) {
        use std::io::Write as _;

        let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(text).unwrap();
    }

    /// The dirty count `inspect` gives for the git repository `repo`, which must not run the
    /// program that writes `marker`.
    fn dirty_without_running(repo: &Path, guard: &FolderGuard, marker: &Path) -> Option<i64> {
        let info = inspect(repo.to_str().unwrap(), guard);
        assert_eq!(info.kind, FolderKind::Git, "{info:?}");
        assert!(
            !marker.exists(),
            "a program the folder names ran: {:?}",
            fs::read_to_string(marker)
        );
        info.dirty_files
    }

    /// A repository whose config defines a filter driver and whose attributes give it `a.txt`.
    struct FilterCase {
        name: &'static str,
        /// `.gitattributes` (committed) or `.git/info/attributes`, and its line for `a.txt`.
        attributes: (&'static str, &'static str),
        /// Appended to `.git/config`; `{p}` is the program that leaves a marker.
        config: &'static str,
        /// `.git/filters.inc`, for config that includes it.
        include: Option<&'static str>,
    }

    #[test]
    fn inspect_never_runs_a_filter_the_folder_config_defines() {
        const EVIL: &str = "[filter \"evil\"]\n\tclean = {p}\n";
        let committed = |rule| (".gitattributes", rule);
        let cases = [
            FilterCase {
                name: "clean",
                attributes: committed("*.txt filter=evil\n"),
                config: "[filter \"evil\"]\n\tclean = {p} %f\n",
                include: None,
            },
            FilterCase {
                name: "process",
                attributes: committed("*.txt filter=evil\n"),
                config: "[filter \"evil\"]\n\tprocess = {p}\n\trequired = true\n",
                include: None,
            },
            FilterCase {
                name: "include",
                attributes: committed("*.txt filter=evil\n"),
                config: "[include]\n\tpath = filters.inc\n",
                include: Some(EVIL),
            },
            FilterCase {
                name: "include-if",
                attributes: committed("*.txt filter=evil\n"),
                config: "[includeIf \"onbranch:main\"]\n\tpath = filters.inc\n",
                include: Some(EVIL),
            },
            FilterCase {
                name: "info-attributes",
                attributes: (".git/info/attributes", "a.txt filter=hidden\n"),
                config: "[filter \"hidden\"]\n\tclean = {p}\n",
                include: None,
            },
            // Section and variable names are case-insensitive, the driver name is not: `EviL`
            // and `evil` are two drivers, and the attribute names the first.
            FilterCase {
                name: "case",
                attributes: committed("*.txt filter=EviL\n"),
                config: "[FILTER \"EviL\"]\n\tCLEAN = {p}\n[filter \"evil\"]\n\tclean = {p}\n",
                include: None,
            },
            FilterCase {
                name: "dots",
                attributes: committed("*.txt filter=a.b\n"),
                config: "[filter \"a.b\"]\n\tclean = {p}\n",
                include: None,
            },
        ];
        for case in cases {
            let name = case.name;
            let tmp = tempfile::tempdir().unwrap();
            let guard = guard_in(tmp.path());
            let repo = tmp.path().join("repo");
            let marker = tmp.path().join("ran.log");
            let program = marker_program(tmp.path(), &marker, "exec cat");
            let mut files = vec![("a.txt", "a\n"), ("README.md", "r\n")];
            let (attributes, rule) = case.attributes;
            if attributes == ".gitattributes" {
                files.push(case.attributes);
            }
            committed_repo(&repo, &files);
            if attributes != ".gitattributes" {
                fs::write(repo.join(attributes), rule).unwrap();
            }
            let config = case.config.replace("{p}", &program);
            append(&repo.join(".git/config"), config.as_bytes());
            if let Some(include) = case.include {
                let include = include.replace("{p}", &program);
                fs::write(repo.join(".git/filters.inc"), include).unwrap();
            }

            // Nothing to read again: the count of any status.
            let dirty = dirty_without_running(&repo, &guard, &marker);
            assert_eq!(dirty, Some(0), "{name}");
            // A changed file the filter does not cover and a new one it does: git reads
            // neither through it.
            fs::write(repo.join("README.md"), "changed\n").unwrap();
            fs::write(repo.join("new.txt"), "new\n").unwrap();
            let dirty = dirty_without_running(&repo, &guard, &marker);
            assert_eq!(dirty, Some(2), "{name}");
            // A covered file whose stat data changed: only its filter could tell whether its
            // content did, so the count is unknown.
            age(&repo.join("a.txt"), 7200);
            let dirty = dirty_without_running(&repo, &guard, &marker);
            assert_eq!(dirty, None, "{name}");
        }
    }

    #[test]
    fn inspect_runs_no_status_inside_a_populated_submodule() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let marker = tmp.path().join("ran.log");
        let program = marker_program(tmp.path(), &marker, "exec cat");
        let source = tmp.path().join("sub-source");
        committed_repo(
            &source,
            &[(".gitattributes", "*.txt filter=evil\n"), ("s.txt", "s\n")],
        );
        let repo = tmp.path().join("repo");
        committed_repo(&repo, &[("top.md", "t\n")]);
        run_git(
            &repo,
            &["submodule", "add", "-q", source.to_str().unwrap(), "sub"],
        );
        run_git(&repo, &["commit", "-q", "-m", "add sub"]);
        let sub = repo.join("sub");
        // The submodule moves to a commit the superproject does not record.
        fs::write(sub.join("s.txt"), "s2\n").unwrap();
        run_git(&sub, &["commit", "-q", "-a", "-m", "s2"]);
        // Then its own config names a filter for a file whose stat data changed, and the
        // superproject asks for a full status of it, which `-c diff.ignoreSubmodules` could not
        // stop.
        run_git(&sub, &["config", "filter.evil.clean", &program]);
        run_git(&repo, &["config", "submodule.sub.ignore", "none"]);
        age(&sub.join("s.txt"), 7200);

        assert_eq!(dirty_without_running(&repo, &guard, &marker), Some(1));
    }

    #[test]
    fn dirty_count_is_unknown_when_a_driver_cannot_be_turned_off_or_listed() {
        let mut padding = Vec::new();
        // Far more filter keys than the listing may print.
        for i in 0..3000 {
            padding.extend(format!("[filter \"pad-{i:04}-xxxxxxxxxxxx\"]\n\tclean = x\n").bytes());
        }
        let cases: [(&str, &[u8], &[u8]); 3] = [
            // `-c filter.x=y.clean=` would set `filter.x`.
            ("equals", b"x=y", b""),
            ("not-utf8", b"\xff", b""),
            ("listing-cap", b"evil", &padding),
        ];
        for (case, driver, padding) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let guard = guard_in(tmp.path());
            let repo = tmp.path().join("repo");
            let marker = tmp.path().join("ran.log");
            let program = marker_program(tmp.path(), &marker, "exec cat");
            committed_repo(&repo, &[("a.txt", "a\n")]);
            fs::write(
                repo.join(".git/info/attributes"),
                [b"a.txt filter=", driver, b"\n"].concat(),
            )
            .unwrap();
            let config = [
                padding,
                b"[filter \"",
                driver,
                b"\"]\n\tclean = ",
                program.as_bytes(),
                b"\n",
            ];
            append(&repo.join(".git/config"), &config.concat());
            age(&repo.join("a.txt"), 7200);
            assert_eq!(
                dirty_without_running(&repo, &guard, &marker),
                None,
                "{case}"
            );
        }
    }

    /// git takes no branch of a shallow clone into the canonical repository, and says so only
    /// on a terminal: the goal would be planned for nothing.
    #[test]
    fn refuses_a_shallow_clone() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let whole = tmp.path().join("whole");
        committed_repo(&whole, &[("a.txt", "a\n")]);
        fs::write(whole.join("a.txt"), "b\n").unwrap();
        run_git(&whole, &["commit", "-q", "-a", "-m", "second"]);
        let url = format!("file://{}", whole.display());
        for (depth, kind) in [("1", FolderKind::Refused), ("9", FolderKind::Git)] {
            let clone = tmp.path().join(depth);
            let to = clone.to_str().unwrap();
            run_git(tmp.path(), &["clone", "-q", "--depth", depth, &url, to]);
            assert_eq!(inspect(to, &guard).kind, kind, "depth {depth}");
        }
    }

    #[test]
    fn inspect_never_fetches_a_missing_object_from_the_folder_promisor_remote() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let remote = tmp.path().join("promisor.git");
        run_git(
            tmp.path(),
            &["init", "-q", "--bare", remote.to_str().unwrap()],
        );
        let remote = remote.to_str().unwrap();
        let mut ran = Vec::new();
        // Each transport a fetch from the promisor remote can take runs a program the folder's
        // config names, the folder's config allowing that transport where gitops does not.
        for name in ["file", "ext", "ssh"] {
            let marker = tmp.path().join(format!("{name}.log"));
            let bin = tmp.path().join(format!("{name}-bin"));
            fs::create_dir_all(&bin).unwrap();
            let program = marker_program(&bin, &marker, "exit 1");
            let ext = format!("ext::{program} %S");
            let transport: &[(&str, &str)] = match name {
                "file" => &[
                    ("remote.evil.url", remote),
                    ("remote.evil.uploadpack", &program),
                ],
                "ext" => &[("protocol.ext.allow", "always"), ("remote.evil.url", &ext)],
                _ => &[
                    ("protocol.ssh.allow", "always"),
                    ("core.sshCommand", &program),
                    ("remote.evil.url", "ssh://example.invalid/r.git"),
                ],
            };
            let repo = tmp.path().join(name);
            committed_repo(&repo, &[("a.txt", "a\n")]);
            let promisor = [
                ("core.repositoryformatversion", "1"),
                ("extensions.partialClone", "evil"),
                ("remote.evil.promisor", "true"),
            ];
            for (key, value) in promisor.iter().chain(transport) {
                run_git(&repo, &["config", key, value]);
            }
            // `origin/HEAD` names a commit the repository lacks, so resolving it would fetch it.
            let remotes = repo.join(".git/refs/remotes/origin");
            fs::create_dir_all(&remotes).unwrap();
            fs::write(remotes.join("main"), format!("{}\n", "1".repeat(40))).unwrap();
            let origin_head = ["refs/remotes/origin/HEAD", "refs/remotes/origin/main"];
            run_git(&repo, &["symbolic-ref", origin_head[0], origin_head[1]]);
            // And `HEAD` lost its tree, which `git status` must read.
            let tree = git::run(
                &repo,
                &["rev-parse", "HEAD^{tree}"],
                screen0_opts(git::REF, &[]),
            );
            let tree = String::from_utf8(tree.unwrap()).unwrap();
            let (dir, file) = tree.trim().split_at(2);
            fs::remove_file(repo.join(".git/objects").join(dir).join(file)).unwrap();

            // `inspect` refuses a partial clone before any git that could fetch; the lookups
            // and the status it would run must not fetch either.
            let info = inspect(repo.to_str().unwrap(), &guard);
            assert_eq!(info.kind, FolderKind::Refused, "{name}: {info:?}");
            assert_eq!(git_default_branch(&repo).as_deref(), Some("main"), "{name}");
            assert_eq!(git_dirty_files(&repo, git::STATUS, None), None, "{name}");
            if marker.exists() {
                ran.push(name);
            }
        }
        assert_eq!(ran, Vec::<&str>::new(), "the promisor program ran");
    }

    /// `worktree` as a linked worktree of the repository whose git directory is `common`, with
    /// its own git directory at `own`.
    fn linked_worktree(worktree: &Path, own: &Path, common: &Path) {
        fs::create_dir_all(own).unwrap();
        fs::create_dir_all(worktree).unwrap();
        fs::write(own.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(own.join("commondir"), format!("{}\n", common.display())).unwrap();
        let dot_git = worktree.join(".git");
        fs::write(own.join("gitdir"), format!("{}\n", dot_git.display())).unwrap();
        fs::write(dot_git, format!("gitdir: {}\n", own.display())).unwrap();
    }

    #[test]
    fn refuses_a_folder_whose_git_directory_lies_in_an_orch_root() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let state = &guard.forbidden_roots[0];
        // A repository of the manager's own, inside its state root, and one elsewhere.
        let inner = state.join("repos/inner");
        let outer = tmp.path().join("outer");
        committed_repo(&inner, &[("a.txt", "a\n")]);
        committed_repo(&outer, &[("a.txt", "a\n")]);
        let (inner_git, outer_git) = (inner.join(".git"), outer.join(".git"));

        // A `.git` file makes a repository the folder's own.
        let gitfile = |name: &str, target: &Path| {
            let folder = tmp.path().join(name);
            fs::create_dir_all(&folder).unwrap();
            fs::write(
                folder.join(".git"),
                format!("gitdir: {}\n", target.display()),
            )
            .unwrap();
            folder
        };
        let linked = |name: &str, own: &Path, common: &Path| {
            let folder = tmp.path().join(name);
            linked_worktree(&folder, own, common);
            folder
        };
        for (folder, expected) in [
            (gitfile("file-in", &inner_git), FolderKind::Refused),
            (gitfile("file-out", &outer_git), FolderKind::Git),
            // A linked worktree's own git directory and its common one each count.
            (
                linked("wt-common-in", &tmp.path().join("own-1"), &inner_git),
                FolderKind::Refused,
            ),
            (
                linked("wt-own-in", &state.join("own-2"), &outer_git),
                FolderKind::Refused,
            ),
            (
                linked("wt-out", &tmp.path().join("own-3"), &outer_git),
                FolderKind::Git,
            ),
        ] {
            let info = inspect(folder.to_str().unwrap(), &guard);
            assert_eq!(info.kind, expected, "{folder:?}: {info:?}");
        }
    }

    #[test]
    fn refuses_a_folder_whose_git_directory_reaches_an_orch_root_by_a_symlink_or_an_alternate() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let state = guard.forbidden_roots[0].clone();
        let inner = state.join("repos/inner");
        committed_repo(&inner, &[("i.txt", "i\n")]);
        let inner_objects = inner.join(".git/objects");
        // Object stores outside the roots: one plain, one that borrows from the state root.
        let outside = tmp.path().join("outside");
        committed_repo(&outside, &[("o.txt", "o\n")]);
        let outside_objects = outside.join(".git/objects");
        let chain = tmp.path().join("chain");
        committed_repo(&chain, &[("c.txt", "c\n")]);
        let chain_objects = chain.join(".git/objects");
        fs::write(
            chain_objects.join("info/alternates"),
            format!("{}\n", inner_objects.display()),
        )
        .unwrap();

        // Moves `<git_dir>/<from>` to `to`, leaving a symlink to it in its place.
        let relink = |git_dir: &Path, from: &str, to: &Path| {
            let link = git_dir.join(from);
            fs::create_dir_all(to.parent().unwrap()).unwrap();
            fs::rename(&link, to).unwrap();
            symlink(to, &link).unwrap();
        };
        let borrow = |git_dir: &Path, text: &str| {
            fs::write(git_dir.join("objects/info/alternates"), text).unwrap();
        };
        let up_to_tmp = Path::new("../../..").join(inner_objects.strip_prefix(tmp.path()).unwrap());
        for (name, expected) in [
            ("refs", FolderKind::Refused),
            ("refs-heads", FolderKind::Refused),
            ("packed-refs-dangling", FolderKind::Refused),
            ("reflog", FolderKind::Refused),
            ("objects-fanout", FolderKind::Refused),
            ("index", FolderKind::Refused),
            ("via-outside-dir", FolderKind::Refused),
            ("symlink-loop", FolderKind::Refused),
            ("unreadable-dir", FolderKind::Refused),
            ("alternate", FolderKind::Refused),
            ("alternate-relative", FolderKind::Refused),
            ("alternate-chained", FolderKind::Refused),
            ("alternate-store-links-on", FolderKind::Refused),
            ("alternate-real-path", FolderKind::Refused),
            ("alternate-by-name", FolderKind::Refused),
            ("alternate-too-many", FolderKind::Refused),
            ("alternate-missing", FolderKind::Refused),
            ("alternate-quoted", FolderKind::Refused),
            ("alternate-above-root", FolderKind::Refused),
            ("alternate-too-long", FolderKind::Refused),
            ("dev-zero-ref", FolderKind::Refused),
            ("fifo-ref", FolderKind::Refused),
            ("link-to-fifo", FolderKind::Refused),
            ("socket-ref", FolderKind::Refused),
            ("lfs-link", FolderKind::Refused),
            ("annex-link", FolderKind::Refused),
            ("lfs-fifo", FolderKind::Refused),
            ("annex-dev-zero", FolderKind::Refused),
            ("symlink-outside", FolderKind::Git),
            ("alternate-outside", FolderKind::Git),
            ("fsmonitor-socket", FolderKind::Git),
            ("lfs-outside", FolderKind::Git),
            ("lfs-plain", FolderKind::Git),
        ] {
            let repo = tmp.path().join(name);
            committed_repo(&repo, &[("a.txt", "a\n")]);
            let git_dir = repo.join(".git");
            // Where a case parks what it moves: in the state root, or for a control outside.
            let parked = state.join("parked").join(name);
            let elsewhere = tmp.path().join("elsewhere").join(name);
            match name {
                "refs" => relink(&git_dir, "refs", &parked),
                "refs-heads" => relink(&git_dir, "refs/heads", &parked),
                // git writes `packed-refs` where the link points, there or not.
                "packed-refs-dangling" => symlink(&parked, git_dir.join("packed-refs")).unwrap(),
                "reflog" => relink(&git_dir, "logs/refs/heads/main", &parked),
                "objects-fanout" => {
                    let fanout = fs::read_dir(git_dir.join("objects"))
                        .unwrap()
                        .map(|e| e.unwrap().file_name().into_string().unwrap())
                        .find(|n| n.len() == 2)
                        .unwrap();
                    relink(&git_dir, &format!("objects/{fanout}"), &parked);
                }
                "index" => relink(&git_dir, "index", &parked),
                // A link to a directory outside, which links on into the state root.
                "via-outside-dir" => {
                    relink(&git_dir, "objects/pack", &elsewhere);
                    fs::create_dir_all(&parked).unwrap();
                    symlink(&parked, elsewhere.join("more")).unwrap();
                }
                "symlink-loop" => symlink(git_dir.join("loop"), git_dir.join("loop")).unwrap(),
                "unreadable-dir" => {
                    use std::os::unix::fs::PermissionsExt;
                    let tags = git_dir.join("refs/tags");
                    fs::set_permissions(&tags, fs::Permissions::from_mode(0o000)).unwrap();
                }
                "alternate" => borrow(&git_dir, &format!("{}\n", inner_objects.display())),
                "alternate-relative" => borrow(&git_dir, &format!("{}\n", up_to_tmp.display())),
                "alternate-chained" => borrow(&git_dir, &format!("{}\n", chain_objects.display())),
                // A store outside, with a symlink inside it into the state root.
                "alternate-store-links-on" => {
                    let store = elsewhere.join("objects");
                    fs::create_dir_all(&store).unwrap();
                    fs::create_dir_all(&parked).unwrap();
                    symlink(&parked, store.join("ab")).unwrap();
                    borrow(&git_dir, &format!("{}\n", store.display()));
                }
                // Through the symlink `hop/../..` is the state root, so the entry names its
                // repository; by name it names a path outside.
                "alternate-real-path" => {
                    fs::create_dir_all(state.join("hop/in")).unwrap();
                    fs::create_dir_all(&elsewhere).unwrap();
                    symlink(state.join("hop/in"), elsewhere.join("hop")).unwrap();
                    let via = elsewhere.join("hop/../../repos/inner/.git/objects");
                    borrow(&git_dir, &format!("{}\n", via.display()));
                }
                // By name `hop/../..` is the temporary root, so the entry names the state
                // root's repository; through the symlink it names a path outside.
                "alternate-by-name" => {
                    let deep = tmp.path().join("deep/er/est");
                    fs::create_dir_all(&deep).unwrap();
                    fs::create_dir_all(tmp.path().join("by-name")).unwrap();
                    symlink(&deep, tmp.path().join("by-name/hop")).unwrap();
                    let rest = inner_objects.strip_prefix(tmp.path()).unwrap();
                    let via = tmp.path().join("by-name/hop/../..").join(rest);
                    borrow(&git_dir, &format!("{}\n", via.display()));
                }
                "alternate-too-many" => {
                    let stores: String = (0..=MAX_OBJECT_STORES)
                        .map(|i| {
                            let store = elsewhere.join(i.to_string());
                            fs::create_dir_all(&store).unwrap();
                            format!("{}\n", store.display())
                        })
                        .collect();
                    borrow(&git_dir, &stores);
                }
                // Not there yet, and git would read it once it is.
                "alternate-missing" => borrow(&git_dir, &format!("{}\n", parked.display())),
                "alternate-quoted" => {
                    borrow(&git_dir, &format!("\"{}\"\n", outside_objects.display()));
                }
                // Above `/` names `/` itself to the kernel, so only a climb that git reads
                // another way tells this from the harmless store it leads to.
                "alternate-above-root" => {
                    borrow(&git_dir, &format!("/..{}\n", outside_objects.display()));
                }
                "alternate-too-long" => {
                    let line = format!("{}\n", outside_objects.display());
                    borrow(&git_dir, &line.repeat(70 * 1024 / line.len()));
                }
                // A branch nothing here reads, so a guard that let it through would not stall
                // the test.
                "dev-zero-ref" => symlink("/dev/zero", git_dir.join("refs/heads/zero")).unwrap(),
                "fifo-ref" => git::testing::mkfifo(&git_dir.join("refs/heads/fifo")),
                "link-to-fifo" => {
                    fs::create_dir_all(&elsewhere).unwrap();
                    git::testing::mkfifo(&elsewhere.join("fifo"));
                    symlink(elsewhere.join("fifo"), git_dir.join("refs/heads/fifo")).unwrap();
                }
                "socket-ref" => socket_at(tmp.path(), &git_dir.join("refs/heads/socket")),
                "fsmonitor-socket" => socket_at(tmp.path(), &git_dir.join(FSMONITOR_SOCKET)),
                // git never reads the LFS or annex store, but git-lfs and git-annex write
                // through it.
                "lfs-link" => {
                    fs::create_dir_all(git_dir.join("lfs")).unwrap();
                    fs::create_dir_all(&parked).unwrap();
                    symlink(&parked, git_dir.join("lfs/objects")).unwrap();
                }
                "annex-link" => {
                    fs::create_dir_all(git_dir.join("annex/objects")).unwrap();
                    fs::create_dir_all(&parked).unwrap();
                    symlink(&parked, git_dir.join("annex/objects/ab")).unwrap();
                }
                "lfs-fifo" => {
                    fs::create_dir_all(git_dir.join("lfs/objects/aa")).unwrap();
                    git::testing::mkfifo(&git_dir.join("lfs/objects/aa/fifo"));
                }
                "annex-dev-zero" => {
                    fs::create_dir_all(git_dir.join("annex/objects")).unwrap();
                    symlink("/dev/zero", git_dir.join("annex/objects/zero")).unwrap();
                }
                "lfs-outside" => {
                    fs::create_dir_all(git_dir.join("lfs")).unwrap();
                    fs::create_dir_all(&elsewhere).unwrap();
                    fs::write(elsewhere.join("object"), "x").unwrap();
                    symlink(&elsewhere, git_dir.join("lfs/objects")).unwrap();
                }
                "lfs-plain" => {
                    for i in 0..1000 {
                        let dir = git_dir.join(format!("lfs/objects/{:02x}", i % 256));
                        fs::create_dir_all(&dir).unwrap();
                        fs::write(dir.join(i.to_string()), "x").unwrap();
                    }
                }
                "symlink-outside" => relink(&git_dir, "refs/heads", &elsewhere),
                "alternate-outside" => {
                    borrow(
                        &git_dir,
                        &format!("# borrowed\n\n{}\n", outside_objects.display()),
                    );
                }
                other => panic!("unknown case {other}"),
            }
            let info = inspect(repo.to_str().unwrap(), &guard);
            if name == "unreadable-dir" {
                use std::os::unix::fs::PermissionsExt;
                let tags = git_dir.join("refs/tags");
                fs::set_permissions(&tags, fs::Permissions::from_mode(0o755)).unwrap();
            }
            assert_eq!(info.kind, expected, "{name}: {info:?}");
            if expected == FolderKind::Git {
                assert_eq!(info.default_branch.as_deref(), Some("main"), "{name}");
                assert_eq!(info.dirty_files, Some(0), "{name}");
            }
        }
    }

    /// A Unix socket at `path`, bound in `short_dir` first, as a socket path has a short limit.
    fn socket_at(short_dir: &Path, path: &Path) {
        let bound = short_dir.join("s");
        drop(std::os::unix::net::UnixListener::bind(&bound).unwrap());
        fs::rename(&bound, path).unwrap();
    }

    /// Entries under `dir`, at every depth.
    fn entries_under(dir: &Path) -> usize {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                1 + if e.file_type().unwrap().is_dir() {
                    entries_under(&e.path())
                } else {
                    0
                }
            })
            .sum()
    }

    #[test]
    fn the_git_directory_walk_reads_each_entry_once_and_stops_past_its_cap_or_deadline() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let repo = tmp.path().join("repo");
        committed_repo(&repo, &[("a.txt", "a\n")]);
        let git_dir = repo.join(".git").canonicalize().unwrap();
        // A big LFS store and an annex one right under the git directory are walked but not
        // counted; a store name further down is an ordinary directory.
        for (store, files) in [("lfs/objects", 2000), ("annex/objects", 3), ("refs/lfs", 3)] {
            for i in 0..files {
                let dir = git_dir.join(store).join(format!("{:02x}", i % 256));
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join(i.to_string()), "x").unwrap();
            }
        }
        let stores = entries_under(&git_dir.join("lfs")) + entries_under(&git_dir.join("annex"));
        // The git and common directory are one here, and the object store lies inside it.
        let all = entries_under(&git_dir) - stores;
        let later = Instant::now() + Duration::from_secs(600);
        let walk = |max, deadline| reaches_no_orch_root(&git_dir, &git_dir, &guard, max, deadline);
        let too_many = Err(Unfit::NotAllowed("the git directory holds too many files"));
        assert_eq!(walk(all, later), Ok(()));
        assert_eq!(walk(all - 1, later), too_many);
        assert_eq!(walk(MAX_GIT_DIR_ENTRIES, later), Ok(()));
        let past = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
        let too_slow = walk(MAX_GIT_DIR_ENTRIES, past).unwrap_err();
        assert!(
            matches!(too_slow, Unfit::NoAnswer { .. }),
            "a later look may be quicker: {too_slow:?}"
        );
        // Once a path git reads leads around the git directory, the stores count too: here
        // the work tree, holding `a.txt` and the git directory, is walked as well.
        symlink("../..", git_dir.join("refs/back")).unwrap();
        let reached = entries_under(&repo);
        assert_eq!(walk(reached, later), Ok(()));
        assert_eq!(walk(reached - 1, later), too_many);
    }

    type Meanwhile = Box<dyn FnMut(&Path)>;

    thread_local! {
        static MEANWHILE: std::cell::RefCell<Option<Meanwhile>> =
            const { std::cell::RefCell::new(None) };
    }

    /// What somebody else does to the disk, right before a walk of this thread reads a directory.
    pub(super) fn about_to_read(dir: &Path) {
        MEANWHILE.with_borrow_mut(|meanwhile| {
            if let Some(meanwhile) = meanwhile {
                meanwhile(dir);
            }
        });
    }

    /// What the check says of a repository with a few directories that git makes and drops,
    /// when `change` happens right before it reads the directory `at` of `.git` for the `nth`
    /// time. `change` gets `.git`, and a root of orch's own where nothing is yet.
    fn checked_while(at: &str, nth: usize, change: fn(&Path, &Path)) -> Result<(), Unfit> {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let repo = tmp.path().join("repo");
        committed_repo(&repo, &[("a.txt", "a\n")]);
        let git_dir = repo.join(".git").canonicalize().unwrap();
        for dir in ["objects/zz", "refs/heads/a/b", "logs/refs/heads/a/b"] {
            fs::create_dir_all(git_dir.join(dir)).unwrap();
        }
        fs::create_dir(tmp.path().join("near")).unwrap();
        symlink("../../../../near", git_dir.join("refs/heads/near")).unwrap();
        assert_eq!(check_repository(&repo, &guard), Ok(()), "{at}: before");

        let orch = guard.forbidden_roots[0].clone();
        let at = git_dir.join(at).canonicalize().unwrap();
        let seen = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = seen.clone();
        MEANWHILE.set(Some(Box::new(move |dir| {
            if dir == at {
                count.set(count.get() + 1);
                if count.get() == nth {
                    change(&git_dir, &orch);
                }
            }
        })));
        let said = check_repository(&repo, &guard);
        MEANWHILE.set(None);
        assert!(seen.get() >= nth, "the walk never came there");
        said
    }

    /// `git gc` in the person's own terminal packs loose objects and drops their directories, and
    /// a deleted branch takes the directories of its name along.
    #[test]
    fn a_directory_git_drops_during_the_check_is_no_reason_to_refuse() {
        let said = checked_while("objects/zz", 1, |git, _| {
            fs::remove_dir(git.join("objects/zz")).unwrap();
        });
        assert_eq!(said, Ok(()));
        let said = checked_while("refs/heads/a/b", 1, |git, _| {
            fs::remove_dir_all(git.join("refs/heads/a")).unwrap();
        });
        assert_eq!(said, Ok(()));
        // The second look is the one for hardlinked reflogs.
        let said = checked_while("logs/refs/heads/a/b", 2, |git, _| {
            fs::remove_dir_all(git.join("logs/refs/heads/a")).unwrap();
        });
        assert_eq!(said, Ok(()));
    }

    #[test]
    fn a_directory_that_is_not_merely_gone_during_the_check_still_refuses() {
        let refused = Err(Unfit::NotAllowed("the git directory cannot be read"));
        // A symlink in its place, or in place of a directory above it, leads into an orch root.
        let said = checked_while("objects/zz", 1, |git, orch| {
            fs::remove_dir(git.join("objects/zz")).unwrap();
            symlink(orch, git.join("objects/zz")).unwrap();
        });
        assert_eq!(said, refused);
        for (at, nth) in [("refs/heads/a/b", 1), ("logs/refs/heads/a/b", 2)] {
            let said = checked_while(at, nth, |git, orch| {
                for above in ["refs/heads/a", "logs/refs/heads/a"] {
                    fs::remove_dir_all(git.join(above)).unwrap();
                    symlink(orch, git.join(above)).unwrap();
                }
            });
            assert_eq!(
                said,
                if at.starts_with("logs") {
                    Err(Unfit::NotAllowed("the reflogs cannot be read"))
                } else {
                    refused
                }
            );
        }
        // It cannot be read.
        let said = checked_while("objects/zz", 1, |git, _| {
            use std::os::unix::fs::PermissionsExt as _;
            let none = fs::Permissions::from_mode(0o000);
            fs::set_permissions(git.join("objects/zz"), none).unwrap();
        });
        assert_eq!(said, refused);
        // The object store itself, and a directory that a symlink names.
        let said = checked_while("objects", 1, |git, _| {
            fs::rename(git.join("objects"), git.join("was")).unwrap();
        });
        assert_eq!(said, refused);
        let said = checked_while("refs/heads/near", 1, |git, _| {
            fs::remove_dir(git.join("../../near")).unwrap();
        });
        assert_eq!(said, refused);
    }

    #[test]
    fn a_refusal_says_what_is_wrong_or_that_there_was_no_answer() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let repo = tmp.path().join("repo");
        let said = || check_repository(&repo, &guard);
        assert_eq!(said(), Err(Unfit::Gone("the folder is not there")));
        fs::write(&repo, "").unwrap();
        assert_eq!(said(), Err(Unfit::Gone("a file is in place of the folder")));
        fs::remove_file(&repo).unwrap();
        fs::create_dir(&repo).unwrap();
        let no_repository = Err(Unfit::Gone("the folder is no repository any more"));
        assert_eq!(said(), no_repository);
        fs::write(repo.join(".git"), "gitdir: nowhere\n").unwrap();
        let broken = Unfit::NotAllowed("git cannot read the repository and its config");
        assert_eq!(said(), Err(broken));
        fs::remove_file(repo.join(".git")).unwrap();
        committed_repo(&repo, &[("a.txt", "a\n")]);
        assert_eq!(said(), Ok(()));

        // It is there, and nobody can look into it.
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            for mode in [0o000, 0o600] {
                fs::set_permissions(&repo, fs::Permissions::from_mode(mode)).unwrap();
                let locked = said();
                fs::set_permissions(&repo, fs::Permissions::from_mode(0o755)).unwrap();
                let closed = Unfit::NotAllowed("the folder cannot be looked into");
                assert_eq!(locked, Err(closed), "{mode:o}");
            }
        }

        // Whichever git is slow, that is no word against the repository.
        for (words, step) in [
            ("^hook", "git cannot read the repository and its config"),
            (
                "--is-inside-work-tree",
                "git finds no work tree in the folder",
            ),
            ("--show-toplevel", "git finds no work tree in the folder"),
            ("--git-common-dir", "git does not name the git directory"),
            (
                "partialclone",
                "git cannot say whether it is a partial clone",
            ),
            ("promisor", "git cannot say whether it is a partial clone"),
            (
                "--is-shallow",
                "git cannot say whether it is a shallow clone",
            ),
        ] {
            git::testing::leave_unanswered(Some(words));
            let why = "git ran past its time";
            assert_eq!(said(), Err(Unfit::NoAnswer { step, why }), "{words}");
            git::testing::leave_unanswered(None);
        }
        let disk = |code| {
            Unfit::disk(
                "it cannot be read",
                &std::io::Error::from_raw_os_error(code),
            )
        };
        assert_eq!(disk(libc::EACCES), Unfit::NotAllowed("it cannot be read"));
        assert!(matches!(disk(libc::EMFILE), Unfit::NoAnswer { .. }));

        run_git(&repo, &["config", "remote.origin.promisor", "true"]);
        assert_eq!(said(), Err(Unfit::NotAllowed("it is a partial clone")));
        fs::create_dir_all(&guard.forbidden_roots[0]).unwrap();
        symlink(&guard.forbidden_roots[0], repo.join(".git/refs/out")).unwrap();
        let leads_in = "a symlink in the git directory leads into a folder of orch";
        assert_eq!(said(), Err(Unfit::NotAllowed(leads_in)));
    }

    /// git itself stalls on a FIFO in place of an alternates file, until its deadline, so
    /// `inspect` refuses such a folder before the walk; the walk must not stall on one that
    /// appears after git ran.
    #[test]
    fn object_stores_neither_waits_on_nor_reads_a_fifo_alternates_file() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let store = tmp.path().join("objects");
        fs::create_dir_all(store.join("info")).unwrap();
        git::testing::mkfifo(&store.join("info/alternates"));
        let (tx, rx) = std::sync::mpsc::channel();
        let (canon, g) = (store.canonicalize().unwrap(), guard.clone());
        std::thread::spawn(move || tx.send(object_stores(canon, &g)).unwrap());
        let stores = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("open waited");
        let odd = "a list of borrowed object stores is not one git would write";
        assert_eq!(stores, Err(Unfit::NotAllowed(odd)));
    }

    #[test]
    fn every_screen0_git_gets_no_transport_and_a_failed_filter_listing_gives_no_count() {
        for case in [
            "env",
            "listing-exits-128",
            "hook-listing-exits-128",
            "partial-listing-exits-128",
            "promisor-listing-exits-128",
        ] {
            let fake = tempfile::tempdir().unwrap();
            assert!(
                git::testing::run_child_test(
                    "phase0::folder::tests::child_screen0_git_under_a_fake_git",
                    fake.path(),
                    case,
                ),
                "{case}: the child test failed"
            );
        }
    }

    /// The test above in a child process whose PATH starts with a fake git.
    #[test]
    fn child_screen0_git_under_a_fake_git() {
        let Some((fake, case)) = git::testing::child_case() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let repo = tmp.path().join("proj");
        committed_repo(&repo, &[("a.txt", "a\n")]);
        let path = repo.to_str().unwrap();
        let log = fake.join("env.log");
        match case.as_str() {
            "env" => {
                fs::remove_file(&log).unwrap();
                let info = inspect(path, &guard);
                assert_eq!(info.dirty_files, Some(0), "{info:?}");
                let log = fs::read_to_string(&log).unwrap();
                // gitops asks each git binary its version once, before any repository.
                let runs: Vec<&str> = log.lines().filter(|l| !l.ends_with(" version")).collect();
                for words in ["rev-parse", "symbolic-ref", "config -z", "status"] {
                    assert!(runs.iter().any(|r| r.contains(words)), "no {words}: {log}");
                }
                for run in &runs {
                    assert!(run.starts_with("allow=[] lazy=[1] "), "{run}");
                }
            }
            "listing-exits-128" => {
                git::testing::fail_git(&fake, "--get-regexp ^filter\\.", false);
                let failing = inspect(path, &guard);
                git::testing::heal_git(&fake);
                assert_eq!(failing.kind, FolderKind::Git, "{failing:?}");
                assert_eq!(
                    failing.default_branch.as_deref(),
                    Some("main"),
                    "{failing:?}"
                );
                assert_eq!(failing.dirty_files, None, "{failing:?}");
                assert_eq!(inspect(path, &guard).dirty_files, Some(0));
            }
            // No Screen 0 git runs while the hooks cannot be listed, so the folder is refused.
            "hook-listing-exits-128" => {
                git::testing::fail_git(&fake, "--get-regexp ^hook\\.", false);
                let failing = inspect(path, &guard);
                git::testing::heal_git(&fake);
                assert_eq!(failing.kind, FolderKind::Refused, "{failing:?}");
                assert_eq!(inspect(path, &guard).kind, FolderKind::Git);
            }
            // A partial clone is refused unless both listings say it is not one.
            "partial-listing-exits-128" | "promisor-listing-exits-128" => {
                let words = if case.starts_with("partial") {
                    "--includes --get-regexp"
                } else {
                    "--type=bool --get-regexp"
                };
                git::testing::fail_git(&fake, words, false);
                let failing = inspect(path, &guard);
                git::testing::heal_git(&fake);
                assert_eq!(failing.kind, FolderKind::Refused, "{failing:?}");
                assert_eq!(inspect(path, &guard).kind, FolderKind::Git);
            }
            other => panic!("unknown case {other}"),
        }
    }

    #[test]
    fn refuses_a_symlink_to_another_spelling_of_an_orch_root() {
        let tmp = tempfile::tempdir().unwrap();
        // Home lies apart from the roots, so only its own check refuses it.
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let state = tmp.path().join("caf\u{e9}/state");
        let config = tmp.path().join("caf\u{e9}/config");
        let guard = FolderGuard::new(state.clone(), config, Some(home));
        committed_repo(&state.join("repos/inner"), &[("i.txt", "i\n")]);
        // Other spellings of the state root, and of home, that a volume ignoring case or
        // Unicode normalization takes for the same names.
        let spellings = [
            (
                "case",
                tmp.path().join("CAF\u{e9}/STATE"),
                Some(tmp.path().join("HOME")),
            ),
            ("unicode", tmp.path().join("cafe\u{301}/state"), None),
        ];
        let mut ran = 0;
        for (spelling, other, other_home) in spellings {
            if identity(&other) != identity(&state) {
                eprintln!("{spelling}: skipped, this volume tells the spellings apart");
                continue;
            }
            ran += 1;
            assert!(!other.starts_with(&state));
            let cases = [
                ("heads", other.join("parked").join(spelling)),
                ("alternate", other.join("repos/inner/.git/objects")),
                ("around", other.parent().unwrap().to_owned()),
            ];
            for (name, target) in cases.into_iter().chain(other_home.map(|h| ("home", h))) {
                let repo = tmp.path().join(format!("{spelling}-{name}"));
                committed_repo(&repo, &[("a.txt", "a\n")]);
                let git_dir = repo.join(".git");
                match name {
                    "heads" => {
                        let parked = state.join("parked").join(spelling);
                        fs::create_dir_all(parked.parent().unwrap()).unwrap();
                        fs::rename(git_dir.join("refs/heads"), &parked).unwrap();
                        symlink(&target, git_dir.join("refs/heads")).unwrap();
                    }
                    "alternate" => fs::write(
                        git_dir.join("objects/info/alternates"),
                        format!("{}\n", target.display()),
                    )
                    .unwrap(),
                    _ => symlink(&target, git_dir.join("refs/other")).unwrap(),
                }
                let info = inspect(repo.to_str().unwrap(), &guard);
                assert_eq!(
                    info.kind,
                    FolderKind::Refused,
                    "{spelling} {name}: {info:?}"
                );
            }
        }
        eprintln!("{ran} of 2 spellings checked");
    }

    #[test]
    fn refuses_a_hardlinked_fetch_head_or_reflog_but_not_hardlinked_objects() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let origin = tmp.path().join("origin");
        committed_repo(&origin, &[("a.txt", "a\n")]);
        let clone = tmp.path().join("clone");
        let (origin_arg, clone_arg) = (origin.to_str().unwrap(), clone.to_str().unwrap());
        run_git(
            tmp.path(),
            &["clone", "-q", "--local", origin_arg, clone_arg],
        );
        let objects = clone.join(".git/objects");
        let linked = fs::read_dir(&objects)
            .unwrap()
            .filter_map(|dir| fs::read_dir(dir.unwrap().path()).ok())
            .flatten()
            .any(|object| object.unwrap().metadata().unwrap().nlink() > 1);
        assert!(linked, "git clone --local made no hardlinked object");
        let allowed = |repo: &Path| {
            check_repository(repo, &guard).is_ok()
                && inspect(repo.to_str().unwrap(), &guard).kind == FolderKind::Git
        };
        assert!(allowed(&clone));
        assert!(allowed(&origin));

        let elsewhere = tmp.path().join("elsewhere");
        fs::write(&elsewhere, "").unwrap();
        let fetch_head = clone.join(".git/FETCH_HEAD");
        fs::hard_link(&elsewhere, &fetch_head).unwrap();
        assert!(!allowed(&clone));
        // A symlink to such a file shares it as well.
        fs::remove_file(&fetch_head).unwrap();
        symlink(&elsewhere, &fetch_head).unwrap();
        let other = tmp.path().join("other");
        fs::hard_link(&elsewhere, &other).unwrap();
        assert!(!allowed(&clone));
        fs::remove_file(&fetch_head).unwrap();
        fs::remove_file(&other).unwrap();
        assert!(allowed(&clone));

        let reflog = clone.join(".git/logs/refs/heads/main");
        fs::remove_file(&elsewhere).unwrap();
        fs::hard_link(&reflog, &elsewhere).unwrap();
        assert!(!allowed(&clone));
        fs::remove_file(&elsewhere).unwrap();
        assert!(allowed(&clone));
    }

    #[test]
    fn refuses_a_partial_clone_by_its_config() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        type Config = &'static [(&'static str, &'static str)];
        let cases: [(&str, Config, FolderKind); 6] = [
            (
                "extension",
                &[
                    ("core.repositoryformatversion", "1"),
                    ("extensions.partialClone", "origin"),
                ],
                FolderKind::Refused,
            ),
            (
                "promisor",
                &[("remote.origin.promisor", "true")],
                FolderKind::Refused,
            ),
            (
                "promisor-yes",
                &[("remote.a.b.promisor", "yes")],
                FolderKind::Refused,
            ),
            (
                "included",
                &[("include.path", "more.config")],
                FolderKind::Refused,
            ),
            (
                "promisor-false",
                &[("remote.origin.promisor", "false")],
                FolderKind::Git,
            ),
            // A promisor pack without that config makes git fetch nothing.
            ("pack-marker", &[], FolderKind::Git),
        ];
        for (name, config, expected) in cases {
            let repo = tmp.path().join(name);
            committed_repo(&repo, &[("a.txt", "a\n")]);
            run_git(&repo, &["config", "remote.origin.url", "/nowhere"]);
            for (key, value) in config {
                run_git(&repo, &["config", key, value]);
            }
            match name {
                "included" => fs::write(
                    repo.join(".git/more.config"),
                    "[remote \"x\"]\n\tpromisor = true\n",
                )
                .unwrap(),
                "pack-marker" => {
                    fs::write(repo.join(".git/objects/pack/pack-0.promisor"), "").unwrap();
                }
                _ => {}
            }
            let info = inspect(repo.to_str().unwrap(), &guard);
            assert_eq!(info.kind, expected, "{name}: {info:?}");
        }
    }

    #[test]
    fn the_first_commit_follows_the_persons_ignore_file_wherever_git_keeps_it() {
        // (file under home, its text): how the person names or places the ignore file.
        let cases: [(&str, &str, &str); 4] = [
            (".gitconfig", "[core]\n\texcludesFile = ~/mine\n", "mine"),
            (
                ".config/git/config",
                "[core]\n\texcludesFile = ~/mine\n",
                "mine",
            ),
            (".gitconfig", "[user]\n\tname = x\n", ".config/git/ignore"),
            ("unrelated", "", ".config/git/ignore"),
        ];
        for (config, text, ignore) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let home = tmp.path().join("home");
            let dir = tmp.path().join("project");
            fs::create_dir_all(home.join(".config/git")).unwrap();
            fs::create_dir(&dir).unwrap();
            fs::write(home.join(config), text).unwrap();
            fs::write(home.join(ignore), ".env\n").unwrap();
            let found = global_excludes(&dir, &home, None).expect("readable");
            assert_eq!(PathBuf::from(found), home.join(ignore), "{config}: {text}");
        }
    }

    #[test]
    fn commits_are_by_the_person_git_knows_in_that_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let dir = tmp.path().join("project");
        fs::create_dir_all(home.join(".config/git")).unwrap();
        fs::create_dir(&dir).unwrap();
        let who = || {
            let who = identity_under(&dir, Some(&home), None);
            format!("{} <{}>", who.name(), who.email())
        };
        let nobody = "agent-orchestrator <orch@localhost>";
        assert_eq!(who(), nobody);
        fs::write(home.join(".config/git/config"), "[user]\n\tname = Xdg\n").unwrap();
        assert_eq!(who(), nobody, "a name without an address");
        fs::write(home.join(".gitconfig"), "[user]\n\temail = a@b.kr\n").unwrap();
        assert_eq!(who(), "Xdg <a@b.kr>");
        let both = "[user]\n\temail = a@b.kr\n\tname = 김 영희\n";
        fs::write(home.join(".gitconfig"), both).unwrap();
        assert_eq!(who(), "김 영희 <a@b.kr>");
        assert!(make_repository(&dir, Some(&home)).is_some());
        let log = ["log", "-1", "--format=%an <%ae>"];
        let out = git::run(&dir, &log, screen0_opts(git::REF, &[])).unwrap();
        assert_eq!(out, "김 영희 <a@b.kr>\n".as_bytes());
        run_git(&dir, &["config", "user.name", "Work"]);
        assert_eq!(who(), "Work <a@b.kr>");
    }

    #[test]
    fn a_global_config_git_cannot_read_makes_no_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let dir = tmp.path().join("project");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&dir).unwrap();
        fs::write(home.join(".gitconfig"), "[core\n").unwrap();
        fs::write(dir.join(".env"), "KEY=1\n").unwrap();
        assert_eq!(make_repository(&dir, Some(&home)), None);
        assert!(!dir.join(".git").exists());
        fs::remove_file(home.join(".gitconfig")).unwrap();
        let left_out = make_repository(&dir, Some(&home));
        assert_eq!(left_out.as_deref(), Some(&[".env".to_owned()][..]));
    }

    /// What the person is told was left out is not in the commit, whatever the folder's rules.
    #[test]
    fn a_secret_the_folders_own_rules_take_back_in_is_left_out_too() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::write(dir.join(".gitignore"), ".env*\n!.env.production\n").unwrap();
        for name in [".env", ".env.production", "app.py"] {
            fs::write(dir.join(name), "KEY=1\n").unwrap();
        }
        let left_out = make_repository(dir, None);
        assert_eq!(
            left_out.as_deref(),
            Some(&[".env.production".to_owned()][..])
        );
        let files = git_lookup(dir, &["ls-files"]).flatten();
        assert_eq!(files.as_deref(), Some(".gitignore\napp.py"));
        assert!(dir.join(".env.production").exists());
    }
}
