//! The git side of acceptance pins (`orch.acceptance`: `pin`, `preview_pin`, `load_pin`,
//! `build_start_tree`, `verify_hashes`; §3.1, §3.2 item 6, §8.1 item 3, §9.1 item 1).
//!
//! A pin is the base tree with only the acceptance-path files taken from the test card's
//! result tree, wrapped in a commit on top of the base commit. Its ref is created once by
//! compare-and-swap from "absent" and never moved. Git writes happen under the repository
//! lock; a caller that already holds it passes `None` for the lock timeout (the lock is not
//! re-entrant). Problems are values ([`PinError`], [`HashProblem`]); the Korean text is the
//! caller's (R5).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::time::Duration;

use super::{HashProblem, Pin, REGULAR_MODES, hash_problems, hashed_globs, pin_ref};
use crate::gitops::{
    BadGlob, Canonical, CanonicalError, GitError, Invalid, LockError, glob_text, matches_any,
};
use crate::pystr::py_repr;

/// Why a pin cannot be made, read or laid on a start tree.
#[derive(Debug)]
pub enum PinError {
    /// The card id is not a card id (the reference's `ValueError`).
    NotACardId(String),
    /// No acceptance paths were given (the reference's `ValueError`).
    NoPaths,
    /// No file under the acceptance paths would be pinned.
    NoFiles,
    /// The first (by path) pinned entry that is not a regular file.
    NotRegular(String),
    /// The card's pin ref already holds another commit (`PinExists`).
    Exists(String),
    /// The pinned files no longer match the record: the first problem.
    Mismatch {
        card_id: String,
        problem: HashProblem,
    },
    /// A pin's files are not intact on the start tree: the first problem.
    NotLaid {
        card_id: String,
        problem: HashProblem,
    },
    Lock(LockError),
    Canonical(CanonicalError),
}

impl PinError {
    /// The reference raises `ValueError` (not `PinError`) for these: a bad id, no paths, a
    /// bad glob, or a value git must not get (a card id with a final newline makes a ref
    /// name git refuses).
    #[must_use]
    pub fn is_value_error(&self) -> bool {
        matches!(
            self,
            Self::NotACardId(_)
                | Self::NoPaths
                | Self::Canonical(CanonicalError::Glob(_) | CanonicalError::Arg(_))
        )
    }
}

impl fmt::Display for PinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotACardId(t) => write!(f, "not a card id: {}", py_repr(t)),
            Self::NoPaths => f.write_str("acceptance_paths is empty"),
            Self::NoFiles => f.write_str("no acceptance test file to pin"),
            Self::NotRegular(p) => write!(f, "not a regular file under the acceptance paths: {p}"),
            Self::Exists(c) => write!(f, "the acceptance tests of {c} are pinned differently"),
            Self::Mismatch { card_id, problem } => {
                write!(
                    f,
                    "the pinned acceptance tests of {card_id} differ: {problem:?}"
                )
            }
            Self::NotLaid { card_id, problem } => write!(
                f,
                "the acceptance tests of {card_id} are not intact on the start tree: {problem:?}"
            ),
            Self::Lock(e) => e.fmt(f),
            Self::Canonical(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for PinError {}

impl From<LockError> for PinError {
    fn from(e: LockError) -> Self {
        Self::Lock(e)
    }
}

impl From<CanonicalError> for PinError {
    fn from(e: CanonicalError) -> Self {
        Self::Canonical(e)
    }
}

impl From<GitError> for PinError {
    fn from(e: GitError) -> Self {
        Self::Canonical(CanonicalError::Git(e))
    }
}

impl From<BadGlob> for PinError {
    fn from(e: BadGlob) -> Self {
        Self::Canonical(CanonicalError::Glob(e))
    }
}

/// What [`pin`] and [`preview_pin`] pin.
#[derive(Clone, Copy, Debug)]
pub struct PinInput<'a> {
    /// The `kind=test` card.
    pub card_id: &'a str,
    /// The commit the test card started from.
    pub base_commit: &'a str,
    /// The test card's collected result tree.
    pub test_result_tree: &'a str,
    /// Every acceptance glob of the test card.
    pub acceptance_paths: &'a [String],
    /// Take the repository lock for this long; `None`: the caller holds it.
    pub lock: Option<Duration>,
}

