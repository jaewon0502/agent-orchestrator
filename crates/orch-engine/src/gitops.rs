//! The manager's git layer, `src/orch/gitops.py`: the runner every git command goes
//! through ([`Git`], [`Git::stream`]), the checks on what reaches it as an argument,
//! [`content_id`], the canonical repository's plumbing ([`Canonical`]), and the path globs (`path_matches`, `matches_any`): the dialect git trees, pins and merge
//! candidates are filtered with.
//!
//! About the globs:
//! It differs from the card dialect of [`crate::protected`]: `**` as the last segment
//! matches one or more characters of any kind (`a/**` does not match `a`), `**` elsewhere
//! zero or more whole segments, and a glob that is empty, absolute or has an empty, `.` or
//! `..` segment is refused. `*` and `?` stay inside one segment, a trailing `/` means `/**`,
//! every other character is literal, and letter case counts.

/// File modes in a git tree.
pub const FILE_MODE: &str = "100644";
pub const EXEC_MODE: &str = "100755";
pub const SYMLINK_MODE: &str = "120000";
pub const GITLINK_MODE: &str = "160000";

mod blobhash;
mod canonical;
mod check;
mod killed;
mod lock;
#[cfg(test)]
pub(crate) mod lure;
mod runner;
mod spelling;
mod stream;
mod worktree;

pub use blobhash::{BlobHasher, ObjectFormat, blob_id};
pub use canonical::{
    BlobText, Canonical, CanonicalError, Change, CollectOpts, DEFAULT_RECLAIM_EXPIRE,
    DEFAULT_TEXT_LIMIT, INTEGRITY_DIRS, INTEGRITY_FILES, Invalid, MergeResult, NumStat, PathFilter,
    TEMP_INDEX_PREFIX, TreeEntry, glob_text, sweep_temp_indexes,
};
pub use stream::{GitPipe, Stream};
pub use worktree::{
    CollectError, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_FILES, DEFAULT_MAX_NEW_BYTES,
    DEFAULT_MAX_READ_BYTES, FAST_IMPORT_UNPACK_LIMIT, IGNORE_CHECK_MAX_FILES, LIST_TIMEOUT,
    MAX_LIST_BYTES, SnapshotError, SnapshotResult, TYPE_CHANGE_TRIES, UNCOLLECTED_MAX_PATHS,
    UNCOLLECTED_SKIP_DIRS, UNCOLLECTED_WALK_MAX, UNTRACKED_EXCLUDES, Uncollected, WipSnapshot,
    glob_root, safe_extract_tar,
};

pub use check::{
    ArgKind, BUNDLE_TMP_PREFIX, BadArg, BadIdentity, CONTENT_ID_SCHEME, CommitIdentity, FIXED_DATE,
    GitVersion, IMPORT_PREFIX, MANAGED_REF_NAMESPACES, MANAGER_EMAIL, MANAGER_NAME,
    MERGE_BASE_OPTION_VERSION, MIN_GIT_VERSION, PATCH_ID_VERBATIM_VERSION, SOURCE_PREFIX,
    UnsafeTreePath, WIP_PREFIX, check_attempt_id, check_oid, check_ref, check_rev, content_id,
    fmt_version, parse_git_version, tree_path_parts,
};
pub use lock::{
    DEFAULT_LOCK_TIMEOUT, LOCK_POLL, LockError, RepoLock, lock_path_for, repo_lock, repo_lock_with,
};
pub use runner::{
    DEFAULT_PATH, DEFAULT_TIMEOUT, Git, GitError, GitNote, GitOptions, GitResult, GitSetupError,
    KILL_WAIT, Run, SAFE_CONFIG, SLOW_TIMEOUT, STDERR_TAIL_CHARS, TRANSPORT_ENV, display_args,
    fmt_g,
};

/// The glob is not a repo-relative glob of this dialect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BadGlob {
    pub glob: String,
    pub kind: BadGlobKind,
}

impl std::fmt::Display for BadGlob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let glob = crate::pystr::py_repr(&self.glob);
        match self.kind {
            BadGlobKind::NotRelative => write!(f, "glob must be repo-relative: {glob}"),
            BadGlobKind::BadSegment => write!(f, "bad glob segment in {glob}"),
        }
    }
}

