//! Building the merge candidate (the git half of `src/orch/mergeq.py`: `build_candidate`,
//! `build_e2e_candidate`, `with_verdict`, `verdict_patch_id`, `predict_conflicts`).
//!
//! Commit model (§3.1, §9.1 item 1): B is the main commit a build attempt started from,
//! `start_tree` is B's tree plus the pinned acceptance files, `result_tree` the collected
//! worker tree. `S = commit_for_tree(start_tree, B)`, `W = commit_for_tree(result_tree, S)`,
//! and the candidate tree is `merge-tree` with base B, ours the main now and theirs W. The
//! candidate commit has the current main as its only parent and a message of manager ids
//! only: `orch: <card id> <title>` and the `Orch-Card`, `Orch-Verdict` and `Orch-Attempt`
//! trailers.
//!
//! These functions only touch git, under the repository lock; they never open the DB, so
//! they may run in worker threads.
//!
//! The title is cleaned as `session.clean_text` cleans it, for any script: a Korean title
//! goes into the subject as it is. The trailers carry manager ids only.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use orch_contract::ids::{Kind, parse_id};
use regex::Regex;

use super::{Candidate, conflict_counts, sensitive_reason};
use crate::clean::clean_text;
use crate::gitops::{
    BadGlob, Canonical, CanonicalError, Change, CommitIdentity, DEFAULT_TEXT_LIMIT, GITLINK_MODE,
    GitError, LockError, Run, TreeEntry, content_id, glob_text, matches_any,
};
use crate::model::{Card, CardKind, kind_str};
use crate::protected::{
    glob_covers, is_package_json, is_pyproject, package_json_protected_change,
    pyproject_protected_change,
};
use crate::pystr::py_repr;

/// The branch candidates are built on.
pub const MAIN_REF: &str = "refs/heads/main";
/// The card title in the commit subject is cut to this many characters (P1a-DEFAULT).
pub const TITLE_MAX: usize = 72;

static OID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A(?:[0-9a-f]{40}|[0-9a-f]{64})\z").expect("static regex"));

/// What the reference refuses with `ValueError` before (or instead of) building.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// `build_candidate` on an end-to-end card.
    EndToEnd,
    /// A test card merges with its build card.
    TestAlone,
    /// A build card without acceptance globs.
    NoGlobs,
    /// A chore or plan card given acceptance globs.
    ChoreGlobs(CardKind),
    /// One of `own_globs` is not covered by `acceptance_globs`.
    OwnOutside,
    NotCardId(String),
    NotVerdictId(String),
    NotAttemptId(String),
    /// `build_e2e_candidate` on a card that is not end-to-end.
    NotEndToEnd,
    /// An end-to-end card with no acceptance globs.
    NoE2eGlobs,
    /// The card's acceptance tests are not pinned yet.
    NotPinned(String),
    /// The pinned files do not match the card's recorded hashes.
    HashMismatch(String),
    /// `with_verdict` on a candidate without a commit.
    NoCommit,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EndToEnd => f.write_str("end-to-end cards use build_e2e_candidate (\u{a7}3.1)"),
            Self::TestAlone => {
                f.write_str("a test card merges with its build card, not alone (\u{a7}3.1)")
            }
            Self::NoGlobs => f.write_str("a build card needs its acceptance globs (\u{a7}3.1)"),
            Self::ChoreGlobs(k) => write!(
                f,
                "{} cards have no acceptance tests (\u{a7}9.1 item 1)",
                kind_str(*k)
            ),
            Self::OwnOutside => f.write_str("own_globs must be among acceptance_globs"),
            Self::NotCardId(id) => write!(f, "not a card id: {}", py_repr(id)),
            Self::NotVerdictId(id) => write!(f, "not a verdict id: {}", py_repr(id)),
            Self::NotAttemptId(id) => write!(f, "not an attempt id: {}", py_repr(id)),
            Self::NotEndToEnd => f.write_str("not an end-to-end card"),
            Self::NoE2eGlobs => f.write_str("an end-to-end card needs acceptance globs"),
            Self::NotPinned(c) => write!(f, "{c}: acceptance tests are not pinned yet"),
            Self::HashMismatch(c) => write!(
                f,
                "{c}: pinned acceptance files do not match the recorded hashes"
            ),
            Self::NoCommit => f.write_str("candidate has no commit"),
        }
    }
}

