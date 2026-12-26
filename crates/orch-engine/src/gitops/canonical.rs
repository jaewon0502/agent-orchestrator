//! `Canonical` of `src/orch/gitops.py` (DESIGN §2.1): plumbing on the one bare repository
//! the manager owns. Objects and refs (with compare-and-swap), trees written through a
//! temporary index, diffs, merges without a work tree, bundles, the source fetch and the
//! integrity fingerprint. Collecting a work tree and writing one out come later.
//!
//! Tree paths are bytes ([`OsString`]); globs see them as text, one character for each
//! byte that is not UTF-8, as the reference's `os.fsdecode` does.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::{self, BufRead, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::blobhash::{ObjectFormat, blob_id};
use super::check::{
    BadArg, CommitIdentity, FIXED_DATE, IMPORT_PREFIX, MANAGED_REF_NAMESPACES, SOURCE_PREFIX,
    WIP_PREFIX, check_attempt_id, check_oid, check_ref, check_rev,
};
use super::lock::{LockError, RepoLock, repo_lock};
use super::runner::{Git, GitError, GitNote, GitResult, Run, SLOW_TIMEOUT, absolute};
use super::stream::{GitPipe, Stream};
use super::worktree::{CollectError, SnapshotError};
use super::{BadGlob, SYMLINK_MODE, matches_any};
use crate::hex::encode as hex;
use crate::pystr::{py_repr, py_split};

mod collect;

pub use collect::{CollectOpts, PathFilter};

/// Bytes of a blob [`Canonical::blob_text`] reads unless told otherwise.
pub const DEFAULT_TEXT_LIMIT: u64 = 256 * 1024;
/// How far back [`Canonical::reclaim`] spares unreachable objects unless told otherwise.
pub const DEFAULT_RECLAIM_EXPIRE: &str = "1.hour.ago";
/// Name prefix of the temporary index directories next to the repository.
pub const TEMP_INDEX_PREFIX: &str = "orch-idx-";

/// Files of the repository whose change could make git run or read something foreign.
pub const INTEGRITY_FILES: &[&str] = &[
    "config",
    "config.worktree",
    "HEAD",
    "commondir",
    "info/attributes",
    "info/exclude",
    "info/grafts",
    "objects/info/alternates",
    "objects/info/http-alternates",
];
/// Directories of the repository fingerprinted file by file.
pub const INTEGRITY_DIRS: &[&str] = &["hooks", "worktrees"];
/// Where git keeps packed refs, ref tables and object lists: (path, a directory). The
/// integrity check catches writes to the repository that did not come from the manager
/// (§7.1), but git rewrites these itself as refs move and `repack` runs
/// `update-server-info`, so their content is not held to the baseline; only what they are
/// is checked, baseline or not. git writes regular files there and nothing else: a link
/// would make it read refs or a commit graph from outside the repository, a FIFO would
/// stall it. Not in the reference.
const GIT_WRITTEN: &[(&str, bool)] = &[
    ("packed-refs", false),
    ("info/refs", false),
    ("objects/info", true),
    ("reftable", true),
];
/// Bytes of one file the fingerprint reads. A larger one fails the check (closed) instead
/// of holding the manager on a huge read; repository files the check covers are small.
const FINGERPRINT_MAX_BYTES: u64 = 16 << 20;

static TEMP_INDEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\Aorch-idx-([1-9][0-9]{0,8})-([0-9a-f]{8})-[^/]*\z").expect("static regex")
});
static EXPIRE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[0-9A-Za-z.:_-]+\z").expect("static regex"));

/// Tells this process from an earlier one that had the same pid.
static PROCESS_TOKEN: LazyLock<String> = LazyLock::new(|| {
    let mut buf = [0u8; 4];
    let read = fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut buf));
    if read.is_err() {
        let seed = format!(
            "{}:{:?}:{:p}",
            std::process::id(),
            std::time::SystemTime::now(),
            &raw const buf
        );
        buf.copy_from_slice(&Sha256::digest(seed.as_bytes())[..4]);
    }
    hex(&buf)
});

/// One leaf of a tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEntry {
    /// `100644`, `100755`, `120000` or `160000`.
    pub mode: String,
    /// `blob`, or `commit` for a gitlink.
    pub kind: String,
    pub oid: String,
}

/// One path of `diff-tree --raw --no-renames`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub path: OsString,
    /// `A`, `M`, `D` or `T` (type change).
    pub status: String,
    /// `000000` when added.
    pub old_mode: String,
    /// `000000` when deleted.
    pub new_mode: String,
    pub old_blob: Option<String>,
    pub new_blob: Option<String>,
    /// The new side is a symlink (for a deletion: the old side was).
    pub is_symlink: bool,
}

/// Added and deleted lines of one path; `None` for a binary file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NumStat {
    pub path: OsString,
    pub added: Option<u64>,
    pub deleted: Option<u64>,
}

/// `tree` is `None` when there are conflicts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeResult {
    pub tree: Option<String>,
    pub conflicts: Vec<OsString>,
}

/// The start of a blob as text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobText {
    /// UTF-8, undecodable bytes replaced.
    pub text: String,
    pub truncated: bool,
    /// A NUL byte in the first 8000 bytes, as git decides.
    pub binary: bool,
    pub size: u64,
}

/// A value the reference refuses with `ValueError` before git runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Invalid {
    /// `reclaim`'s expiry is not a plain git date word.
    BadExpire(String),
    NotADirectory(PathBuf),
    /// Nothing at the path (or it cannot be looked at).
    NotAFile(PathBuf),
    NotARegularFile(PathBuf),
    /// A bundle ref would land outside [`IMPORT_PREFIX`].
    OutsideImport(String),
    NoRefsToFetch,
    /// The canonical repository and the source would be inside one another.
    NestedRepository,
    ParentMissing(PathBuf),
    /// A git tree path under acceptance checks is not valid UTF-8 and cannot be keyed unambiguously.
    NonUtf8Path(OsString),
}

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadExpire(e) => write!(f, "bad expire value: {}", py_repr(e)),
            Self::NotADirectory(p) => write!(f, "not a directory: {}", p.display()),
            Self::NotAFile(p) => write!(f, "not a file: {}", p.display()),
            Self::NotARegularFile(p) => write!(f, "not a regular file: {}", p.display()),
            Self::OutsideImport(r) => {
                write!(f, "bundle refs may only land under {IMPORT_PREFIX}: {r}")
            }
            Self::NoRefsToFetch => f.write_str("no refs to fetch"),
            Self::NestedRepository => {
                f.write_str("canonical repository must be outside the source repository")
            }
            Self::ParentMissing(p) => write!(f, "parent directory missing: {}", p.display()),
            Self::NonUtf8Path(p) => write!(f, "non-UTF-8 path: {}", glob_text(p)),
        }
    }
}

/// Why a [`Canonical`] operation failed.
#[derive(Debug)]
pub enum CanonicalError {
    /// A value that must not reach git as an argument.
    Arg(BadArg),
    Glob(BadGlob),
    Invalid(Invalid),
    Git(GitError),
    /// The file system refused (a temporary directory, a fingerprint read).
    Io(io::Error),
    /// A work tree cannot be collected.
    Collect(CollectError),
    /// A tree or archive cannot be written safely, or does not match its tree.
    Snapshot(SnapshotError),
}

impl fmt::Display for CanonicalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Arg(e) => e.fmt(f),
            Self::Glob(e) => e.fmt(f),
            Self::Invalid(e) => e.fmt(f),
            Self::Git(e) => e.fmt(f),
            Self::Io(e) => e.fmt(f),
            Self::Collect(e) => e.fmt(f),
            Self::Snapshot(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for CanonicalError {}

impl From<BadArg> for CanonicalError {
    fn from(e: BadArg) -> Self {
        Self::Arg(e)
    }
}

impl From<BadGlob> for CanonicalError {
    fn from(e: BadGlob) -> Self {
        Self::Glob(e)
    }
}

impl From<Invalid> for CanonicalError {
    fn from(e: Invalid) -> Self {
        Self::Invalid(e)
    }
}

impl From<GitError> for CanonicalError {
    fn from(e: GitError) -> Self {
        Self::Git(e)
    }
}

impl From<CollectError> for CanonicalError {
    fn from(e: CollectError) -> Self {
        Self::Collect(e)
    }
}

impl From<SnapshotError> for CanonicalError {
    fn from(e: SnapshotError) -> Self {
        Self::Snapshot(e)
    }
}

impl From<io::Error> for CanonicalError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

type Result<T, E = CanonicalError> = std::result::Result<T, E>;

/// A path as the globs see it: UTF-8 kept, each other byte one replacement character.
#[must_use]
pub fn glob_text(path: &OsStr) -> Cow<'_, str> {
    let bytes = path.as_bytes();
    if let Ok(s) = std::str::from_utf8(bytes) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        for _ in chunk.invalid() {
            out.push(char::REPLACEMENT_CHARACTER);
        }
    }
    Cow::Owned(out)
}

fn path_matches_any<S: AsRef<str>>(path: &OsStr, globs: &[S]) -> Result<bool> {
    Ok(matches_any(&glob_text(path), globs)?)
}

fn git_note(argv: &[&str], stderr: &[u8], note: String) -> GitError {
    GitError::new(
        argv.iter().map(OsString::from).collect(),
        0,
        stderr,
        Some(GitNote::Other(note)),
    )
}

fn result_note(res: &GitResult, returncode: i32, note: String) -> GitError {
    GitError::new(
        res.argv.clone(),
        returncode,
        &res.stderr,
        Some(GitNote::Other(note)),
    )
}