fn utf8_path(p: OsString) -> Result<String, CanonicalError> {
    p.into_string()
        .map_err(|raw| Invalid::NonUtf8Path(raw).into())
}

/// `pin_ref`, with the reference's message for a bad id.
fn checked_ref(card_id: &str) -> Result<String, PinError> {
    pin_ref(card_id).map_err(|_| PinError::NotACardId(card_id.to_owned()))
}

fn checked_paths(paths: &[String]) -> Result<Vec<String>, PinError> {
    if paths.is_empty() {
        return Err(PinError::NoPaths);
    }
    Ok(paths.to_vec())
}

fn hashes(
    canonical: &Canonical,
    tree: &str,
    globs: &[String],
) -> Result<BTreeMap<String, String>, PinError> {
    let mut out = BTreeMap::new();
    for (p, h) in canonical.file_hashes(tree, globs)? {
        let key = utf8_path(p)?;
        out.insert(key, h);
    }
    Ok(out)
}

/// (commit, tree) of a pin; the caller holds the repository lock.
fn pin_commit(
    canonical: &Canonical,
    base_commit: &str,
    test_result_tree: &str,
    paths: &[String],
) -> Result<(String, String), PinError> {
    let base = canonical.rev_parse(&format!("{base_commit}^{{commit}}"))?;
    let tree = canonical.overlay(&canonical.tree_of(&base)?, test_result_tree, paths)?;
    let mut any = false;
    let mut odd = None;
    for (p, e) in canonical.ls_tree(&tree)? {
        if !matches_any(&glob_text(&p), paths)? {
            continue;
        }
        let p = utf8_path(p)?;
        any = true;
        if odd.is_none() && !REGULAR_MODES.contains(&e.mode.as_str()) {
            odd = Some(p);
        }
    }
    if !any {
        return Err(PinError::NoFiles);
    }
    if let Some(p) = odd {
        return Err(PinError::NotRegular(p));
    }
    Ok((canonical.commit_for_tree(&tree, Some(&base))?, tree))
}

fn make(canonical: &Canonical, input: &PinInput<'_>, write_ref: bool) -> Result<Pin, PinError> {
    let git_ref = checked_ref(input.card_id)?;
    let paths = checked_paths(input.acceptance_paths)?;
    let _guard = input.lock.map(|t| canonical.lock(t)).transpose()?;
    let (commit, tree) = pin_commit(canonical, input.base_commit, input.test_result_tree, &paths)?;
    if write_ref
        && !canonical.update_ref_cas(&git_ref, &commit, None)?
        && canonical.ref_value(&git_ref)?.as_deref() != Some(commit.as_str())
    {
        return Err(PinError::Exists(input.card_id.to_owned()));
    }
    let file_hashes = hashes(canonical, &tree, &paths)?;
    Ok(Pin {
        card_id: input.card_id.to_owned(),
        git_ref,
        commit,
        tree,
        paths,
        file_hashes,
    })
}

/// Pin a test card's acceptance files (§3.1, after the red check of §3.2 item 6).
///
/// The pinned tree is the base tree with every path matching the acceptance paths taken
/// from the result tree (matching base files the result no longer has are dropped). The
/// commit is deterministic, so a retry after a crash makes the same one; a ref already
/// holding it is a no-op, any other value is [`PinError::Exists`].
///
/// # Errors
/// [`PinError`]: a bad id, no paths, nothing to pin, a pinned entry that is not a regular
/// file, another pin, the lock, or git.
pub fn pin(canonical: &Canonical, input: &PinInput<'_>) -> Result<Pin, PinError> {
    make(canonical, input, true)
}