/// Why a candidate was not built.
#[derive(Debug)]
pub enum CandidateError {
    Refused(Refused),
    /// The repository lock was busy past the timeout, or could not be taken.
    Lock(LockError),
    Canonical(CanonicalError),
}

impl fmt::Display for CandidateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(e) => e.fmt(f),
            Self::Lock(e) => e.fmt(f),
            Self::Canonical(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for CandidateError {}

impl From<Refused> for CandidateError {
    fn from(e: Refused) -> Self {
        Self::Refused(e)
    }
}

impl From<LockError> for CandidateError {
    fn from(e: LockError) -> Self {
        Self::Lock(e)
    }
}

impl From<CanonicalError> for CandidateError {
    fn from(e: CanonicalError) -> Self {
        Self::Canonical(e)
    }
}

impl From<GitError> for CandidateError {
    fn from(e: GitError) -> Self {
        Self::Canonical(CanonicalError::Git(e))
    }
}

impl From<BadGlob> for CandidateError {
    fn from(e: BadGlob) -> Self {
        Self::Canonical(CanonicalError::Glob(e))
    }
}

type Result<T, E = CandidateError> = std::result::Result<T, E>;

/// The ids written into the commit message, when, and who the commit is by.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stamp<'a> {
    pub verdict_id: Option<&'a str>,
    pub attempt_id: Option<&'a str>,
    /// Seconds since the epoch for the commit date; the clock when `None`.
    pub now: Option<f64>,
    /// Author and committer; the runner's when `None`.
    pub identity: Option<&'a CommitIdentity>,
}

/// What `build_candidate` builds from.
#[derive(Clone, Debug)]
pub struct BuildInput<'a> {
    pub card: &'a Card,
    pub base_commit: &'a str,
    pub start_tree: &'a str,
    pub result_tree: &'a str,
    /// AP(T): required for a build card, empty for chore and plan.
    pub acceptance_globs: &'a [String],
    /// The card's own part of AP(T); all of it when `None`.
    pub own_globs: Option<&'a [String]>,
    /// `head_sha` of the PASS the queue would reuse.
    pub judged_head: Option<&'a str>,
    pub main_ref: &'a str,
    pub stamp: Stamp<'a>,
    pub lock_timeout: Duration,
}

/// What `build_e2e_candidate` builds from.
#[derive(Clone, Debug)]
pub struct E2eInput<'a> {
    pub card: &'a Card,
    pub base_commit: &'a str,
    /// The pinned commit; `card.acceptance_ref` when `None`.
    pub acceptance_commit: Option<&'a str>,
    /// The card's `acceptance.paths` when `None`.
    pub acceptance_globs: Option<&'a [String]>,
    pub main_ref: &'a str,
    pub stamp: Stamp<'a>,
    pub lock_timeout: Duration,
}

fn path_str(p: &OsString) -> String {
    glob_text(p).into_owned()
}

/// Python's `$`: a final newline may follow.
fn is_id(text: &str, kind: Kind) -> bool {
    parse_id(text.strip_suffix('\n').unwrap_or(text), Some(kind)).is_ok()
}

fn check_ids(card: &Card, stamp: &Stamp<'_>) -> Result<(), Refused> {
    if !is_id(&card.id, Kind::Card) {
        return Err(Refused::NotCardId(card.id.clone()));
    }
    if let Some(v) = stamp.verdict_id.filter(|v| !is_id(v, Kind::Verdict)) {
        return Err(Refused::NotVerdictId(v.to_owned()));
    }
    if let Some(a) = stamp.attempt_id.filter(|a| !is_id(a, Kind::Attempt)) {
        return Err(Refused::NotAttemptId(a.to_owned()));
    }
    Ok(())
}