fn ascii_line(out: &[u8]) -> String {
    String::from_utf8_lossy(out.trim_ascii()).into_owned()
}

/// Interactive `cat-file --batch` (one process).
struct CatFile<'p> {
    pipe: &'p mut GitPipe,
}

impl CatFile<'_> {
    fn ask(&mut self, oid: &str) -> Result<Option<(String, u64)>> {
        check_oid(oid)?;
        let stdin = self.pipe.stdin()?;
        stdin.write_all(oid.as_bytes())?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
        let mut line = Vec::new();
        self.pipe.stdout().read_until(b'\n', &mut line)?;
        if !line.ends_with(b"\n") {
            return Err(self.pipe.error(b"", "cat-file ended early").into());
        }
        let parts: Vec<&[u8]> = line
            .split(u8::is_ascii_whitespace)
            .filter(|p| !p.is_empty())
            .collect();
        if parts.len() == 2 && parts[1] == b"missing" {
            return Ok(None);
        }
        let size = parts
            .get(2)
            .and_then(|s| std::str::from_utf8(s).ok())
            .and_then(|s| s.parse::<u64>().ok());
        match (parts.len(), size) {
            (3, Some(size)) => Ok(Some((String::from_utf8_lossy(parts[1]).into_owned(), size))),
            _ => Err(self.pipe.error(&line, "unexpected cat-file output").into()),
        }
    }

    fn exists(&mut self, oid: &str) -> Result<bool> {
        Ok(self.ask(oid)?.is_some())
    }

    fn read(&mut self, oid: &str) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.chunks(oid, |c| {
            out.extend_from_slice(c);
            Ok(())
        })?;
        Ok(out)
    }

    /// Feeds the object's content to `sink` in pieces of at most 1 MiB.
    fn chunks(&mut self, oid: &str, mut sink: impl FnMut(&[u8]) -> io::Result<()>) -> Result<()> {
        let Some((_, mut left)) = self.ask(oid)? else {
            return Err(self
                .pipe
                .error(b"", &format!("object missing: {oid}"))
                .into());
        };
        let mut buf = vec![0u8; 1 << 20];
        while left > 0 {
            let want = usize::try_from(left.min(1 << 20)).unwrap_or(1 << 20);
            let n = self.pipe.stdout().read(&mut buf[..want])?;
            if n == 0 {
                return Err(self.pipe.error(b"", "cat-file ended early").into());
            }
            left -= n as u64;
            sink(&buf[..n])?;
        }
        let mut nl = [0u8; 1];
        let n = self.pipe.stdout().read(&mut nl)?;
        if n != 1 || nl[0] != b'\n' {
            return Err(self.pipe.error(b"", "cat-file framing error").into());
        }
        Ok(())
    }
}

/// Plumbing on one manager-owned bare repository (§2.1).
#[derive(Debug)]
pub struct Canonical {
    pub git: Git,
    pub path: PathBuf,
    format: OnceLock<ObjectFormat>,
    memo: Mutex<Memo>,
}

/// Answers that a full object id fixes for good: the tree a commit or tree names, and a
/// tree's recursive listing. Only successes are kept, keyed by the full id given, and
/// [`Canonical::reclaim`] forgets them all, since it is the one place objects go away.
/// The Python reference runs git for each call; this only removes repeated runs.
#[derive(Debug, Default)]
struct Memo {
    trees: HashMap<String, String>,
    listings: HashMap<String, BTreeMap<OsString, TreeEntry>>,
}

const MEMO_TREES: usize = 4096;
const MEMO_LISTINGS: usize = 16;

impl Canonical {
    #[must_use]
    pub fn new(git: Git, path: &Path) -> Self {
        Self {
            git,
            path: absolute(path),
            format: OnceLock::new(),
            memo: Mutex::default(),
        }
    }

    fn memo(&self) -> std::sync::MutexGuard<'_, Memo> {
        self.memo.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// git with `--git-dir` set to this repository.
    ///
    /// # Errors
    /// As [`Git::run`].
    pub fn run<S: AsRef<OsStr>>(&self, args: &[S], opts: Run<'_>) -> Result<GitResult, GitError> {
        self.git.run(
            args,
            &Run {
                git_dir: Some(&self.path),
                ..opts
            },
        )
    }

    /// The repository lock (see [`repo_lock`]).
    ///
    /// # Errors
    /// As [`repo_lock`].
    pub fn lock(&self, timeout: Duration) -> Result<RepoLock, LockError> {
        repo_lock(&self.path, timeout)
    }

    /// The object format, asked once.
    ///
    /// # Errors
    /// git failed or named a format other than `sha1` and `sha256`.
    pub fn object_format(&self) -> Result<ObjectFormat, GitError> {
        if let Some(f) = self.format.get() {
            return Ok(*f);
        }
        let res = self.run(&["rev-parse", "--show-object-format"], Run::default())?;
        let name = ascii_line(&res.stdout);
        let f = ObjectFormat::from_name(&name).ok_or_else(|| {
            git_note(
                &["git", "rev-parse"],
                b"",
                format!("unknown object format {}", py_repr(&name)),
            )
        })?;
        Ok(*self.format.get_or_init(|| f))
    }

    /// The all-zero object id of this repository's format.
    ///
    /// # Errors
    /// As [`Self::object_format`].
    pub fn zero_oid(&self) -> Result<String, GitError> {
        Ok(self.object_format()?.zero_oid())
    }

    /// The id `data` gets as a blob here, computed without git.
    ///
    /// # Errors
    /// As [`Self::object_format`].
    pub fn blob_id(&self, data: &[u8]) -> Result<String, GitError> {
        Ok(blob_id(self.object_format()?, data))
    }