impl std::error::Error for BadGlob {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadGlobKind {
    /// Empty, or starts with `/`.
    NotRelative,
    /// An empty, `.` or `..` segment.
    BadSegment,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tok {
    Lit(char),
    /// `?`: one character other than `/`.
    One,
    /// `*`: any run of characters other than `/`.
    Run,
    /// `**/` before the last segment: zero or more non-empty segments, each with its `/`.
    Segs,
    /// `**` as the last segment: one or more characters of any kind.
    Tail,
}

fn compile(glob: &str) -> Result<Vec<Tok>, BadGlob> {
    let bad = |kind| BadGlob {
        glob: glob.to_owned(),
        kind,
    };
    if glob.is_empty() || glob.starts_with('/') {
        return Err(bad(BadGlobKind::NotRelative));
    }
    let full = if glob.ends_with('/') {
        format!("{glob}**")
    } else {
        glob.to_owned()
    };
    let parts: Vec<&str> = full.split('/').collect();
    let mut out = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        if *part == "**" {
            out.push(if last { Tok::Tail } else { Tok::Segs });
            continue;
        }
        if matches!(*part, "" | "." | "..") {
            // The reference names the glob with its added `**`.
            return Err(BadGlob {
                glob: full.clone(),
                kind: BadGlobKind::BadSegment,
            });
        }
        let mut chars = part.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '*' => {
                    while chars.peek() == Some(&'*') {
                        chars.next();
                    }
                    out.push(Tok::Run);
                }
                '?' => out.push(Tok::One),
                c => out.push(Tok::Lit(c)),
            }
        }
        if !last {
            out.push(Tok::Lit('/'));
        }
    }
    Ok(out)
}

fn matches(path: &[char], toks: &[Tok]) -> bool {
    // memo[t * (n + 1) + i]: tokens from t match path from i to the end.
    let n = path.len();
    let mut memo: Vec<Option<bool>> = vec![None; (toks.len() + 1) * (n + 1)];
    fn go(path: &[char], toks: &[Tok], t: usize, i: usize, memo: &mut Vec<Option<bool>>) -> bool {
        let n = path.len();
        let at = t * (n + 1) + i;
        if let Some(v) = memo[at] {
            return v;
        }
        let res = match toks.get(t) {
            None => i == n,
            Some(Tok::Lit(c)) => i < n && path[i] == *c && go(path, toks, t + 1, i + 1, memo),
            Some(Tok::One) => i < n && path[i] != '/' && go(path, toks, t + 1, i + 1, memo),
            Some(Tok::Run) => {
                go(path, toks, t + 1, i, memo)
                    || (i < n && path[i] != '/' && go(path, toks, t, i + 1, memo))
            }
            Some(Tok::Tail) => i < n && go(path, toks, t + 1, n, memo),
            Some(Tok::Segs) => {
                if go(path, toks, t + 1, i, memo) {
                    true
                } else {
                    // One more segment: one or more non-`/` characters, then `/`.
                    let mut j = i;
                    while j < n && path[j] != '/' {
                        j += 1;
                    }
                    j > i && j < n && go(path, toks, t, j + 1, memo)
                }
            }
        };
        memo[at] = Some(res);
        res
    }
    go(path, toks, 0, 0, &mut memo)
}

/// `path` matches the repo-relative `glob`.
///
/// # Errors
/// [`BadGlob`] for a glob outside the dialect, whatever the path.
pub fn path_matches(path: &str, glob: &str) -> Result<bool, BadGlob> {
    let toks = compile(glob)?;
    let chars: Vec<char> = path.chars().collect();
    Ok(matches(&chars, &toks))
}

/// `path` matches one of `globs`, tried in order; a bad glob after a match is not looked at.
///
/// # Errors
/// [`BadGlob`] for the first bad glob reached.
pub fn matches_any<S: AsRef<str>>(path: &str, globs: &[S]) -> Result<bool, BadGlob> {
    for g in globs {
        if path_matches(path, g.as_ref())? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dialect() {
        let m = |p, g| path_matches(p, g).unwrap();
        assert!(m("a/b/c.py", "a/**"));
        assert!(!m("a", "a/**"));
        assert!(m("a/b", "a/"));
        assert!(m("a/b.py", "a/**/b.py"));
        assert!(m("a/x/y/b.py", "a/**/b.py"));
        assert!(!m("a/x/b.py", "a/*.py"));
        assert!(m("a\nb", "a?b"));
        assert!(!m("A.py", "a.py"));
        assert_eq!(
            path_matches("x", "a//b").unwrap_err().kind,
            BadGlobKind::BadSegment
        );
        assert_eq!(
            path_matches("x", "/a").unwrap_err().kind,
            BadGlobKind::NotRelative
        );
    }
}