/// The stored card title as one clean line for a commit subject (§16.7 cleaning).
#[must_use]
pub fn one_line_title(title: &str) -> String {
    // Python's `str.split()`. Its whitespace differs from Rust's only in `\x1c`-`\x1f`,
    // control characters that cleaning has already removed.
    let mut flat = clean_text(title)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    // Count and cut in characters like the reference: cleaning turns `<` and `>` into
    // three-byte guillemets, so a byte cut could land inside one.
    if flat.chars().nth(TITLE_MAX).is_some() {
        let keep = flat
            .char_indices()
            .nth(TITLE_MAX - 1)
            .map_or(flat.len(), |(i, _)| i);
        flat.truncate(keep);
        flat.truncate(flat.trim_end().len());
        flat.push('\u{2026}');
    }
    flat
}

fn subject(card: &Card) -> String {
    let title = one_line_title(&card.spec.title);
    if title.is_empty() {
        format!("orch: {}", card.id)
    } else {
        format!("orch: {} {title}", card.id)
    }
}

/// A missing verdict or attempt is written as `none`, so the three trailers are always there.
fn message(subject: &str, card_id: &str, stamp: &Stamp<'_>) -> String {
    format!(
        "{subject}\n\nOrch-Card: {card_id}\nOrch-Verdict: {}\nOrch-Attempt: {}\n",
        stamp.verdict_id.unwrap_or("none"),
        stamp.attempt_id.unwrap_or("none")
    )
}

/// `@` makes git read a raw epoch even when it is small.
fn git_date(now: Option<f64>) -> String {
    let secs = now.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64())
    });
    // Python's int() truncates toward zero, as `as` does.
    #[allow(clippy::cast_possible_truncation)]
    let secs = secs as i64;
    format!("@{secs} +0000")
}

fn selected<S: AsRef<str>>(
    entries: BTreeMap<OsString, TreeEntry>,
    globs: &[S],
) -> Result<BTreeMap<OsString, TreeEntry>> {
    let mut out = BTreeMap::new();
    for (p, e) in entries {
        if matches_any(&glob_text(&p), globs)? {
            out.insert(p, e);
        }
    }
    Ok(out)
}

/// `own` is one of `globs`, a literal path one of them matches, or a glob one of them covers.
fn within(own: &str, globs: &[String]) -> Result<bool> {
    if globs.iter().any(|g| g == own) {
        return Ok(true);
    }
    if !own.contains('*') && !own.contains('?') {
        return Ok(matches_any(own, globs)?);
    }
    Ok(globs.iter().any(|g| glob_covers(g, own, false)))
}

/// `protected.pyproject_protected_change` or `package_json_protected_change`.
type PartDiffers = fn(Option<&[u8]>, Option<&[u8]>) -> bool;

fn protected_part_changed(
    canonical: &Canonical,
    ch: &Change,
    differs: PartDiffers,
) -> Result<bool> {
    if ch.old_mode == GITLINK_MODE || ch.new_mode == GITLINK_MODE {
        return Ok(true);
    }
    let mut texts: Vec<Option<String>> = Vec::new();
    for blob in [&ch.old_blob, &ch.new_blob] {
        let Some(blob) = blob else {
            texts.push(None);
            continue;
        };
        let bt = canonical.blob_text(blob, DEFAULT_TEXT_LIMIT)?;
        if bt.truncated || bt.binary {
            // Cannot prove the protected part is untouched.
            return Ok(true);
        }
        texts.push(Some(bt.text));
    }
    Ok(differs(
        texts[0].as_deref().map(str::as_bytes),
        texts[1].as_deref().map(str::as_bytes),
    ))
}

/// Changed paths that are sensitive. Acceptance files are not counted here (P1a-DEFAULT:
/// other cards' acceptance tests reach main with every merge).
fn sensitive_hits(canonical: &Canonical, changes: &[Change]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for ch in changes {
        let path = path_str(&ch.path);
        let hit = sensitive_reason::<&str>(&path, &[]).is_some()
            || (is_pyproject(&path)
                && protected_part_changed(canonical, ch, pyproject_protected_change)?)
            || (is_package_json(&path)
                && protected_part_changed(canonical, ch, package_json_protected_change)?);
        if hit {
            out.push(path);
        }
    }
    Ok(out)
}