    /// `cat-file --batch`, or `--batch-check` when `check`.
    fn cat_file<T>(
        &self,
        check: bool,
        body: impl FnOnce(&mut CatFile<'_>) -> Result<T>,
    ) -> Result<T> {
        let mode = if check { "--batch-check" } else { "--batch" };
        self.git.stream(
            &["cat-file", mode],
            &Stream {
                git_dir: Some(&self.path),
                stdin: true,
                timeout: Some(SLOW_TIMEOUT),
                ..Stream::default()
            },
            None,
            |pipe| body(&mut CatFile { pipe }),
        )
    }

    /// A fresh index file in a private directory next to the repository (never in the
    /// shared temporary directory a worker can read), removed afterwards. The directory's
    /// name carries this process, so one a killed process left is swept by the next.
    fn temp_index<T>(&self, body: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
        let parent = self.path.parent().unwrap_or(Path::new("/"));
        sweep_temp_indexes(parent);
        let dir = tempfile::Builder::new()
            .prefix(&temp_index_prefix())
            .tempdir_in(parent)?;
        body(&dir.path().join("index"))
    }

    // -- objects and refs

    /// The full object id `rev` names.
    ///
    /// # Errors
    /// [`CanonicalError::Arg`] for a bad revision, a [`GitError`] when it names nothing.
    pub fn rev_parse(&self, rev: &str) -> Result<String> {
        let res = self.run(
            &["rev-parse", "--verify", "--quiet", check_rev(rev)?],
            Run {
                ok: &[0, 1, 128],
                ..Run::default()
            },
        )?;
        if res.returncode != 0 {
            let rc = res.returncode;
            return Err(result_note(&res, rc, format!("unknown revision {}", py_repr(rev))).into());
        }
        Ok(ascii_line(&res.stdout))
    }

    /// The object id a ref points at, `None` when there is no such ref.
    ///
    /// # Errors
    /// A bad ref name, or git failed.
    pub fn ref_value(&self, r: &str) -> Result<Option<String>> {
        let res = self.run(
            &["rev-parse", "--verify", "--quiet", check_ref(r)?],
            Run {
                ok: &[0, 1, 128],
                ..Run::default()
            },
        )?;
        Ok((res.returncode == 0).then(|| ascii_line(&res.stdout)))
    }

    /// Tree id of a commit (or the tree itself).
    ///
    /// # Errors
    /// As [`Self::rev_parse`].
    pub fn tree_of(&self, rev: &str) -> Result<String> {
        let fixed = check_oid(rev).is_ok();
        if fixed && let Some(t) = self.memo().trees.get(rev) {
            return Ok(t.clone());
        }
        let tree = self.rev_parse(&format!("{}^{{tree}}", check_rev(rev)?))?;
        if fixed {
            let mut memo = self.memo();
            if memo.trees.len() >= MEMO_TREES {
                memo.trees.clear();
            }
            memo.trees.insert(rev.to_owned(), tree.clone());
            memo.trees.insert(tree.clone(), tree.clone());
        }
        Ok(tree)
    }

    /// # Errors
    /// A bad object id, or git failed.
    pub fn has_object(&self, oid: &str) -> Result<bool> {
        let res = self.run(
            &["cat-file", "-e", check_oid(oid)?],
            Run {
                ok: &[0, 1, 128],
                ..Run::default()
            },
        )?;
        Ok(res.returncode == 0)
    }

    /// `commit-tree` as `identity` (the runner's identity when `None`); `date` like
    /// `"1700000000 +0000"`.
    ///
    /// # Errors
    /// A bad revision, or git failed.
    pub fn commit_tree(
        &self,
        tree: &str,
        parents: &[&str],
        message: &str,
        date: Option<&str>,
        identity: Option<&CommitIdentity>,
    ) -> Result<String> {
        let mut args: Vec<&str> = vec!["commit-tree", "--no-gpg-sign", check_rev(tree)?];
        for p in parents {
            args.push("-p");
            args.push(check_rev(p)?);
        }
        let msg = if message.ends_with('\n') {
            message.to_owned()
        } else {
            format!("{message}\n")
        };
        let who = identity.unwrap_or(&self.git.identity);
        let env = who.env(date);
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let res = self.run(
            &args,
            Run {
                input: Some(msg.as_bytes()),
                env: &env,
                ..Run::default()
            },
        )?;
        Ok(ascii_line(&res.stdout))
    }

    /// The same commit for the same tree and parent every time, so trees can go to
    /// `merge-tree`: [`FIXED_DATE`] and the manager's own identity, whatever the runner's.
    /// An empty `parent` counts as none.
    ///
    /// # Errors
    /// As [`Self::commit_tree`].
    pub fn commit_for_tree(&self, tree: &str, parent: Option<&str>) -> Result<String> {
        let tree = self.tree_of(tree)?;
        let parents = match parent.filter(|p| !p.is_empty()) {
            Some(p) => vec![self.rev_parse(&format!("{}^{{commit}}", check_rev(p)?))?],
            None => Vec::new(),
        };
        let parents: Vec<&str> = parents.iter().map(String::as_str).collect();
        self.commit_tree(
            &tree,
            &parents,
            &format!("orch: tree {tree}"),
            Some(FIXED_DATE),
            Some(&CommitIdentity::manager()),
        )
    }

    /// # Errors
    /// A bad name or id, or git failed.
    pub fn set_ref(&self, r: &str, new: &str) -> Result<()> {
        self.run(
            &[
                "update-ref",
                "--no-deref",
                "-m",
                "orch",
                check_ref(r)?,
                check_oid(new)?,
            ],
            Run::default(),
        )?;
        Ok(())
    }

    /// Compare-and-swap a ref (§2.1, §9.1 item 4). `expected_old = None`: the ref must not
    /// exist yet. `false` when the ref's value is not `expected_old`.
    ///
    /// # Errors
    /// Any other failure, such as `new` not being an object.
    pub fn update_ref_cas(&self, r: &str, new: &str, expected_old: Option<&str>) -> Result<bool> {
        check_ref(r)?;
        check_oid(new)?;
        let old_arg = match expected_old {
            Some(o) => check_oid(o)?,
            None => "",
        };
        let res = self.run(
            &["update-ref", "--no-deref", "-m", "orch", r, new, old_arg],
            Run {
                ok: &[0, 1, 128],
                ..Run::default()
            },
        )?;
        if res.returncode == 0 {
            return Ok(true);
        }
        if self.ref_value(r)?.as_deref() != expected_old {
            return Ok(false);
        }
        let rc = res.returncode;
        Err(result_note(&res, rc, "update-ref failed".into()).into())
    }

    /// Deletes a ref; with `expected_old`, only while it still has that value.
    ///
    /// # Errors
    /// A bad name or id, or git failed otherwise.
    pub fn delete_ref(&self, r: &str, expected_old: Option<&str>) -> Result<bool> {
        let mut args = vec!["update-ref", "--no-deref", "-d", check_ref(r)?];
        if let Some(o) = expected_old {
            args.push(check_oid(o)?);
        }
        let res = self.run(
            &args,
            Run {
                ok: &[0, 1, 128],
                ..Run::default()
            },
        )?;
        if res.returncode == 0 {
            return Ok(true);
        }
        let current = self.ref_value(r)?;
        if expected_old.is_some() && current.as_deref() != expected_old {
            return Ok(false);
        }
        let rc = res.returncode;
        Err(result_note(&res, rc, "delete ref failed".into()).into())
    }

    /// Deletes `refs/orch/wip/<attempt>` of finished work (§17.3) in one transaction;
    /// absent refs are skipped. Caller holds the lock. Returns how many went.
    ///
    /// # Errors
    /// A bad attempt id, or git failed.
    pub fn drop_wip_refs(&self, attempt_ids: &[&str]) -> Result<usize> {
        let refs = attempt_ids
            .iter()
            .map(|a| Ok(format!("{WIP_PREFIX}{}", check_attempt_id(a)?)))
            .collect::<Result<Vec<String>>>()?;
        if refs.is_empty() {
            return Ok(0);
        }
        let present = self.list_refs(WIP_PREFIX.trim_end_matches('/'))?;
        let gone: Vec<&String> = refs.iter().filter(|r| present.contains_key(*r)).collect();
        if gone.is_empty() {
            return Ok(0);
        }
        let data: String = gone
            .iter()
            .map(|r| format!("delete {r} {}\n", present[*r]))
            .collect();
        self.run(
            &["update-ref", "--no-deref", "--stdin"],
            Run {
                input: Some(data.as_bytes()),
                ..Run::default()
            },
        )?;
        Ok(gone.len())
    }

    /// Packs loose objects, then deletes unreachable ones older than `expire` (§17.3 disk
    /// floor). Objects reachable from a ref or from one of `keep` are kept. Caller holds the
    /// lock; only the disk-floor action calls it.
    ///
    /// # Errors
    /// A bad id in `keep`, an `expire` that is not a plain date word, or git failed.
    pub fn reclaim(&self, keep: &[&str], expire: &str) -> Result<()> {
        let mut heads: Vec<&str> = Vec::new();
        for k in keep {
            if !heads.contains(k) {
                heads.push(*k);
            }
        }
        for h in &heads {
            check_oid(h)?;
        }
        if !EXPIRE.is_match(expire) {
            return Err(Invalid::BadExpire(expire.to_owned()).into());
        }
        let slow = Run {
            timeout: Some(SLOW_TIMEOUT),
            ..Run::default()
        };
        self.run(&["repack", "-d", "-q"], slow.clone())?;
        let expire_arg = format!("--expire={expire}");
        let mut args = vec!["prune", expire_arg.as_str(), "--"];
        args.extend(heads);
        let pruned = self.run(&args, slow);
        *self.memo() = Memo::default();
        pruned?;
        Ok(())
    }

    /// Deletes every ref, their history and every object, so that the repository is as
    /// [`Git::init_canonical`] made it. Its config and its integrity baseline stay. Caller
    /// holds the lock and knows that nothing uses the repository.
    ///
    /// # Errors
    /// Git failed. What is left is still a usable repository.
    pub fn empty(&self) -> Result<()> {
        for r in self.list_refs("refs")?.keys() {
            self.delete_ref(r, None)?;
        }
        let slow = Run {
            timeout: Some(SLOW_TIMEOUT),
            ..Run::default()
        };
        self.run(&["reflog", "expire", "--expire=now", "--all"], slow.clone())?;
        // `-a` drops the packs a fetch left, which `reclaim` alone would keep.
        self.run(&["repack", "-a", "-d", "-q"], slow)?;
        self.reclaim(&[], "now")
    }

    /// `{ref name: object id}` for refs equal to or under `prefix`.
    ///
    /// # Errors
    /// A bad prefix, or git failed.
    pub fn list_refs(&self, prefix: &str) -> Result<BTreeMap<String, String>> {
        let prefix = prefix.trim_end_matches('/');
        if prefix != "refs" {
            check_ref(prefix)?;
        }
        let res = self.run(
            &["for-each-ref", "--format=%(objectname) %(refname)", prefix],
            Run::default(),
        )?;
        let text = String::from_utf8_lossy(&res.stdout);
        let under = format!("{prefix}/");
        let mut refs = BTreeMap::new();
        for line in crate::pystr::py_lines(&text) {
            let (oid, name) = line.split_once(' ').unwrap_or((line, ""));
            if name == prefix || name.starts_with(&under) {
                refs.insert(name.to_owned(), oid.to_owned());
            }
        }
        Ok(refs)
    }

    // -- trees

    /// Every leaf (blob, symlink, gitlink) of a tree, recursively.
    ///
    /// # Errors
    /// A bad revision, or git failed.
    pub fn ls_tree(&self, tree: &str) -> Result<BTreeMap<OsString, TreeEntry>> {
        let fixed = check_oid(tree).is_ok();
        if fixed && let Some(l) = self.memo().listings.get(tree) {
            return Ok(l.clone());
        }
        let entries = self.list_tree(tree)?;
        if fixed {
            let mut memo = self.memo();
            if memo.listings.len() >= MEMO_LISTINGS {
                memo.listings.clear();
            }
            memo.listings.insert(tree.to_owned(), entries.clone());
        }
        Ok(entries)
    }

    fn list_tree(&self, tree: &str) -> Result<BTreeMap<OsString, TreeEntry>> {
        let res = self.run(
            &["ls-tree", "-r", "-z", "--full-tree", check_rev(tree)?],
            Run::default(),
        )?;
        let mut entries = BTreeMap::new();
        for rec in res.stdout.split(|b| *b == 0) {
            if rec.is_empty() {
                continue;
            }
            let (meta, raw_path) = match rec.iter().position(|b| *b == b'\t') {
                Some(i) => (&rec[..i], &rec[i + 1..]),
                None => (rec, &b""[..]),
            };
            let meta = String::from_utf8_lossy(meta);
            let parts: Vec<&str> = meta.split(' ').collect();
            let [mode, kind, oid] = parts.as_slice() else {
                return Err(result_note(&res, 0, "unexpected ls-tree output".into()).into());
            };
            entries.insert(
                OsString::from_vec(raw_path.to_vec()),
                TreeEntry {
                    mode: (*mode).to_owned(),
                    kind: (*kind).to_owned(),
                    oid: (*oid).to_owned(),
                },
            );
        }
        Ok(entries)
    }

    /// Writes a tree from leaf entries through a temporary index (§2.1).
    ///
    /// # Errors
    /// git refused a path or failed.
    pub fn write_tree(&self, entries: &BTreeMap<OsString, TreeEntry>) -> Result<String> {
        self.temp_index(|index| {
            if !entries.is_empty() {
                let mut data = Vec::new();
                for (p, e) in entries {
                    data.extend_from_slice(format!("{} {} {}\t", e.mode, e.kind, e.oid).as_bytes());
                    data.extend_from_slice(p.as_bytes());
                    data.push(0);
                }
                let res = self.run(
                    &["update-index", "-z", "--index-info"],
                    Run {
                        index_file: Some(index),
                        input: Some(&data),
                        ..Run::default()
                    },
                )?;
                if res.stderr.windows(13).any(|w| w == b"Ignoring path") {
                    return Err(result_note(&res, 0, "git refused a path".into()).into());
                }
                let listed = self
                    .run(
                        &["ls-files", "-z"],
                        Run {
                            index_file: Some(index),
                            ..Run::default()
                        },
                    )?
                    .stdout
                    .iter()
                    .filter(|b| **b == 0)
                    .count();
                if listed != entries.len() {
                    return Err(result_note(
                        &res,
                        0,
                        format!("index has {listed} of {} entries", entries.len()),
                    )
                    .into());
                }
            }
            let res = self.run(
                &["write-tree"],
                Run {
                    index_file: Some(index),
                    ..Run::default()
                },
            )?;
            Ok(ascii_line(&res.stdout))
        })
    }

    /// `base_tree` with every path matching `globs` taken from `source_tree`; matching paths
    /// absent there are removed. A base entry that would collide with a taken path (file
    /// against directory) gives way to it.
    ///
    /// # Errors
    /// A bad revision or glob, or git failed.
    pub fn overlay<S: AsRef<str>>(
        &self,
        base_tree: &str,
        source_tree: &str,
        globs: &[S],
    ) -> Result<String> {
        if globs.is_empty() {
            return self.tree_of(base_tree);
        }
        let base = self.ls_tree(base_tree)?;
        let src = self.ls_tree(source_tree)?;
        let mut taken = BTreeMap::new();
        for (p, e) in src {
            if path_matches_any(&p, globs)? {
                taken.insert(p, e);
            }
        }
        let mut taken_dirs: BTreeSet<&[u8]> = BTreeSet::new();
        for p in taken.keys() {
            let b = p.as_bytes();
            for (i, c) in b.iter().enumerate() {
                if *c == b'/' {
                    taken_dirs.insert(&b[..i]);
                }
            }
        }
        let mut result = BTreeMap::new();
        for (p, e) in base {
            let b = p.as_bytes();
            if path_matches_any(&p, globs)? || taken_dirs.contains(b) {
                continue;
            }
            let under_taken = b
                .iter()
                .enumerate()
                .filter(|(_, c)| **c == b'/')
                .any(|(i, _)| taken.contains_key(OsStr::from_bytes(&b[..i])));
            if under_taken {
                continue;
            }
            result.insert(p, e);
        }
        result.extend(taken);
        self.write_tree(&result)
    }

    // -- diffs

    fn diff_pair<S: AsRef<str>>(
        &self,
        tree_a: &str,
        tree_b: &str,
        exclude_globs: &[S],
    ) -> Result<(String, String)> {
        let a = self.tree_of(tree_a)?;
        let mut b = self.tree_of(tree_b)?;
        if !exclude_globs.is_empty() {
            // Excluded paths are made the same on both sides.
            b = self.overlay(&b, &a, exclude_globs)?;
        }
        Ok((a, b))
    }

    /// Paths that differ from `tree_a` to `tree_b`, renames not followed.
    ///
    /// # Errors
    /// A bad revision or glob, or git failed.
    pub fn changes<S: AsRef<str>>(
        &self,
        tree_a: &str,
        tree_b: &str,
        exclude_globs: &[S],
    ) -> Result<Vec<Change>> {
        let (a, b) = self.diff_pair(tree_a, tree_b, exclude_globs)?;
        let res = self.run(
            &[
                "diff-tree",
                "-r",
                "-z",
                "--raw",
                "--no-renames",
                "--no-abbrev",
                &a,
                &b,
            ],
            Run::default(),
        )?;
        let toks: Vec<&[u8]> = res.stdout.split(|c| *c == 0).collect();
        let zero = self.zero_oid()?;
        let mut out = Vec::new();
        let mut i = 0;
        while i + 1 < toks.len() {
            let meta = toks[i];
            let Some(meta) = meta.strip_prefix(b":") else {
                i += 1;
                continue;
            };
            let meta = String::from_utf8_lossy(meta);
            let fields: Vec<&str> = meta.split(' ').collect();
            let [old_mode, new_mode, old_oid, new_oid, status] = fields.as_slice() else {
                return Err(result_note(&res, 0, "unexpected diff-tree output".into()).into());
            };
            let path = OsString::from_vec(toks[i + 1].to_vec());
            i += 2;
            let status: String = status.chars().take(1).collect();
            let link = if status == "D" {
                *old_mode == SYMLINK_MODE
            } else {
                *new_mode == SYMLINK_MODE
            };
            let side = |oid: &str| (oid != zero).then(|| oid.to_owned());
            out.push(Change {
                path,
                status,
                old_mode: (*old_mode).to_owned(),
                new_mode: (*new_mode).to_owned(),
                old_blob: side(old_oid),
                new_blob: side(new_oid),
                is_symlink: link,
            });
        }
        Ok(out)
    }

    /// The full patch from `tree_a` to `tree_b`, binary-safe: `--binary --full-index`, no
    /// external diff or textconv, no renames, fixed prefixes and context, so the same change
    /// always gives the same text.
    ///
    /// # Errors
    /// A bad revision or glob, or git failed.
    pub fn diff_text<S: AsRef<str>>(
        &self,
        tree_a: &str,
        tree_b: &str,
        exclude_globs: &[S],
    ) -> Result<Vec<u8>> {
        self.patch(tree_a, tree_b, exclude_globs, "-U3")
    }

    /// [`Self::diff_text`] with the changed lines alone, for a reader with little room.
    ///
    /// # Errors
    /// As [`Self::diff_text`].
    pub fn bare_diff_text<S: AsRef<str>>(
        &self,
        tree_a: &str,
        tree_b: &str,
        exclude_globs: &[S],
    ) -> Result<Vec<u8>> {
        self.patch(tree_a, tree_b, exclude_globs, "-U0")
    }

    fn patch<S: AsRef<str>>(
        &self,
        tree_a: &str,
        tree_b: &str,
        exclude_globs: &[S],
        context: &str,
    ) -> Result<Vec<u8>> {
        let (a, b) = self.diff_pair(tree_a, tree_b, exclude_globs)?;
        let res = self.run(
            &[
                "diff-tree",
                "-r",
                "-p",
                "--binary",
                "--full-index",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--no-color",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                context,
                &a,
                &b,
            ],
            Run {
                timeout: Some(SLOW_TIMEOUT),
                ..Run::default()
            },
        )?;
        Ok(res.stdout)
    }

    /// See [`Git::patch_id`].
    ///
    /// # Errors
    /// As [`Git::patch_id`].
    pub fn patch_id(&self, diff: &[u8]) -> Result<String, GitError> {
        self.git.patch_id(diff)
    }

    /// Added and deleted lines per path.
    ///
    /// # Errors
    /// A bad revision or glob, or git failed.
    pub fn numstat<S: AsRef<str>>(
        &self,
        tree_a: &str,
        tree_b: &str,
        exclude_globs: &[S],
    ) -> Result<Vec<NumStat>> {
        let (a, b) = self.diff_pair(tree_a, tree_b, exclude_globs)?;
        let res = self.run(
            &[
                "diff-tree",
                "-r",
                "-z",
                "--numstat",
                "--no-renames",
                "--no-ext-diff",
                &a,
                &b,
            ],
            Run::default(),
        )?;
        let mut out = Vec::new();
        for rec in res.stdout.split(|c| *c == 0) {
            if rec.is_empty() {
                continue;
            }
            let mut parts = rec.splitn(3, |c| *c == b'\t');
            let (Some(added), Some(deleted), Some(path)) =
                (parts.next(), parts.next(), parts.next())
            else {
                return Err(result_note(&res, 0, "unexpected numstat output".into()).into());
            };
            let count = |v: &[u8]| -> Result<Option<u64>> {
                if v == b"-" {
                    return Ok(None);
                }
                std::str::from_utf8(v)
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .map(Some)
                    .ok_or_else(|| result_note(&res, 0, "unexpected numstat output".into()).into())
            };
            out.push(NumStat {
                path: OsString::from_vec(path.to_vec()),
                added: count(added)?,
                deleted: count(deleted)?,
            });
        }
        Ok(out)
    }

    /// The first `limit` bytes of a blob as text.
    ///
    /// # Errors
    /// A bad id, or git failed.
    pub fn blob_text(&self, blob: &str, limit: u64) -> Result<BlobText> {
        check_oid(blob)?;
        let res = self.run(&["cat-file", "-s", blob], Run::default())?;
        let size: u64 = String::from_utf8_lossy(&res.stdout)
            .trim()
            .parse()
            .map_err(|_| result_note(&res, 0, "unexpected cat-file output".into()))?;
        let data = self.git.stream(
            &["cat-file", "blob", blob],
            &Stream {
                git_dir: Some(&self.path),
                partial: true,
                ..Stream::default()
            },
            None,
            |pipe| -> Result<Vec<u8>> {
                let mut data = Vec::new();
                pipe.stdout().take(limit).read_to_end(&mut data)?;
                Ok(data)
            },
        )?;
        Ok(BlobText {
            text: String::from_utf8_lossy(&data).into_owned(),
            truncated: size > limit,
            binary: data[..data.len().min(8000)].contains(&0),
            size,
        })
    }

    /// The raw bytes of each blob in turn, through one `cat-file --batch`, handed to
    /// `sink` with the blob's index; a blob larger than `limit` bytes is handed as None.
    ///
    /// # Errors
    /// A bad or missing object, `sink`'s error, or git failed.
    pub fn blob_bytes(
        &self,
        oids: &[&str],
        limit: u64,
        mut sink: impl FnMut(usize, Option<&[u8]>) -> io::Result<()>,
    ) -> Result<()> {
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        self.cat_file(false, |cat| {
            for (i, oid) in oids.iter().enumerate() {
                let mut data = Vec::new();
                let mut over = false;
                cat.chunks(oid, |c| {
                    if !over && data.len() + c.len() <= limit {
                        data.extend_from_slice(c);
                    } else {
                        over = true;
                        data = Vec::new();
                    }
                    Ok(())
                })?;
                sink(i, (!over).then_some(&data[..]))?;
            }
            Ok(())
        })
    }

    /// `{path: sha256 of content}` for blobs matching `globs` (§3.1 acceptance pin). A
    /// symlink's content is its target; gitlinks are left out; the mode does not count.
    ///
    /// # Errors
    /// A bad revision or glob, or git failed.
    pub fn file_hashes<S: AsRef<str>>(
        &self,
        tree: &str,
        globs: &[S],
    ) -> Result<BTreeMap<OsString, String>> {
        let mut wanted = Vec::new();
        for (p, e) in self.ls_tree(tree)? {
            if e.kind == "blob" && path_matches_any(&p, globs)? {
                wanted.push((p, e));
            }
        }
        self.cat_file(false, |cat| {
            let mut hashes = BTreeMap::new();
            for (p, e) in wanted {
                let mut h = Sha256::new();
                cat.chunks(&e.oid, |c| {
                    h.update(c);
                    Ok(())
                })?;
                hashes.insert(p, hex(&h.finalize()));
            }
            Ok(hashes)
        })
    }

    // -- merge (§9.1)

    /// Three-way merge without a work tree (`merge-tree --write-tree`) of commits; wrap
    /// trees with [`Self::commit_for_tree`] first. Before git 2.40 the computed merge base
    /// is used, and an error is returned when it is not `base_commit`.
    ///
    /// # Errors
    /// A bad revision, the merge base differs on old git, or git failed.
    pub fn merge_trees(
        &self,
        base_commit: &str,
        ours_commit: &str,
        theirs_commit: &str,
    ) -> Result<MergeResult> {
        let commit = |rev: &str| -> Result<String> {
            self.rev_parse(&format!("{}^{{commit}}", check_rev(rev)?))
        };
        let base = commit(base_commit)?;
        let ours = commit(ours_commit)?;
        let theirs = commit(theirs_commit)?;
        let mut args: Vec<String> = [
            "merge-tree",
            "--write-tree",
            "-z",
            "--name-only",
            "--no-messages",
        ]
        .map(String::from)
        .to_vec();
        if self.git.has_merge_base_option() {
            args.push(format!("--merge-base={base}"));
        } else {
            let found = self.run(
                &["merge-base", "--all", &ours, &theirs],
                Run {
                    ok: &[0, 1],
                    ..Run::default()
                },
            )?;
            let found: Vec<String> = py_split(&String::from_utf8_lossy(&found.stdout))
                .map(str::to_owned)
                .collect();
            if found != [base.clone()] {
                let mut argv = vec!["git".to_owned()];
                argv.extend(args.iter().cloned());
                let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
                return Err(git_note(
                    &argv,
                    b"",
                    "computed merge base differs; git >= 2.40 needed".into(),
                )
                .into());
            }
        }
        args.push(ours);
        args.push(theirs);
        let res = self.run(
            &args,
            Run {
                ok: &[0, 1],
                ..Run::default()
            },
        )?;
        let toks: Vec<&[u8]> = res.stdout.split(|c| *c == 0).collect();
        let tree = String::from_utf8_lossy(toks[0]).trim().to_owned();
        if res.returncode == 0 {
            return Ok(MergeResult {
                tree: Some(tree),
                conflicts: Vec::new(),
            });
        }
        let mut names: Vec<OsString> = Vec::new();
        for t in &toks[1..] {
            if t.is_empty() {
                break;
            }
            let name = OsString::from_vec(t.to_vec());
            if !names.contains(&name) {
                names.push(name);
            }
        }
        if names.is_empty() {
            names.push("?".into());
        }
        Ok(MergeResult {
            tree: None,
            conflicts: names,
        })
    }

    // -- bundles and the source

    /// `git bundle create` of refs or commits, leaving out `basis` commits. A commit id goes
    /// in through a temporary `refs/orch/bundle/<id>` ref (the name the receiver sees),
    /// deleted afterwards. Call under the lock.
    ///
    /// # Errors
    /// A bad ref or id, a ref that does not exist, or git failed.
    pub fn create_bundle(&self, revs: &[&str], path: &Path, basis: &[&str]) -> Result<PathBuf> {
        let out = absolute(path);
        let mut temp: Vec<String> = Vec::new();
        let made = self.bundle_into(revs, &out, basis, &mut temp);
        for r in &temp {
            // Leftover temporary refs are only names; a failed delete must not hide `made`.
            let _ = self.delete_ref(r, None);
        }
        made.map(|()| out)
    }

    fn bundle_into(
        &self,
        revs: &[&str],
        out: &Path,
        basis: &[&str],
        temp: &mut Vec<String>,
    ) -> Result<()> {
        let mut names: Vec<String> = Vec::new();
        for rev in revs {
            if rev.starts_with("refs/") {
                check_ref(rev)?;
                if self.ref_value(rev)?.is_none() {
                    return Err(
                        git_note(&["git", "bundle"], b"", format!("no such ref {rev}")).into(),
                    );
                }
                names.push((*rev).to_owned());
            } else {
                let oid = self.rev_parse(&format!("{}^{{commit}}", check_oid(rev)?))?;
                let r = format!("{}{oid}", super::check::BUNDLE_TMP_PREFIX);
                self.set_ref(&r, &oid)?;
                temp.push(r.clone());
                names.push(r);
            }
        }
        let mut excl = Vec::new();
        for b in basis {
            excl.push(format!(
                "^{}",
                self.rev_parse(&format!("{}^{{commit}}", check_rev(b)?))?
            ));
        }
        let mut args: Vec<OsString> = vec!["bundle".into(), "create".into(), "-q".into()];
        args.push(out.as_os_str().to_owned());
        args.extend(names.into_iter().map(OsString::from));
        args.extend(excl.into_iter().map(OsString::from));
        self.run(
            &args,
            Run {
                timeout: Some(SLOW_TIMEOUT),
                ..Run::default()
            },
        )?;
        Ok(())
    }

    /// Checks a bundle against this repository; returns its heads `{ref: id}`.
    ///
    /// # Errors
    /// Not a regular file, or git failed.
    pub fn verify_bundle(&self, path: &Path) -> Result<BTreeMap<String, String>> {
        let p = regular_file(path)?;
        self.run(
            &[
                OsStr::new("bundle"),
                OsStr::new("verify"),
                OsStr::new("-q"),
                p.as_os_str(),
            ],
            Run {
                timeout: Some(SLOW_TIMEOUT),
                ..Run::default()
            },
        )?;
        let res = self.run(
            &[
                OsStr::new("bundle"),
                OsStr::new("list-heads"),
                p.as_os_str(),
            ],
            Run::default(),
        )?;
        let text = String::from_utf8_lossy(&res.stdout);
        let mut heads = BTreeMap::new();
        for line in crate::pystr::py_lines(&text) {
            let (oid, r) = line.split_once(' ').unwrap_or((line, ""));
            heads.insert(r.to_owned(), oid.to_owned());
        }
        Ok(heads)
    }

    /// Fetches bundle refs into `refs/orch/import/*` only (§7.1 R2), objects checked.
    /// `refspec_map` pairs a ref in the bundle (or `HEAD`) with a local ref under
    /// [`IMPORT_PREFIX`]. Returns `{local ref: id}`. Call under the lock.
    ///
    /// # Errors
    /// Not a regular file, a ref outside the import namespace, nothing to fetch, a bad ref
    /// name, or git failed.
    pub fn fetch_bundle(
        &self,
        path: &Path,
        refspec_map: &[(&str, &str)],
    ) -> Result<BTreeMap<String, String>> {
        let p = regular_file(path)?;
        let mut specs = Vec::new();
        for (src, dst) in refspec_map {
            if !check_ref(dst)?.starts_with(IMPORT_PREFIX) {
                return Err(Invalid::OutsideImport((*dst).to_owned()).into());
            }
            if *src != "HEAD" {
                check_ref(src)?;
            }
            specs.push(format!("+{src}:{dst}"));
        }
        if specs.is_empty() {
            return Err(Invalid::NoRefsToFetch.into());
        }
        let mut args: Vec<OsString> = [
            "fetch",
            "-q",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
        ]
        .map(OsString::from)
        .to_vec();
        args.push(p.into_os_string());
        args.extend(specs.into_iter().map(OsString::from));
        self.run(
            &args,
            Run {
                config: &["transfer.fsckObjects=true"],
                timeout: Some(SLOW_TIMEOUT),
                ..Run::default()
            },
        )?;
        let mut got = BTreeMap::new();
        for (_, dst) in refspec_map {
            if let Some(v) = self.ref_value(dst)? {
                got.insert((*dst).to_owned(), v);
            }
        }
        Ok(got)
    }

    /// Fetches the person's branches into `refs/remotes/source/*` only (§2.1); never writes
    /// to the source repository and never touches `refs/heads/*`. Tags are not imported.
    ///
    /// # Errors
    /// The source is not a directory, or git failed.
    pub fn sync_source(&self, source_path: &Path) -> Result<BTreeMap<String, String>> {
        let src = existing_dir(source_path)?;
        let spec = format!("+refs/heads/*:{SOURCE_PREFIX}*");
        let mut args: Vec<OsString> = [
            "fetch",
            "-q",
            "--no-tags",
            "--no-write-fetch-head",
            "--prune",
            "--no-recurse-submodules",
        ]
        .map(OsString::from)
        .to_vec();
        args.push(src.into_os_string());
        args.push(spec.into());
        self.run(
            &args,
            Run {
                timeout: Some(SLOW_TIMEOUT),
                ..Run::default()
            },
        )?;
        self.list_refs(SOURCE_PREFIX)
    }

    // -- integrity (§7.1)

    /// A JSON fingerprint of what could make git run or read foreign things: config, hooks,
    /// attributes, alternates, worktrees, commondir and the set of ref namespaces. Taken
    /// right after [`Git::ensure_canonical`] and stored.
    ///
    /// # Errors
    /// A file could not be looked at, or git failed.
    pub fn integrity_baseline(&self) -> Result<Value> {
        let mut base = Map::new();
        for name in INTEGRITY_FILES {
            let fp = file_fingerprint(&self.path.join(name))?;
            base.insert((*name).to_owned(), fp.map_or(Value::Null, Value::from));
        }
        for name in INTEGRITY_DIRS {
            let fp = dir_fingerprint(&self.path.join(name))?;
            base.insert(
                (*name).to_owned(),
                fp.map_or(Value::Null, |m| {
                    Value::Object(m.into_iter().map(|(k, v)| (k, Value::from(v))).collect())
                }),
            );
        }
        let ns: Vec<Value> = self
            .ref_namespaces()?
            .into_iter()
            .map(Value::from)
            .collect();
        base.insert("ref_namespaces".into(), Value::Array(ns));
        Ok(Value::Object(base))
    }

    /// Problems compared with `baseline`, empty when intact (§7.1, §6.4): short English
    /// codes such as `config: changed`, `hooks: added pre-commit` or
    /// `refs: unexpected namespace refs/replace`, for logs; the caller words the message
    /// for the person. Last come problems that need no baseline: a link or a special file
    /// where git keeps packed refs, ref tables and object lists (`packed-refs: unexpected
    /// symlink`, `objects/info: unexpected symlink commit-graph`); the reference does not
    /// look there.
    ///
    /// # Errors
    /// As [`Self::integrity_baseline`], and a directory there that cannot be listed.
    pub fn check_integrity(&self, baseline: &Value) -> Result<Vec<String>> {
        self.integrity_problems(baseline, &self.integrity_baseline()?)
    }

    /// As [`Self::check_integrity`], of the fingerprint `now` already taken.
    ///
    /// # Errors
    /// A directory where git keeps its own files that cannot be listed.
    pub fn integrity_problems(&self, baseline: &Value, now: &Value) -> Result<Vec<String>> {
        let mut problems = Vec::new();
        for key in INTEGRITY_FILES.iter().chain(INTEGRITY_DIRS) {
            let was = baseline.get(*key).unwrap_or(&Value::Null);
            let cur = &now[*key];
            if was == cur {
                continue;
            }
            match (was, cur) {
                (Value::Null, _) => problems.push(format!("{key}: added")),
                (_, Value::Null) => problems.push(format!("{key}: removed")),
                (Value::Object(w), Value::Object(c)) => {
                    let names: BTreeSet<&String> = w.keys().chain(c.keys()).collect();
                    for name in names {
                        match (w.get(name), c.get(name)) {
                            (None, _) => problems.push(format!("{key}: added {name}")),
                            (_, None) => problems.push(format!("{key}: removed {name}")),
                            (Some(a), Some(b)) if a != b => {
                                problems.push(format!("{key}: changed {name}"));
                            }
                            _ => {}
                        }
                    }
                }
                _ => problems.push(format!("{key}: changed")),
            }
        }
        let mut allowed: BTreeSet<String> = MANAGED_REF_NAMESPACES
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        if let Some(Value::Array(ns)) = baseline.get("ref_namespaces") {
            allowed.extend(ns.iter().filter_map(Value::as_str).map(str::to_owned));
        }
        if let Some(Value::Array(ns)) = now.get("ref_namespaces") {
            for n in ns.iter().filter_map(Value::as_str) {
                if !allowed.contains(n) {
                    problems.push(format!("refs: unexpected namespace {n}"));
                }
            }
        }
        for (key, dir) in GIT_WRITTEN {
            let path = self.path.join(key);
            let want = if *dir { "directory" } else { "file" };
            match kind_of(&path)? {
                Some(kind) if kind != want => problems.push(format!("{key}: unexpected {kind}")),
                Some(_) if *dir => {
                    for (name, kind) in odd_entries(&path)? {
                        problems.push(format!("{key}: unexpected {kind} {name}"));
                    }
                }
                _ => {}
            }
        }
        Ok(problems)
    }

    fn ref_namespaces(&self) -> Result<BTreeSet<String>> {
        let res = self.run(&["for-each-ref", "--format=%(refname)"], Run::default())?;
        let text = String::from_utf8_lossy(&res.stdout);
        Ok(crate::pystr::py_lines(&text)
            .into_iter()
            .filter(|r| !r.is_empty())
            .map(|r| r.split('/').take(2).collect::<Vec<_>>().join("/"))
            .collect())
    }
}

impl Git {
    /// Makes an empty bare canonical repository at `canon` (an absolute path not there yet)
    /// whose HEAD names `branch`: no template, mode 0700, reflogs on.
    ///
    /// # Errors
    /// A missing parent directory, something at `canon`, or git failed.
    pub fn init_canonical(&self, canon: &Path, branch: &str) -> Result<()> {
        check_ref(&format!("refs/heads/{branch}"))?;
        if canon.symlink_metadata().is_ok() {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
        }
        let parent = canon.parent().unwrap_or(Path::new("/")).to_path_buf();
        if !parent.is_dir() {
            return Err(Invalid::ParentMissing(parent).into());
        }
        let initial = format!("--initial-branch={branch}");
        self.run(
            &[
                OsStr::new("init"),
                OsStr::new("-q"),
                OsStr::new("--bare"),
                OsStr::new("--template="),
                OsStr::new(&initial),
                canon.as_os_str(),
            ],
            &Run::default(),
        )?;
        fs::set_permissions(canon, fs::Permissions::from_mode(0o700))?;
        // Reflogs for refs/heads and refs/remotes, to recover main (§2.1).
        self.run(
            &["config", "core.logAllRefUpdates", "true"],
            &Run {
                git_dir: Some(canon),
                ..Run::default()
            },
        )?;
        Ok(())
    }

