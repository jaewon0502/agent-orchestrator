//! What the manager checks before it hands a value to git, and the ids it computes itself,
//! from `src/orch/gitops.py`: commit identities, object ids, revisions, ref names, attempt
//! ids, tree paths, the `git version` line and [`content_id`].

use std::sync::LazyLock;

use regex::Regex;
use regex::bytes::Regex as BytesRegex;
use sha2::{Digest, Sha256};

use crate::casefold::casefold;
use crate::pystr::py_space;

/// A git version as `(major, minor, patch)`. A component too large for `u64` reads as
/// `u64::MAX`; the reference keeps it whole, which only changes how such a version prints.
pub type GitVersion = (u64, u64, u64);

/// `merge-tree --write-tree`. The design names 2.38; `--merge-base` needs 2.40, and older
/// git falls back to the computed merge base.
pub const MIN_GIT_VERSION: GitVersion = (2, 38, 0);
/// `merge-tree --merge-base=<commit>`.
pub const MERGE_BASE_OPTION_VERSION: GitVersion = (2, 40, 0);
/// `patch-id --verbatim` (whitespace kept). Older git has only `--stable`.
pub const PATCH_ID_VERBATIM_VERSION: GitVersion = (2, 40, 0);

/// Fallback author and committer of the manager's commits.
pub const MANAGER_NAME: &str = "agent-orchestrator";
pub const MANAGER_EMAIL: &str = "orch@localhost";
/// Date of commits that only wrap a tree, so the same tree and parent give the same commit.
pub const FIXED_DATE: &str = "1000000000 +0000";

pub const SOURCE_PREFIX: &str = "refs/remotes/source/";
pub const WIP_PREFIX: &str = "refs/orch/wip/";
pub const IMPORT_PREFIX: &str = "refs/orch/import/";
pub const BUNDLE_TMP_PREFIX: &str = "refs/orch/bundle/";
/// Ref namespaces the manager itself writes; any other one is an integrity problem.
pub const MANAGED_REF_NAMESPACES: &[&str] = &["refs/heads", "refs/remotes", "refs/orch"];

/// Scheme tag of [`content_id`], so ids of a later normalization never equal these.
pub const CONTENT_ID_SCHEME: &str = "c1";

static IDENTITY_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9][A-Za-z0-9 ._-]{0,63}\z").expect("static regex"));
static IDENTITY_EMAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A[A-Za-z0-9._+-]{1,64}@[A-Za-z0-9.-]{1,190}\z").expect("static regex")
});
static OID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A(?:[0-9a-f]{40}|[0-9a-f]{64})\z").expect("static regex"));
static REF_BAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\x00-\x20\x7f~^:?*\[\\]").expect("static regex"));
static ATTEMPT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9][A-Za-z0-9_-]{0,63}\z").expect("static regex"));
static VERSION: LazyLock<BytesRegex> = LazyLock::new(|| {
    BytesRegex::new(r"(?-u)git version ([0-9]+)\.([0-9]+)(?:\.([0-9]+))?").expect("static regex")
});

/// Author and committer of the manager's commits (`GIT_AUTHOR_*`, `GIT_COMMITTER_*`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitIdentity {
    name: String,
    email: String,
}

/// The name or email cannot be put in a commit as it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BadIdentity {
    pub name: String,
    pub email: String,
}

impl CommitIdentity {
    /// Refuses a name or email outside the plain characters a commit header takes safely.
    pub fn new(name: &str, email: &str) -> Result<Self, BadIdentity> {
        if IDENTITY_NAME.is_match(name) && IDENTITY_EMAIL.is_match(email) {
            Ok(Self {
                name: name.to_owned(),
                email: email.to_owned(),
            })
        } else {
            Err(BadIdentity {
                name: name.to_owned(),
                email: email.to_owned(),
            })
        }
    }

    /// The name and address a person gave git, in any script. `None` for one that a commit
    /// header cannot hold as it is.
    #[must_use]
    pub fn person(name: &str, email: &str) -> Option<Self> {
        let fits = |s: &str| {
            s.len() <= 256
                && s.chars().any(char::is_alphanumeric)
                && !s.chars().any(|c| c.is_control() || matches!(c, '<' | '>'))
        };
        let (name, email) = (name.trim(), email.trim());
        (fits(name) && fits(email)).then(|| Self {
            name: name.to_owned(),
            email: email.to_owned(),
        })
    }