/// (patch-id, sha256 of the diff text, content id) of `tree_a -> tree_b`. A diff without
/// hunks gets `diff-sha256:<hex>` as its patch-id; an empty diff gives `("", sha256 of
/// nothing, "")`. Caller holds the lock.
fn patch_and_sha<S: AsRef<str>>(
    canonical: &Canonical,
    tree_a: &str,
    tree_b: &str,
    exclude: &[S],
) -> Result<(String, String, String)> {
    let diff = canonical.diff_text(tree_a, tree_b, exclude)?;
    let digest = crate::hex::sha256(&diff);
    if diff.is_empty() {
        return Ok((String::new(), digest, String::new()));
    }
    let mut pid = canonical.patch_id(&diff)?;
    if pid.is_empty() {
        pid = format!("diff-sha256:{digest}");
    }
    Ok((pid, digest, content_id(&diff)))
}

/// Verdict-time (patch-id, diff sha256) of a build change (§3.1, §9.1 item 3):
/// `diff(start_tree -> result_tree)` with the acceptance globs left out. Pass the globs given
/// to [`build_candidate`]. `lock` false when the caller already holds the (not re-entrant)
/// repository lock.
///
/// # Errors
/// The lock, a bad tree or glob, or git failed.
pub fn verdict_patch_id(
    canonical: &Canonical,
    start_tree: &str,
    result_tree: &str,
    acceptance_globs: &[String],
    lock: Option<Duration>,
) -> Result<(String, String)> {
    let _guard = lock.map(|t| canonical.lock(t)).transpose()?;
    let (pid, digest, _) = patch_and_sha(canonical, start_tree, result_tree, acceptance_globs)?;
    Ok((pid, digest))
}

fn is_ancestor(canonical: &Canonical, older: &str, newer: &str) -> Result<bool> {
    let res = canonical.run(
        &["merge-base", "--is-ancestor", older, newer],
        Run {
            ok: &[0, 1, 128],
            ..Run::default()
        },
    )?;
    Ok(res.returncode == 0)
}

/// The main commit a reusable PASS saw: its head's parent when that lies on main between B
/// and `main_old`, else B. Caller holds the lock.
fn judged_main(
    canonical: &Canonical,
    judged_head: Option<&str>,
    base: &str,
    main_old: &str,
) -> Result<String> {
    let Some(head) = judged_head.filter(|h| OID.is_match(h)) else {
        return Ok(base.to_owned());
    };
    let rev = format!("{head}^{{commit}}^1");
    let res = canonical.run(
        &["rev-parse", "--verify", "--quiet", &rev],
        Run {
            ok: &[0, 1, 128],
            ..Run::default()
        },
    )?;
    let parent = if res.returncode == 0 {
        String::from_utf8_lossy(res.stdout.trim_ascii()).into_owned()
    } else {
        String::new()
    };
    if parent.is_empty() || parent == base {
        return Ok(base.to_owned());
    }
    if is_ancestor(canonical, base, &parent)? && is_ancestor(canonical, &parent, main_old)? {
        return Ok(parent);
    }
    Ok(base.to_owned())
}