    /// Creates the manager's bare canonical repository once (§2.1).
    ///
    /// Not `clone --mirror`: a mirror's fetch rule would overwrite the local branch with the
    /// source's. The repository starts empty (`--template=`: no sample hooks), mode 0700,
    /// with reflogs on; the source's branches are fetched into `refs/remotes/source/*` only,
    /// and `refs/heads/<branch>` is created from the source branch once. Later calls leave
    /// an existing `refs/heads/<branch>` alone. The source repository is only read.
    ///
    /// # Errors
    /// A bad branch name, nested repositories, a missing parent directory, an existing path
    /// that is not a bare repository, a source without the branch, or git failed.
    pub fn ensure_canonical(
        &self,
        source_path: &Path,
        canonical_path: &Path,
        branch: &str,
    ) -> Result<Canonical> {
        let source = existing_dir(source_path)?;
        let canon = absolute(canonical_path);
        let head = format!("refs/heads/{branch}");
        check_ref(&head)?;
        if is_within(&canon, &source) || is_within(&source, &canon) {
            return Err(Invalid::NestedRepository.into());
        }
        if canon.exists() {
            let res = self.run(
                &["rev-parse", "--is-bare-repository"],
                &Run {
                    git_dir: Some(&canon),
                    ..Run::default()
                },
            )?;
            if res.stdout.trim_ascii() != b"true" {
                return Err(git_note(
                    &["git", "rev-parse"],
                    b"",
                    format!("not a bare repository: {}", canon.display()),
                )
                .into());
            }
        } else {
            self.init_canonical(&canon, branch)?;
        }
        let repo = Canonical::new(self.clone(), &canon);
        if repo.ref_value(&head)?.is_none() {
            repo.sync_source(&source)?;
            let Some(src) = repo.ref_value(&format!("{SOURCE_PREFIX}{branch}"))? else {
                return Err(git_note(
                    &["git", "fetch"],
                    b"",
                    format!("source has no branch {}", py_repr(branch)),
                )
                .into());
            };
            repo.update_ref_cas(&head, &src, None)?;
        }
        Ok(repo)
    }
}

fn temp_index_prefix() -> String {
    format!(
        "{TEMP_INDEX_PREFIX}{}-{}-",
        std::process::id(),
        *PROCESS_TOKEN
    )
}

fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    // EPERM: it exists, under another user.
    io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Removes the temporary index directories a killed process left in `parent`: those whose
/// process is gone (its pid is not running, or it is this pid with another token). A
/// directory of any running process, this one included, is kept.
pub fn sweep_temp_indexes(parent: &Path) {
    let Ok(names) = fs::read_dir(parent) else {
        return;
    };
    let me = std::process::id();
    for entry in names.flatten() {
        let name = entry.file_name();
        let text = glob_text(&name);
        let Some(m) = TEMP_INDEX.captures(&text) else {
            continue;
        };
        let Ok(pid) = m[1].parse::<u32>() else {
            continue;
        };
        let token = &m[2];
        let alive = if pid == me {
            token == PROCESS_TOKEN.as_str()
        } else {
            i32::try_from(pid).is_ok_and(pid_alive)
        };
        if alive {
            continue;
        }
        let path = parent.join(&name);
        if fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

fn existing_dir(path: &Path) -> Result<PathBuf, Invalid> {
    let p = absolute(path);
    if p.is_dir() {
        Ok(p)
    } else {
        Err(Invalid::NotADirectory(p))
    }
}

fn regular_file(path: &Path) -> Result<PathBuf, Invalid> {
    let p = absolute(path);
    match fs::symlink_metadata(&p) {
        Err(_) => Err(Invalid::NotAFile(p)),
        Ok(m) if !m.file_type().is_file() => Err(Invalid::NotARegularFile(p)),
        Ok(_) => Ok(p),
    }
}

/// `os.path.realpath` without `strict`: symlinks resolved as far as the path exists, the
/// rest taken as written, `..` applied after resolving.
pub(super) fn realpath(p: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    let mut hops = 0;
    let mut todo: Vec<OsString> = absolute(p)
        .components()
        .rev()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_owned()),
            Component::ParentDir => Some("..".into()),
            _ => None,
        })
        .collect();
    while let Some(c) = todo.pop() {
        if c == ".." {
            out.pop();
            continue;
        }
        let next = out.join(&c);
        match fs::read_link(&next) {
            Ok(target) if hops < 40 => {
                hops += 1;
                if target.is_absolute() {
                    out = PathBuf::from("/");
                }
                for t in target.components().rev() {
                    match t {
                        Component::Normal(n) => todo.push(n.to_owned()),
                        Component::ParentDir => todo.push("..".into()),
                        _ => {}
                    }
                }
            }
            _ => out = next,
        }
    }
    out
}