    /// [`MANAGER_NAME`] and [`MANAGER_EMAIL`].
    #[must_use]
    pub fn manager() -> Self {
        Self {
            name: MANAGER_NAME.to_owned(),
            email: MANAGER_EMAIL.to_owned(),
        }
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn email(&self) -> &str {
        &self.email
    }

    /// The author and committer variables of a commit, with `date` for both when given.
    #[must_use]
    pub fn env(&self, date: Option<&str>) -> Vec<(&'static str, String)> {
        let mut env = vec![
            ("GIT_AUTHOR_NAME", self.name.clone()),
            ("GIT_AUTHOR_EMAIL", self.email.clone()),
            ("GIT_COMMITTER_NAME", self.name.clone()),
            ("GIT_COMMITTER_EMAIL", self.email.clone()),
        ];
        if let Some(d) = date {
            env.push(("GIT_AUTHOR_DATE", d.to_owned()));
            env.push(("GIT_COMMITTER_DATE", d.to_owned()));
        }
        env
    }
}

/// Which kind of positional argument was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgKind {
    /// Not a full 40- or 64-digit lower-case object id.
    Oid,
    /// Empty, an option, or holds whitespace or a control character.
    Rev,
    /// Not a full ref name under `refs/` that `git check-ref-format` would take.
    Ref,
    /// Not an attempt id.
    AttemptId,
}

/// A value that must not reach git as a positional argument.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BadArg {
    pub kind: ArgKind,
    pub value: String,
}

impl std::fmt::Display for BadArg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = match self.kind {
            ArgKind::Oid => "not a full object id",
            ArgKind::Rev => "bad revision",
            ArgKind::Ref => "bad ref name",
            ArgKind::AttemptId => "bad attempt id",
        };
        write!(f, "{what}: {}", crate::pystr::py_repr(&self.value))
    }
}

impl std::error::Error for BadArg {}

fn bad(kind: ArgKind, value: &str) -> BadArg {
    BadArg {
        kind,
        value: value.to_owned(),
    }
}

/// A full object id.
pub fn check_oid(oid: &str) -> Result<&str, BadArg> {
    if OID.is_match(oid) {
        Ok(oid)
    } else {
        Err(bad(ArgKind::Oid, oid))
    }
}

/// A revision for a positional argument: never an option, no whitespace or control
/// character.
pub fn check_rev(rev: &str) -> Result<&str, BadArg> {
    if rev.is_empty()
        || rev.starts_with('-')
        || rev
            .chars()
            .any(|c| py_space(c) || c < '\x20' || c == '\x7f')
    {
        return Err(bad(ArgKind::Rev, rev));
    }
    Ok(rev)
}

/// A full ref name under `refs/`, by git's `check-ref-format` rules.
pub fn check_ref(r: &str) -> Result<&str, BadArg> {
    let shape_ok = r.starts_with("refs/")
        && !r.ends_with('/')
        && !r.ends_with('.')
        && !r.contains("//")
        && !r.contains("..")
        && !r.contains("@{")
        && !REF_BAD.is_match(r);
    let parts_ok = || {
        r.split('/')
            .all(|c| !c.is_empty() && !c.starts_with('.') && !c.ends_with(".lock"))
    };
    if shape_ok && parts_ok() {
        Ok(r)
    } else {
        Err(bad(ArgKind::Ref, r))
    }
}

/// An attempt id, as it appears in wip and import refs.
pub fn check_attempt_id(id: &str) -> Result<&str, BadArg> {
    if ATTEMPT.is_match(id) {
        Ok(id)
    } else {
        Err(bad(ArgKind::AttemptId, id))
    }
}

/// A tree path holds a component no valid tree can hold: empty, `.`, `..`, a NUL, or
/// `.git` in any letter case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnsafeTreePath(pub String);