/// Build the single candidate commit of a build, chore or plan card on the current main
/// (§9.1 item 1). The theirs side takes the files under `own_globs` from `start_tree` (the
/// pinned ones) and the rest of AP(T) from B, so a worker edit of the card's tests never
/// rides along and another build card's tests never reach main with this card. A merge
/// conflict, or acceptance files that differ from the pinned ones after the merge, gives
/// `conflicts` and no commit. No ref is written.
///
/// `judged_head`: when it is a candidate judged fresh on a later main, main's changes are
/// measured from that main rather than from B.
///
/// # Errors
/// A refused input, the lock, or git failed.
pub fn build_candidate(canonical: &Canonical, input: &BuildInput<'_>) -> Result<Candidate> {
    let card = input.card;
    let spec = &card.spec;
    let globs = input.acceptance_globs;
    let own = input.own_globs.unwrap_or(globs);
    if spec.end_to_end {
        return Err(Refused::EndToEnd.into());
    }
    if spec.kind == CardKind::Test {
        return Err(Refused::TestAlone.into());
    }
    if spec.kind == CardKind::Build && own.is_empty() {
        return Err(Refused::NoGlobs.into());
    }
    if matches!(spec.kind, CardKind::Chore | CardKind::Plan) && !globs.is_empty() {
        return Err(Refused::ChoreGlobs(spec.kind).into());
    }
    for g in own {
        if !within(g, globs)? {
            return Err(Refused::OwnOutside.into());
        }
    }
    check_ids(card, &input.stamp)?;
    let subject = subject(card);
    let _guard = canonical.lock(input.lock_timeout)?;
    let main_old = canonical.rev_parse(input.main_ref)?;
    let base = canonical.rev_parse(&format!("{}^{{commit}}", input.base_commit))?;
    let start = canonical.tree_of(input.start_tree)?;
    let result = canonical.tree_of(input.result_tree)?;
    // P1a-DEFAULT: the card's acceptance files always come from start_tree (the pinned
    // ones); the rest of AP(T) from B.
    let mut theirs_tree = result;
    if !globs.is_empty() && own != globs {
        theirs_tree = canonical.overlay(&theirs_tree, &canonical.tree_of(&base)?, globs)?;
    }
    if !own.is_empty() {
        theirs_tree = canonical.overlay(&theirs_tree, &start, own)?;
    }
    let s_commit = canonical.commit_for_tree(&start, Some(&base))?;
    let w_commit = canonical.commit_for_tree(&theirs_tree, Some(&s_commit))?;
    let since = judged_main(canonical, input.judged_head, &base, &main_old)?;
    let judged_head = (since != base)
        .then(|| input.judged_head.map(str::to_owned))
        .flatten();
    let pinned = selected(canonical.ls_tree(&start)?, own)?;
    finish(
        canonical,
        &Finish {
            card,
            subject,
            main_ref: input.main_ref,
            main_old,
            base,
            since,
            judged_head,
            theirs: w_commit,
            exclude: globs,
            pin_globs: own,
            pinned,
            stamp: input.stamp,
        },
    )
}

/// The candidate of the goal's end-to-end acceptance card, merged alone (§3.1, §9.1 item
/// 1): B with the files under the globs taken from the pinned commit, checked against the
/// card's recorded hashes when it has them. Nothing is left out of the patch-id: the
/// acceptance files are the change. Call only when `e2e_gate` says ready.
///
/// # Errors
/// A refused input, the lock, or git failed.
pub fn build_e2e_candidate(canonical: &Canonical, input: &E2eInput<'_>) -> Result<Candidate> {
    let card = input.card;
    let spec = &card.spec;
    if !spec.end_to_end {
        return Err(Refused::NotEndToEnd.into());
    }
    let default_globs: &[String] = spec.acceptance.as_ref().map_or(&[], |a| &a.paths);
    let globs = input.acceptance_globs.unwrap_or(default_globs);
    if globs.is_empty() {
        return Err(Refused::NoE2eGlobs.into());
    }
    let pin = input
        .acceptance_commit
        .filter(|p| !p.is_empty())
        .or(card.acceptance_ref.as_deref().filter(|p| !p.is_empty()))
        .ok_or_else(|| Refused::NotPinned(card.id.clone()))?;
    check_ids(card, &input.stamp)?;
    let subject = subject(card);
    let _guard = canonical.lock(input.lock_timeout)?;
    let main_old = canonical.rev_parse(input.main_ref)?;
    let base = canonical.rev_parse(&format!("{}^{{commit}}", input.base_commit))?;
    let pinned_tree = canonical.tree_of(&canonical.rev_parse(&format!("{pin}^{{commit}}"))?)?;
    let theirs_tree = canonical.overlay(&canonical.tree_of(&base)?, &pinned_tree, globs)?;
    if !card.acceptance_hashes.is_empty() {
        let mut want = BTreeMap::new();
        for (p, h) in &card.acceptance_hashes {
            if matches_any(p, globs)? {
                want.insert(OsString::from(p), h.clone());
            }
        }
        let got = canonical.file_hashes(&theirs_tree, globs)?;
        if got != want {
            return Err(Refused::HashMismatch(card.id.clone()).into());
        }
    }
    let w_commit = canonical.commit_for_tree(&theirs_tree, Some(&base))?;
    let pinned = selected(canonical.ls_tree(&theirs_tree)?, globs)?;
    finish(
        canonical,
        &Finish {
            card,
            subject,
            main_ref: input.main_ref,
            main_old,
            since: base.clone(),
            base,
            judged_head: None,
            theirs: w_commit,
            exclude: &[],
            pin_globs: globs,
            pinned,
            stamp: input.stamp,
        },
    )
}