fn is_within(child: &Path, parent: &Path) -> bool {
    realpath(child).starts_with(realpath(parent))
}

fn file_fingerprint(path: &Path) -> Result<Option<String>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let ft = meta.file_type();
    Ok(Some(if ft.is_symlink() {
        format!("symlink:{}", glob_text(fs::read_link(path)?.as_os_str()))
    } else if ft.is_dir() {
        "dir".to_owned()
    } else if ft.is_file() {
        format!("sha256:{}", regular_file_sha256(path)?)
    } else {
        format!("type:{:o}", meta.mode() & 0o170_000)
    }))
}

/// The sha256 of the regular file at `path`, read without following a link and without
/// waiting on a FIFO (the reference reads the path as it then is). Whatever replaced the
/// file since it was looked at, or a file over [`FINGERPRINT_MAX_BYTES`], fails the read,
/// so the check fails closed.
fn regular_file_sha256(path: &Path) -> io::Result<String> {
    use std::os::unix::fs::OpenOptionsExt;
    let too_large = || {
        io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("too large to fingerprint: {}", path.display()),
        )
    };
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other(format!(
            "no longer a regular file: {}",
            path.display()
        )));
    }
    if meta.len() > FINGERPRINT_MAX_BYTES {
        return Err(too_large());
    }
    let mut hash = Sha256::new();
    let mut seen = 0u64;
    let mut block = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut block)?;
        if n == 0 {
            break;
        }
        seen += n as u64;
        if seen > FINGERPRINT_MAX_BYTES {
            return Err(too_large());
        }
        hash.update(&block[..n]);
    }
    Ok(hex(&hash.finalize()))
}