/// The pin [`pin`] would make from these inputs, without its ref (DN-18): the build
/// preview at the red check runs on the start tree this pin gives. The commit object stays
/// unreferenced.
///
/// # Errors
/// As [`pin`], less [`PinError::Exists`].
pub fn preview_pin(canonical: &Canonical, input: &PinInput<'_>) -> Result<Pin, PinError> {
    make(canonical, input, false)
}

/// A [`Pin`] rebuilt from its ref and the hashes the DB recorded; `None` when not pinned.
/// Takes no lock.
///
/// # Errors
/// [`PinError::Mismatch`] when the pinned files no longer match the record (an integrity
/// problem, §7.1), or a bad id, no paths, or git.
pub fn load_pin(
    canonical: &Canonical,
    card_id: &str,
    acceptance_paths: &[String],
    file_hashes: &BTreeMap<String, String>,
) -> Result<Option<Pin>, PinError> {
    let git_ref = checked_ref(card_id)?;
    let paths = checked_paths(acceptance_paths)?;
    let Some(commit) = canonical.ref_value(&git_ref)? else {
        return Ok(None);
    };
    let tree = canonical.tree_of(&commit)?;
    if let Some(problem) = verify_hashes(canonical, &tree, file_hashes, Some(&paths))?
        .into_iter()
        .next()
    {
        return Err(PinError::Mismatch {
            card_id: card_id.to_owned(),
            problem,
        });
    }
    Ok(Some(Pin {
        card_id: card_id.to_owned(),
        git_ref,
        commit,
        tree,
        paths,
        file_hashes: file_hashes.clone(),
    }))
}

/// The base tree with each pin's files laid over it, only under its paths (§3.1): a build
/// attempt's start tree, and the tree the merge queue measures the build change against
/// (§9.1 item 1). The result is checked against every pin's hashes, outside the lock.
///
/// # Errors
/// [`PinError::NotLaid`] for overlapping or corrupted pins, the lock, or git.
pub fn build_start_tree(
    canonical: &Canonical,
    base_commit: &str,
    pins: &[Pin],
    lock: Option<Duration>,
) -> Result<String, PinError> {
    let tree = {
        let _guard = lock.map(|t| canonical.lock(t)).transpose()?;
        let mut tree =
            canonical.tree_of(&canonical.rev_parse(&format!("{base_commit}^{{commit}}"))?)?;
        for p in pins {
            tree = canonical.overlay(&tree, &p.commit, &p.paths)?;
        }
        tree
    };
    for p in pins {
        if let Some(problem) = verify_hashes(canonical, &tree, &p.file_hashes, Some(&p.paths))?
            .into_iter()
            .next()
        {
            return Err(PinError::NotLaid {
                card_id: p.card_id.clone(),
                problem,
            });
        }
    }
    Ok(tree)
}

/// Problems when `tree` does not carry the pinned files ([`hash_problems`]); empty: intact.
///
/// # Errors
/// A bad revision or glob, or git failed.
pub fn verify_hashes(
    canonical: &Canonical,
    tree: &str,
    expected: &BTreeMap<String, String>,
    acceptance_paths: Option<&[String]>,
) -> Result<Vec<HashProblem>, CanonicalError> {
    let globs = hashed_globs(expected, acceptance_paths);
    let mut entries = Vec::new();
    for (p, e) in canonical.ls_tree(tree)? {
        match p.into_string() {
            Ok(s) => entries.push((s, e.mode)),
            Err(raw) => {
                let display = glob_text(&raw);
                if expected.contains_key(display.as_ref())
                    || (!globs.is_empty() && matches_any(&display, &globs)?)
                {
                    return Err(Invalid::NonUtf8Path(raw).into());
                }
            }
        }
    }
    let mut actual = BTreeMap::new();
    if !globs.is_empty() {
        for (p, h) in canonical.file_hashes(tree, &globs)? {
            let key = utf8_path(p)?;
            actual.insert(key, h);
        }
    }
    Ok(hash_problems(
        &entries,
        &actual,
        expected,
        acceptance_paths,
    )?)
}