struct Finish<'a> {
    card: &'a Card,
    subject: String,
    main_ref: &'a str,
    main_old: String,
    base: String,
    /// Where main's own changes are measured from: B, or the main a reusable PASS saw.
    since: String,
    judged_head: Option<String>,
    theirs: String,
    exclude: &'a [String],
    pin_globs: &'a [String],
    pinned: BTreeMap<OsString, TreeEntry>,
    stamp: Stamp<'a>,
}

/// Merge theirs onto main (always with B as the base) and wrap the result. Caller holds the
/// lock.
fn finish(canonical: &Canonical, f: &Finish<'_>) -> Result<Candidate> {
    let main_tree = canonical.tree_of(&f.main_old)?;
    let moved = if f.since == f.main_old {
        Vec::new()
    } else {
        canonical.changes::<&str>(&canonical.tree_of(&f.since)?, &main_tree, &[])?
    };
    let context = &f.card.spec.context_files;
    let mut context_hits = Vec::new();
    if !context.is_empty() {
        for c in &moved {
            let p = path_str(&c.path);
            if matches_any(&p, context)? {
                context_hits.push(p);
            }
        }
    }
    let moved_sensitive = sensitive_hits(canonical, &moved)?;
    let mut cand = Candidate {
        card_id: f.card.id.clone(),
        end_to_end: f.card.spec.end_to_end,
        main_ref: f.main_ref.to_owned(),
        main_old: f.main_old.clone(),
        base_commit: f.base.clone(),
        tree: None,
        commit: None,
        conflicts: Vec::new(),
        patch_id: String::new(),
        diff_sha256: String::new(),
        content_id: String::new(),
        touched_context: !context_hits.is_empty(),
        context_hits,
        touched_sensitive: !moved_sensitive.is_empty(),
        sensitive_hits: moved_sensitive,
        card_sensitive: false,
        subject: f.subject.clone(),
        verdict_id: f.stamp.verdict_id.map(str::to_owned),
        attempt_id: f.stamp.attempt_id.map(str::to_owned),
        judged_head: f.judged_head.clone(),
        in_main: false,
    };
    let merged = canonical.merge_trees(&f.base, &f.main_old, &f.theirs)?;
    let mut conflicts: Vec<String> = merged.conflicts.iter().map(path_str).collect();
    if let Some(tree) = merged.tree.as_deref().filter(|_| !f.pin_globs.is_empty()) {
        // The acceptance files in the candidate must be exactly the pinned ones (§3.1); a
        // difference is reported as a conflict (P1a-DEFAULT: rework from the new main).
        let got = selected(canonical.ls_tree(tree)?, f.pin_globs)?;
        let mut paths: Vec<&OsString> = got.keys().chain(f.pinned.keys()).collect();
        paths.sort();
        paths.dedup();
        conflicts = paths
            .into_iter()
            .filter(|p| got.get(*p) != f.pinned.get(*p))
            .map(path_str)
            .collect();
    }
    let Some(tree) = merged.tree.filter(|_| conflicts.is_empty()) else {
        cand.conflicts = conflicts;
        return Ok(cand);
    };
    let (pid, digest, cid) = patch_and_sha(canonical, &main_tree, &tree, f.exclude)?;
    let own = canonical.changes(&main_tree, &tree, f.exclude)?;
    // P1a-DEFAULT: nothing outside the acceptance files -> no commit (never acceptance alone
    // on main). Otherwise one squash commit whose only parent is main_old.
    if !own.is_empty() {
        let msg = message(&f.subject, &f.card.id, &f.stamp);
        let date = git_date(f.stamp.now);
        cand.commit = Some(canonical.commit_tree(
            &tree,
            &[&f.main_old],
            &msg,
            Some(&date),
            f.stamp.identity,
        )?);
    }
    cand.patch_id = pid;
    cand.diff_sha256 = digest;
    cand.content_id = cid;
    cand.card_sensitive = !sensitive_hits(canonical, &own)?.is_empty();
    cand.in_main = tree == main_tree;
    cand.tree = Some(tree);
    Ok(cand)
}