fn kind_name(ft: fs::FileType) -> &'static str {
    if ft.is_symlink() {
        "symlink"
    } else if ft.is_dir() {
        "directory"
    } else if ft.is_file() {
        "file"
    } else {
        "special file"
    }
}

/// What is at `path`, not following a link; `None` when nothing is.
fn kind_of(path: &Path) -> Result<Option<&'static str>> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(kind_name(m.file_type()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Every link and special file under the directory `root`, by relative path, without
/// reading any file. A directory that cannot be listed fails (closed).
fn odd_entries(root: &Path) -> Result<BTreeMap<String, &'static str>> {
    let mut out = BTreeMap::new();
    let mut todo = vec![root.to_owned()];
    while let Some(dir) = todo.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let full = entry.path();
            match kind_name(entry.file_type()?) {
                "directory" => todo.push(full),
                "file" => {}
                kind => {
                    let rel = full.strip_prefix(root).unwrap_or(&full);
                    out.insert(glob_text(rel.as_os_str()).into_owned(), kind);
                }
            }
        }
    }
    Ok(out)
}

fn dir_fingerprint(path: &Path) -> Result<Option<BTreeMap<String, String>>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut out = BTreeMap::new();
    if !meta.is_dir() {
        let fp = file_fingerprint(path)?.unwrap_or_else(|| "missing".into());
        out.insert(".".to_owned(), fp);
        return Ok(Some(out));
    }
    walk(path, path, &mut out)?;
    Ok(Some(out))
}

