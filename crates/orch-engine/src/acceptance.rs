//! `src/orch/acceptance.py` (§3.1, §8.1 item 3) less its import checks: the pin's ref name
//! and record, narrowing a pin to a build card's paths, the check that a tree carries the
//! pinned files, and with git making a pin ([`pin()`], [`preview_pin`]), reading it back
//! ([`load_pin`], [`verify_hashes`]) and laying pins on a start tree ([`build_start_tree`]).
//! The import checks over Python sources wait for PORTING.md open question 1.
//!
//! Problems are values ([`HashProblem`]); the Korean text is the caller's (R5).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use orch_contract::ids::{Kind, NotAnId, parse_id};

use crate::gitops::{BadGlob, EXEC_MODE, FILE_MODE, GITLINK_MODE, matches_any};

mod pin;
pub use pin::{PinError, PinInput, build_start_tree, load_pin, pin, preview_pin, verify_hashes};

pub const ACCEPTANCE_REF_PREFIX: &str = "refs/orch/acceptance/";

/// Modes a pinned acceptance file may have: a symlink or gitlink is refused.
pub const REGULAR_MODES: [&str; 2] = [FILE_MODE, EXEC_MODE];

/// `refs/orch/acceptance/<card_id>`.
///
/// The reference's id pattern also takes a final newline, which is kept in the ref as it
/// keeps it; digits are ASCII only.
///
/// # Errors
/// [`NotAnId`] when `card_id` is not a card id.
pub fn pin_ref(card_id: &str) -> Result<String, NotAnId> {
    parse_id(
        card_id.strip_suffix('\n').unwrap_or(card_id),
        Some(Kind::Card),
    )
    .map_err(|_| NotAnId {
        text: card_id.to_owned(),
        kind: Some(Kind::Card),
    })?;
    Ok(format!("{ACCEPTANCE_REF_PREFIX}{card_id}"))
}

/// One pinned acceptance-test set (§3.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pin {
    /// The test card.
    pub card_id: String,
    /// `refs/orch/acceptance/<card_id>`.
    pub git_ref: String,
    /// The base commit the test card started from.
    pub commit: String,
    pub tree: String,
    /// The acceptance globs the pin covers.
    pub paths: Vec<String>,
    /// sha256 of every pinned file, by path.
    pub file_hashes: BTreeMap<String, String>,
}

impl Pin {
    /// `Card::acceptance_hashes`' shape: (path, sha256) pairs sorted by path.
    #[must_use]
    pub fn hashes_record(&self) -> Vec<(String, String)> {
        self.file_hashes
            .iter()
            .map(|(p, h)| (p.clone(), h.clone()))
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NarrowError {
    /// No acceptance paths were given.
    NoPaths,
    BadGlob(BadGlob),
}

/// The part of `pin` under `acceptance_paths` (a build card's own paths within the test
/// card's). Several build cards may share one test card; each merges only its own tests.
///
/// # Errors
/// [`NarrowError`] for no paths, or a bad glob reached while matching.
pub fn narrow<S: AsRef<str>>(pin: &Pin, acceptance_paths: &[S]) -> Result<Pin, NarrowError> {
    if acceptance_paths.is_empty() {
        return Err(NarrowError::NoPaths);
    }
    let mut hashes = BTreeMap::new();
    for (p, h) in &pin.file_hashes {
        if matches_any(p, acceptance_paths).map_err(NarrowError::BadGlob)? {
            hashes.insert(p.clone(), h.clone());
        }
    }
    Ok(Pin {
        paths: acceptance_paths
            .iter()
            .map(|p| p.as_ref().to_owned())
            .collect(),
        file_hashes: hashes,
        ..pin.clone()
    })
}

/// Why a tree does not carry a pinned file, one per path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HashProblem {
    /// The pinned file is missing.
    Missing(String),
    /// It is not a regular file.
    NotRegular(String),
    /// Its content differs from the pin.
    Differs(String),
    /// A file under the acceptance paths that the pin does not have.
    Unpinned(String),
}

/// The globs whose files' hashes [`hash_problems`] needs: the acceptance paths, or else the
/// pinned paths themselves.
#[must_use]
pub fn hashed_globs<'a>(
    expected: &'a BTreeMap<String, String>,
    acceptance_paths: Option<&'a [String]>,
) -> Vec<&'a str> {
    match acceptance_paths {
        Some(a) => a.iter().map(String::as_str).collect(),
        None => expected.keys().map(String::as_str).collect(),
    }
}

/// Problems when a tree does not carry the pinned files (§8.1 item 3); empty: intact.
///
/// `entries` is the tree's listing (each path once, with its mode, in the listing's order), `actual` the
/// sha256 of the regular files under [`hashed_globs`]. Every expected path must be a
/// regular file with the recorded hash. With `acceptance_paths`, any other file (or
/// gitlink) under those globs is a problem too: an added test file could change what the
/// acceptance run collects. Problems on pinned files come first, by path, then the
/// unpinned files, by path.
///
/// # Errors
/// [`BadGlob`] when a gitlink is checked against a bad acceptance glob.
pub fn hash_problems(
    entries: &[(String, String)],
    actual: &BTreeMap<String, String>,
    expected: &BTreeMap<String, String>,
    acceptance_paths: Option<&[String]>,
) -> Result<Vec<HashProblem>, BadGlob> {
    let modes: HashMap<&str, &str> = entries
        .iter()
        .map(|(p, m)| (p.as_str(), m.as_str()))
        .collect();
    let mut out = Vec::new();
    for (path, hash) in expected {
        match modes.get(path.as_str()) {
            None => out.push(HashProblem::Missing(path.clone())),
            Some(m) if !REGULAR_MODES.contains(m) => {
                out.push(HashProblem::NotRegular(path.clone()))
            }
            Some(_) if actual.get(path) != Some(hash) => {
                out.push(HashProblem::Differs(path.clone()))
            }
            Some(_) => {}
        }
    }
    if let Some(globs) = acceptance_paths {
        let mut extra: BTreeSet<&str> = actual
            .keys()
            .filter(|p| !expected.contains_key(*p))
            .map(String::as_str)
            .collect();
        for (p, m) in entries {
            if m == GITLINK_MODE && matches_any(p, globs)? && !expected.contains_key(p) {
                extra.insert(p);
            }
        }
        out.extend(
            extra
                .into_iter()
                .map(|p| HashProblem::Unpinned(p.to_owned())),
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs() {
        assert_eq!(pin_ref("C00001").unwrap(), "refs/orch/acceptance/C00001");
        assert_eq!(
            pin_ref("C00001\n").unwrap(),
            "refs/orch/acceptance/C00001\n"
        );
        assert!(pin_ref("C1").is_err());
        assert!(pin_ref("M00001").is_err());
    }
}