/// The same candidate (tree and parent) committed again with a new `Orch-Verdict`, for a
/// candidate judged fresh (§9.1 item 3).
///
/// # Errors
/// No commit, a bad verdict id, the lock, or git failed.
pub fn with_verdict(
    canonical: &Canonical,
    candidate: &Candidate,
    verdict_id: &str,
    now: Option<f64>,
    identity: Option<&CommitIdentity>,
    lock_timeout: Duration,
) -> Result<Candidate> {
    let (Some(_), Some(tree)) = (&candidate.commit, &candidate.tree) else {
        return Err(Refused::NoCommit.into());
    };
    if !is_id(verdict_id, Kind::Verdict) {
        return Err(Refused::NotVerdictId(verdict_id.to_owned()).into());
    }
    let stamp = Stamp {
        verdict_id: Some(verdict_id),
        attempt_id: candidate.attempt_id.as_deref(),
        now,
        identity,
    };
    let msg = message(&candidate.subject, &candidate.card_id, &stamp);
    let commit = {
        let _guard = canonical.lock(lock_timeout)?;
        canonical.commit_tree(
            tree,
            &[&candidate.main_old],
            &msg,
            Some(&git_date(now)),
            identity,
        )?
    };
    Ok(Candidate {
        commit: Some(commit),
        verdict_id: Some(verdict_id.to_owned()),
        ..candidate.clone()
    })
}

/// `{card id: how many other queued changes touch one of its paths}` (§9.1 ordering), from
/// `(card id, start_tree, result_tree)` in the caller's order. Read-only git.
///
/// # Errors
/// A bad tree, or git failed.
pub fn predict_conflicts(
    canonical: &Canonical,
    changes: &[(String, String, String)],
) -> Result<Vec<(String, usize)>> {
    let mut paths = Vec::new();
    for (id, a, b) in changes {
        let set = canonical
            .changes::<&str>(a, b, &[])?
            .iter()
            .map(|c| path_str(&c.path))
            .collect();
        paths.push((id.clone(), set));
    }
    Ok(conflict_counts(&paths))
}

#[cfg(test)]
mod tests {
    use super::one_line_title;

    /// Expected values come from `orch.mergeq.one_line_title` under Python 3.13.
    #[test]
    fn titles_are_cut_in_characters_like_the_reference() {
        let a = |n| "a".repeat(n);
        let cases = [
            (
                format!("{}{}", a(60), "<".repeat(10)),
                format!("{}{}", a(60), "\u{2039}".repeat(10)),
            ),
            (
                format!("{}<<<<", a(70)),
                format!("{}\u{2039}\u{2026}", a(70)),
            ),
            ("<".repeat(80), format!("{}\u{2026}", "\u{2039}".repeat(71))),
            ("ab ".repeat(40), format!("{}ab\u{2026}", "ab ".repeat(23))),
            // Korean titles (Python 3.14): one line, Unicode spaces split, cut in characters.
            ("가".repeat(80), format!("{}\u{2026}", "가".repeat(71))),
            (
                "  메모\u{3000}정리 \n <초안>  ".to_owned(),
                "메모 정리 \u{2039}초안\u{203a}".to_owned(),
            ),
            (
                "가나 ".repeat(30),
                format!("{}가나\u{2026}", "가나 ".repeat(23)),
            ),
            ("x\u{1680}y".to_owned(), "x y".to_owned()),
        ];
        for (title, want) in cases {
            assert_eq!(one_line_title(&title), want, "{title}");
        }
    }
}