/// `os.walk` without following links: every entry under `root`, by relative path. Unlike
/// `os.walk`, a directory that cannot be listed fails the fingerprint: passing over it
/// would leave what it holds (a hook, a worktree's config) unchecked, so the check fails
/// closed.
fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) -> Result<()> {
    let mut subdirs = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let full = entry.path();
        let rel = full.strip_prefix(root).unwrap_or(&full);
        let fp = file_fingerprint(&full)?.unwrap_or_else(|| "missing".into());
        out.insert(glob_text(rel.as_os_str()).into_owned(), fp);
        if entry.file_type()?.is_dir() {
            subdirs.push(full);
        }
    }
    for d in subdirs {
        walk(root, &d, out)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_program::install;

    #[test]
    fn blob_bytes_gives_raw_content_and_none_past_the_limit() {
        use super::super::runner::GitOptions;
        let root = tempfile::tempdir().expect("temp dir");
        let git = Git::new(&root.path().join("gitconfig"), GitOptions::default()).expect("git");
        let bare = root.path().join("bare.git");
        git.run(
            &["init", "--bare", "-q", bare.to_str().expect("path")],
            &Run::default(),
        )
        .expect("init");
        let repo = Canonical::new(git, &bare);
        let source = root.path().join("source");
        fs::create_dir_all(&source).expect("source");
        let latin = b"# coding: latin-1\nx = '\xe9'\n".to_vec();
        fs::write(source.join("a.py"), &latin).expect("file");
        fs::write(source.join("b.bin"), [b'x'; 100]).expect("file");
        fs::write(source.join("c.txt"), "c\n").expect("file");
        let tree = repo
            .collect_tree(&source, &CollectOpts::default())
            .expect("tree");
        let listing = repo.ls_tree(&tree).expect("listing");
        let oids: Vec<&str> = ["a.py", "b.bin", "c.txt"]
            .iter()
            .map(|p| listing[std::ffi::OsStr::new(p)].oid.as_str())
            .collect();
        let mut got = Vec::new();
        repo.blob_bytes(&oids, 50, |i, data| {
            got.push((i, data.map(<[u8]>::to_vec)));
            Ok(())
        })
        .expect("blobs");
        assert_eq!(
            got,
            [(0, Some(latin)), (1, None), (2, Some(b"c\n".to_vec()))]
        );
    }

    #[test]
    fn fixed_ids_reuse_tree_answers_until_reclaim() {
        use super::super::runner::GitOptions;
        let root = tempfile::tempdir().expect("temp dir");
        let real = std::process::Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .expect("find git");
        let real = String::from_utf8(real.stdout).expect("utf8");
        let log = root.path().join("calls");
        let wrapper = root.path().join("git");
        install(
            &wrapper,
            &format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
                log.display(),
                real.trim()
            ),
        );
        let git = Git::new(
            &root.path().join("gitconfig"),
            GitOptions {
                binary: Some(wrapper),
                ..GitOptions::default()
            },
        )
        .expect("git");
        let bare = root.path().join("bare.git");
        git.run(
            &["init", "--bare", "-q", bare.to_str().expect("path")],
            &Run::default(),
        )
        .expect("init");
        let repo = Canonical::new(git, &bare);
        let source = root.path().join("source");
        fs::create_dir_all(source.join("pkg")).expect("source");
        fs::write(source.join("pkg/a.py"), "a = 1\n").expect("file");
        fs::write(source.join("b.txt"), "b\n").expect("file");
        let tree = repo
            .collect_tree(&source, &CollectOpts::default())
            .expect("tree");
        let calls = || fs::read_to_string(&log).map_or(0, |s| s.lines().count());

        let before = calls();
        let listing = repo.ls_tree(&tree).expect("listing");
        for _ in 0..3 {
            assert_eq!(repo.tree_of(&tree).expect("tree"), tree);
            assert_eq!(repo.ls_tree(&tree).expect("listing"), listing);
        }
        assert_eq!(calls() - before, 2, "one rev-parse and one ls-tree");
        let short = &tree[..12];
        let before = calls();
        assert_eq!(repo.tree_of(short).expect("tree"), tree);
        assert_eq!(repo.tree_of(short).expect("tree"), tree);
        assert_eq!(calls() - before, 2, "an abbreviated id is asked each time");

        // The tree is unreachable, so reclaim removes it, and the memo must not hide that.
        repo.reclaim(&[], "now").expect("reclaim");
        assert!(repo.tree_of(&tree).is_err());
        assert!(repo.ls_tree(&tree).is_err());
    }

    /// On the disk of a Mac, git alone keeps the old name of the first file and lists the second
    /// one again under its composed name.
    #[test]
    fn collection_goes_by_the_names_on_the_disk() {
        let root = tempfile::tempdir().expect("temp dir");
        let repo = bare_canonical(root.path());
        let source = root.path().join("work");
        fs::create_dir_all(&source).expect("work tree");
        let decomposed = "\u{1112}\u{1161}\u{11ab}.md";
        fs::write(source.join("user.py"), "u = 1\n").expect("file");
        fs::write(source.join(decomposed), "x\n").expect("file");
        let names = |base: &str| {
            let opts = CollectOpts {
                base_tree: Some(base),
                ..CollectOpts::default()
            };
            let tree = repo.collect_tree(&source, &opts).expect("tree");
            let listing = repo.ls_tree(&tree).expect("listing");
            listing.into_keys().collect::<Vec<_>>()
        };
        // A start tree with the names as they were written.
        let blob = repo
            .run(&["hash-object", "-w", "--stdin"], input(b"x\n"))
            .expect("blob");
        let blob = ascii_line(&blob.stdout);
        let entries = format!("100644 blob {blob}\tuser.py\x00100644 blob {blob}\t{decomposed}\0");
        let base = repo
            .run(&["mktree", "-z"], input(entries.as_bytes()))
            .expect("tree");
        let base = ascii_line(&base.stdout);
        assert_eq!(names(&base), ["user.py", decomposed]);

        fs::rename(source.join("user.py"), source.join("User.py")).expect("rename");
        assert_eq!(names(&base), ["User.py", decomposed]);
    }

    fn input(bytes: &[u8]) -> Run<'_> {
        Run {
            input: Some(bytes),
            ..Run::default()
        }
    }

    fn bare_canonical(root: &Path) -> Canonical {
        use super::super::runner::GitOptions;
        let git = Git::new(&root.join("gitconfig"), GitOptions::default()).expect("git");
        let bare = root.join("bare.git");
        git.run(
            &[
                "init",
                "--bare",
                "-q",
                "--template=",
                bare.to_str().expect("path"),
            ],
            &Run::default(),
        )
        .expect("init");
        Canonical::new(git, &bare)
    }

    fn mkfifo(path: &Path) {
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("path");
        // SAFETY: a nul-terminated path that lives through the call.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo");
    }

    #[test]
    fn git_written_paths_are_checked_by_kind_without_false_alarms() {
        let root = tempfile::tempdir().expect("temp dir");
        let repo = bare_canonical(root.path());
        let tree = repo.write_tree(&BTreeMap::new()).expect("empty tree");
        let commit = repo
            .commit_tree(&tree, &[], "c", Some(FIXED_DATE), None)
            .expect("commit");
        repo.set_ref("refs/heads/main", &commit).expect("main");
        let baseline = repo.integrity_baseline().expect("baseline");
        // git itself rewrites these as the manager works: no problem.
        repo.reclaim(&[], "now").expect("reclaim writes info/refs");
        repo.run(&["pack-refs", "--all"], Run::default())
            .expect("pack-refs");
        assert!(repo.path.join("info/refs").is_file());
        assert!(repo.path.join("objects/info/packs").is_file());
        assert!(repo.path.join("packed-refs").is_file());
        assert_eq!(
            repo.check_integrity(&baseline).expect("check"),
            Vec::<String>::new()
        );

        let packed = repo.path.join("packed-refs");
        let packed_text = fs::read(&packed).expect("packed-refs");
        fs::remove_file(&packed).expect("unlink");
        std::os::unix::fs::symlink("/elsewhere/packed-refs", &packed).expect("link");
        fs::remove_file(repo.path.join("info/refs")).expect("unlink");
        fs::create_dir(repo.path.join("info/refs")).expect("dir");
        std::os::unix::fs::symlink(
            "/elsewhere/graph",
            repo.path.join("objects/info/commit-graph"),
        )
        .expect("link");
        fs::create_dir_all(repo.path.join("reftable/sub")).expect("reftable");
        mkfifo(&repo.path.join("reftable/sub/tables.list"));
        assert_eq!(
            repo.check_integrity(&baseline).expect("check"),
            [
                "packed-refs: unexpected symlink",
                "info/refs: unexpected directory",
                "objects/info: unexpected symlink commit-graph",
                "reftable: unexpected special file sub/tables.list",
            ]
        );
        // Problems of the kind need no baseline: one taken now does not hide them.
        let now = repo.integrity_baseline().expect("baseline");
        assert_eq!(repo.check_integrity(&now).expect("check").len(), 4);

        fs::remove_file(&packed).expect("unlink");
        fs::write(&packed, packed_text).expect("packed-refs");
        fs::remove_dir(repo.path.join("info/refs")).expect("rmdir");
        fs::remove_file(repo.path.join("objects/info/commit-graph")).expect("unlink");
        fs::remove_dir_all(repo.path.join("reftable")).expect("rm");
        assert_eq!(
            repo.check_integrity(&baseline).expect("check"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_directory_that_cannot_be_listed_fails_the_fingerprint() {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return; // root lists any directory
        }
        let root = tempfile::tempdir().expect("temp dir");
        let repo = bare_canonical(root.path());
        let locked = repo.path.join("hooks/locked");
        fs::create_dir_all(&locked).expect("hooks");
        fs::write(locked.join("pre-commit"), "#!/bin/sh\n").expect("hook");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod");
        let got = repo.integrity_baseline();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("chmod");
        match got {
            Err(CanonicalError::Io(e)) => assert_eq!(e.raw_os_error(), Some(libc::EACCES)),
            other => panic!("an unlisted hooks directory passed: {other:?}"),
        }
    }

    #[test]
    fn a_file_over_the_cap_fails_the_fingerprint() {
        let root = tempfile::tempdir().expect("temp dir");
        let repo = bare_canonical(root.path());
        fs::create_dir(repo.path.join("hooks")).expect("hooks");
        let big = fs::File::create(repo.path.join("hooks/big")).expect("file");
        big.set_len(FINGERPRINT_MAX_BYTES).expect("size");
        let at_cap = repo
            .integrity_baseline()
            .expect("a file of the cap is read");
        assert!(
            at_cap["hooks"]["big"]
                .as_str()
                .is_some_and(|f| f.starts_with("sha256:"))
        );
        big.set_len(FINGERPRINT_MAX_BYTES + 1).expect("size");
        match repo.check_integrity(&at_cap) {
            Err(CanonicalError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::FileTooLarge),
            other => panic!("a file over the cap passed: {other:?}"),
        }
    }

    /// A hook replaced by a link or a FIFO between the look and the read is neither read
    /// through the link nor waited on: the fingerprint fails instead (closed).
    #[test]
    fn a_hook_swapped_while_fingerprinted_is_not_followed_or_waited_on() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, mpsc};
        let root = tempfile::tempdir().expect("temp dir");
        let hooks = root.path().join("hooks");
        fs::create_dir(&hooks).expect("hooks");
        let target = root.path().join("target");
        fs::write(&target, "foreign").expect("target");
        let foreign = format!("sha256:{}", crate::hex::sha256("foreign"));
        let hook = hooks.join("pre-commit");
        fs::write(&hook, "own").expect("hook");
        let stop = Arc::new(AtomicBool::new(false));
        let swapper = {
            let (stop, tmp, hook) = (stop.clone(), root.path().join("tmp"), hook.clone());
            std::thread::spawn(move || {
                for i in 0usize.. {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    match i % 3 {
                        0 => fs::write(&tmp, "own").expect("file"),
                        1 => std::os::unix::fs::symlink(&target, &tmp).expect("link"),
                        _ => mkfifo(&tmp),
                    }
                    fs::rename(&tmp, &hook).expect("swap");
                }
            })
        };
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for _ in 0..2000 {
                if let Ok(Some(fp)) = dir_fingerprint(&hooks)
                    && fp.get("pre-commit") == Some(&foreign)
                {
                    let _ = tx.send(false);
                    return;
                }
            }
            let _ = tx.send(true);
        });
        let got = rx.recv_timeout(Duration::from_secs(60));
        stop.store(true, Ordering::Relaxed);
        swapper.join().expect("swapper");
        match got {
            Ok(true) => {}
            Ok(false) => panic!("a hook was read through a link"),
            Err(_) => panic!("the fingerprint waited on a FIFO"),
        }
    }

    #[test]
    fn temp_index_dirs_are_ones_the_sweep_knows() {
        let parent = tempfile::tempdir().expect("temp dir");
        let dir = tempfile::Builder::new()
            .prefix(&temp_index_prefix())
            .tempdir_in(parent.path())
            .expect("temp index dir");
        let name = dir
            .path()
            .file_name()
            .expect("name")
            .to_string_lossy()
            .into_owned();
        let caps = TEMP_INDEX.captures(&name).expect("the sweep pattern");
        assert_eq!(caps[1].parse::<u32>().ok(), Some(std::process::id()));
        // This process is alive, so its directory stays; a dead one's goes.
        let dead = parent.path().join("orch-idx-999999999-0123abcd-x");
        fs::create_dir(&dead).expect("dead dir");
        sweep_temp_indexes(parent.path());
        assert!(dir.path().is_dir());
        assert!(!dead.exists());
    }
}