/// The components of a tree path.
pub fn tree_path_parts(path: &str) -> Result<Vec<&str>, UnsafeTreePath> {
    let parts: Vec<&str> = path.split('/').collect();
    for comp in &parts {
        if matches!(*comp, "" | "." | "..") || comp.contains('\0') || casefold(comp) == ".git" {
            return Err(UnsafeTreePath(path.to_owned()));
        }
    }
    Ok(parts)
}

/// The version in `git version` output, or `None` when there is none.
#[must_use]
pub fn parse_git_version(text: &[u8]) -> Option<GitVersion> {
    let caps = VERSION.captures(text)?;
    let num = |i: usize| {
        caps.get(i).map_or(0, |m| {
            // ASCII digits only, so the text is valid UTF-8.
            std::str::from_utf8(m.as_bytes())
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(u64::MAX)
        })
    };
    Some((num(1), num(2), num(3)))
}

/// `2.43.0`.
#[must_use]
pub fn fmt_version(v: GitVersion) -> String {
    format!("{}.{}.{}", v.0, v.1, v.2)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffPart {
    None,
    Head,
    Hunk,
    Bin,
}

/// Identity of the change a diff makes, independent of the base it was made from: every
/// byte of the file headers, changed and context lines counts, but not the `index` lines
/// (blob ids) or the hunk headers (line numbers). A binary file counts by its new blob id.
/// Empty diff: `""`. Verdicts are matched on this rather than on `git patch-id`, so the id
/// does not depend on the git version.
#[must_use]
pub fn content_id(diff: &[u8]) -> String {
    if diff.is_empty() {
        return String::new();
    }
    let mut h = Sha256::new();
    let mut state = DiffPart::None;
    let mut new_blob: Vec<u8> = Vec::new();
    let lines: Vec<&[u8]> = diff.split(|&b| b == b'\n').collect();
    let last = lines.len() - 1;
    for (i, &line) in lines.iter().enumerate() {
        let end: &[u8] = if i < last { b"\n" } else { b"" };
        let mut out: Vec<u8> = line.to_vec();
        if line.starts_with(b"diff --git ") {
            state = DiffPart::Head;
            new_blob.clear();
        } else if state == DiffPart::Bin {
            continue;
        } else if matches!(state, DiffPart::Head | DiffPart::Hunk) && line.starts_with(b"@@") {
            // Hunk lines start with " ", "+", "-" or "\": "@@" here is always a header.
            state = DiffPart::Hunk;
            out = b"@@".to_vec();
        } else if state == DiffPart::Head && line.starts_with(b"index ") {
            let rest = &line[6..];
            let after = match find(rest, b"..") {
                Some(p) => &rest[p + 2..],
                None => rest,
            };
            new_blob = after
                .split(|&b| b == b' ')
                .next()
                .unwrap_or_default()
                .to_vec();
            continue;
        } else if state == DiffPart::Head
            && (line.starts_with(b"GIT binary patch") || line.starts_with(b"Binary files "))
        {
            state = DiffPart::Bin;
            out = [b"binary ".as_slice(), &new_blob].concat();
        }
        h.update(&out);
        h.update(end);
    }
    format!("{CONTENT_ID_SCHEME}:{}", crate::hex::encode(&h.finalize()))
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_component_past_u64_reads_as_max() {
        let v = parse_git_version(b"git version 1.99999999999999999999999.3");
        assert_eq!(v, Some((1, u64::MAX, 3)));
    }

    #[test]
    fn a_persons_name_may_be_in_any_script_but_not_break_the_header() {
        let who = CommitIdentity::person(" 홍길동 ", "gildong@example.com").unwrap();
        assert_eq!((who.name(), who.email()), ("홍길동", "gildong@example.com"));
        for (name, email) in [
            ("", "a@b"),
            ("a", ""),
            ("a <b>", "a@b"),
            ("a", "a@b>"),
            ("a\nb", "a@b"),
            ("...", "a@b"),
        ] {
            assert_eq!(
                CommitIdentity::person(name, email),
                None,
                "{name:?} {email:?}"
            );
        }
    }

    #[test]
    fn manager_identity_passes_its_own_check() {
        assert_eq!(
            CommitIdentity::new(MANAGER_NAME, MANAGER_EMAIL),
            Ok(CommitIdentity::manager())
        );
    }
}
