//! The merge queue's pure decisions (DESIGN.md §8.3, §8.5, §9.1); the reference is
//! `src/orch/mergeq.py`. The two-phase commit and its recovery are `orch-mergeq`.
//!
//! - [`build_candidate`], [`build_e2e_candidate`], [`with_verdict`], [`verdict_patch_id`],
//!   [`predict_conflicts`]: the candidate commit and its patch-id, in git (`candidate`).
//! - [`sensitive_reason`]: whether a path is a §8.3 sensitive path.
//! - [`reuse_decision`]: may a candidate reuse an earlier PASS, or must it be judged again.
//!   The verdicts it needs come through [`VerdictLookup`], asked in the reference's order.
//! - [`conflict_counts`]: the predicted conflicts of queued changes, from their paths.
//! - [`order_queue`], [`e2e_gate`], [`merge_blockers`]: queue order and what must merge first.
//!
//! Reasons are values ([`ReuseWhy`], [`GateWhy`]); the Korean text is the caller's (R5).
//! A merge id's number is read as the reference does, but from ASCII digits only and capped
//! at `u64::MAX`: the store issues them, and no issued id comes near either edge.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};

use orch_contract::ids::{Kind, parse_id};

use crate::casefold::casefold;
use crate::model::{Card, CardKind, CardState};
use crate::protected::is_protected;
use crate::sizing::Size;

mod candidate;

pub use candidate::{
    BuildInput, CandidateError, E2eInput, MAIN_REF, Refused, Stamp, TITLE_MAX, build_candidate,
    build_e2e_candidate, one_line_title, predict_conflicts, verdict_patch_id, with_verdict,
};

/// At most this many paths are named in a reason; the rest are counted.
pub const REASON_PATHS_MAX: usize = 5;

/// §8.3: a path is sensitive when any (folded) segment contains one of these words, when its
/// name starts with `.env`, or when it is a protected file.
pub const SENSITIVE_WORDS: &[&str] = &["auth", "billing", "payment", "migration", "migrate"];

/// Why `path` is a §8.3 sensitive path: a [`SENSITIVE_WORDS`] word, `env`, or the protected
/// reason; `None` when it is not. `pyproject.toml` is the caller's.
#[must_use]
pub fn sensitive_reason<S: AsRef<str>>(path: &str, acceptance_paths: &[S]) -> Option<&'static str> {
    let folded = casefold(path);
    let segs: Vec<&str> = folded.split('/').collect();
    if let Some(word) = SENSITIVE_WORDS
        .iter()
        .find(|w| segs.iter().any(|s| s.contains(*w)))
    {
        return Some(word);
    }
    if segs.last().is_some_and(|s| s.starts_with(".env")) {
        return Some("env");
    }
    is_protected(path, acceptance_paths)
}

// ---------------------------------------------------------------------------
// Candidates and reuse

/// One candidate merge commit on top of the current main (§9.1 item 1).
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub card_id: String,
    pub end_to_end: bool,
    pub main_ref: String,
    /// Main when the candidate was built: the compare-and-swap's expected value.
    pub main_old: String,
    /// B.
    pub base_commit: String,
    /// `None` when the merge conflicts.
    pub tree: Option<String>,
    /// `None` on conflict or when there is nothing to merge.
    pub commit: Option<String>,
    pub conflicts: Vec<String>,
    /// Queue-time patch-id of main to candidate, acceptance globs left out (empty when empty).
    pub patch_id: String,
    pub diff_sha256: String,
    /// The content id of the same diff, which verdicts are matched on (empty when empty).
    pub content_id: String,
    /// Main changed one of the card's `context_files` between B and `main_old`.
    pub touched_context: bool,
    pub context_hits: Vec<String>,
    /// Main changed a sensitive path (§8.3) between B and `main_old`.
    pub touched_sensitive: bool,
    pub sensitive_hits: Vec<String>,
    /// The card's own change touches a sensitive path.
    pub card_sensitive: bool,
    /// The commit message's first line.
    pub subject: String,
    pub verdict_id: Option<String>,
    pub attempt_id: Option<String>,
    /// `head_sha` of the PASS whose main the moved paths were measured from; `None`: from B.
    pub judged_head: Option<String>,
    /// The merged tree is main's own tree: everything is already on main.
    pub in_main: bool,
}

impl Candidate {
    #[must_use]
    pub fn ok(&self) -> bool {
        self.tree.is_some()
    }

    /// Merged cleanly but adds nothing to main (outside the acceptance files).
    #[must_use]
    pub fn empty(&self) -> bool {
        self.tree.is_some() && self.commit.is_none()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReuseCode {
    /// Same patch-id PASS, nothing relevant moved.
    Reuse,
    /// No merge-eligible PASS on this patch-id.
    FreshChanged,
    /// Main touched the card's `context_files`.
    FreshContext,
    /// Large or sensitive card and main touched a sensitive path.
    FreshSensitive,
    /// A FAIL is pinned to this patch-id (§8.5).
    BlockedFail,
    /// Nothing to merge.
    Empty,
    /// End-to-end card: only the §8.1 checks again (§3.1).
    ChecksOnly,
}

impl ReuseCode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reuse => "reuse",
            Self::FreshChanged => "fresh_changed",
            Self::FreshContext => "fresh_context",
            Self::FreshSensitive => "fresh_sensitive",
            Self::BlockedFail => "blocked_fail",
            Self::Empty => "empty",
            Self::ChecksOnly => "checks_only",
        }
    }
}

/// Why, as a value (the reference's Korean `reason_ko`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReuseWhy {
    /// Main already has the same content.
    AlreadyInMain,
    /// This change got a FAIL in that verdict.
    Failed(String),
    /// The end-to-end tests need only the deterministic checks again.
    ChecksOnly,
    /// The candidate's change differs from the judged one.
    ChangeDiffers,
    /// The PASS was given on another main than the one the moves were measured from.
    OtherMain,
    /// Main changed these context files (all of them; [`REASON_PATHS_MAX`] are named).
    Context(Vec<String>),
    /// Main changed these sensitive paths.
    Sensitive(Vec<String>),
    /// The PASS of the same change is reused.
    Reused(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reuse {
    pub code: ReuseCode,
    /// The PASS that may be reused.
    pub verdict_id: Option<String>,
    /// Judge the candidate before merging.
    pub needs_fresh_judge: bool,
    /// Must not merge this patch-id at all.
    pub blocked: bool,
    pub why: ReuseWhy,
    /// The verdict behind the decision when it is not reused (the FAIL, or the stale PASS).
    pub prior_verdict_id: Option<String>,
}

impl Reuse {
    /// The candidate may go on to the §8.1 recheck and the merge.
    #[must_use]
    pub fn may_merge(&self) -> bool {
        !self.blocked && !self.needs_fresh_judge
    }

    fn new(code: ReuseCode, why: ReuseWhy) -> Self {
        Self {
            code,
            verdict_id: None,
            needs_fresh_judge: false,
            blocked: false,
            why,
            prior_verdict_id: None,
        }
    }
}

/// A PASS found for the candidate's change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PassSeen {
    pub verdict_id: String,
    /// The head the PASS was given on.
    pub head_sha: String,
}

/// The two store reads [`reuse_decision`] makes, each only when the decision gets that far.
pub trait VerdictLookup {
    /// The id of the last FAIL any card of `card_id`'s lineage got on this change.
    fn last_lineage_fail(
        &mut self,
        card_id: &str,
        patch_id: &str,
        content_id: Option<&str>,
    ) -> Option<String>;
    /// A merge-eligible PASS of `card_id` on this change.
    fn pass(&mut self, card_id: &str, patch_id: &str, content_id: Option<&str>)
    -> Option<PassSeen>;
}

/// The candidate cannot be decided on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReuseRefused {
    /// The candidate belongs to another card.
    OtherCard,
    /// A conflicting candidate cannot be judged; it is recorded as a conflict.
    Conflicting,
}

/// May the candidate reuse an earlier PASS, or must it be judged again (§9.1 item 3, §8.5)?
///
/// A FAIL on the candidate's change blocks it. A PASS on the same change is reused unless
/// main touched the card's `context_files`, or the card is large or sensitive
/// (`effective_size` is the recomputed size) and main touched a sensitive path. The
/// end-to-end card needs only the §8.1 recheck.
///
/// # Errors
/// [`ReuseRefused`] for another card's candidate or a conflicting one.
pub fn reuse_decision(
    card: &Card,
    candidate: &Candidate,
    effective_size: Size,
    verdicts: &mut dyn VerdictLookup,
) -> Result<Reuse, ReuseRefused> {
    if candidate.card_id != card.id {
        return Err(ReuseRefused::OtherCard);
    }
    if !candidate.ok() {
        return Err(ReuseRefused::Conflicting);
    }
    if candidate.empty() {
        return Ok(Reuse {
            blocked: true,
            ..Reuse::new(ReuseCode::Empty, ReuseWhy::AlreadyInMain)
        });
    }
    let content_id = Some(candidate.content_id.as_str()).filter(|c| !c.is_empty());
    if let Some(fail) = verdicts.last_lineage_fail(&card.id, &candidate.patch_id, content_id) {
        return Ok(Reuse {
            blocked: true,
            prior_verdict_id: Some(fail.clone()),
            ..Reuse::new(ReuseCode::BlockedFail, ReuseWhy::Failed(fail))
        });
    }
    if card.spec.end_to_end {
        return Ok(Reuse::new(ReuseCode::ChecksOnly, ReuseWhy::ChecksOnly));
    }
    let Some(passed) = verdicts.pass(&card.id, &candidate.patch_id, content_id) else {
        return Ok(Reuse {
            needs_fresh_judge: true,
            ..Reuse::new(ReuseCode::FreshChanged, ReuseWhy::ChangeDiffers)
        });
    };
    let fresh = |code, why| Reuse {
        needs_fresh_judge: true,
        prior_verdict_id: Some(passed.verdict_id.clone()),
        ..Reuse::new(code, why)
    };
    if candidate
        .judged_head
        .as_ref()
        .is_some_and(|h| *h != passed.head_sha)
    {
        return Ok(fresh(ReuseCode::FreshChanged, ReuseWhy::OtherMain));
    }
    if candidate.touched_context {
        let hits = candidate.context_hits.clone();
        return Ok(fresh(ReuseCode::FreshContext, ReuseWhy::Context(hits)));
    }
    let big = effective_size == Size::Large || candidate.card_sensitive;
    if big && candidate.touched_sensitive {
        let hits = candidate.sensitive_hits.clone();
        return Ok(fresh(ReuseCode::FreshSensitive, ReuseWhy::Sensitive(hits)));
    }
    Ok(Reuse {
        verdict_id: Some(passed.verdict_id.clone()),
        ..Reuse::new(ReuseCode::Reuse, ReuseWhy::Reused(passed.verdict_id))
    })
}

/// For each queued change, how many other queued changes touch one of its paths (§9.1
/// ordering), in input order. P1a: path overlap, not a pairwise `merge-tree`.
#[must_use]
pub fn conflict_counts(paths: &[(String, HashSet<String>)]) -> Vec<(String, usize)> {
    paths
        .iter()
        .map(|(cid, mine)| {
            let n = paths
                .iter()
                .filter(|(other, theirs)| other != cid && !mine.is_disjoint(theirs))
                .count();
            (cid.clone(), n)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Queue order and gates

/// A queued merge row, as ordering needs it.
#[derive(Clone, Debug, PartialEq)]
pub struct QueuedMerge {
    /// `M1`.
    pub id: String,
    pub card_id: String,
    pub enqueued_at: f64,
}

/// A merge id's number; 0 when it is not one.
fn merge_number(merge_id: &str) -> u64 {
    // `^M(\d+)$` also takes a final newline.
    let text = merge_id.strip_suffix('\n').unwrap_or(merge_id);
    if let Ok((_, n)) = parse_id(text, Some(Kind::Merge)) {
        return n;
    }
    match text.strip_prefix('M') {
        Some(d)
            if !d.is_empty()
                && d.bytes().all(|b| b.is_ascii_digit())
                && d.bytes().any(|b| b != b'0') =>
        {
            u64::MAX
        }
        _ => 0,
    }
}

/// Build, chore and plan cards: the goal's work the end-to-end card waits for (§3.1).
fn changes_main(card: &Card) -> bool {
    card.spec.kind != CardKind::Test
}

struct Key<'a> {
    conflicts: usize,
    enqueued_at: f64,
    number: u64,
    id: &'a str,
}

impl Key<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.conflicts
            .cmp(&other.conflicts)
            .then(
                self.enqueued_at
                    .partial_cmp(&other.enqueued_at)
                    .unwrap_or(Ordering::Equal),
            )
            .then(self.number.cmp(&other.number))
            .then(self.id.cmp(other.id))
    }
}

/// A heap entry popped smallest first: (key, row id).
struct Entry<'a>(Key<'a>, &'a str);

impl PartialEq for Entry<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Entry<'_> {}
impl PartialOrd for Entry<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Entry<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reversed: `BinaryHeap` pops the largest.
        other.0.cmp(&self.0).then_with(|| other.1.cmp(self.1))
    }
}

/// The repo's queue in merge order (§9.1): dependencies first, then fewer predicted
/// conflicts, then age. A queued card goes after every queued card it depends on; a queued
/// end-to-end card goes after every queued card of its goal that changes main. Dependencies
/// outside the queue are not ordered here: [`merge_blockers`] says whether the head may merge.
/// `conflicts` is keyed by card id ([`conflict_counts`]). A NaN enqueue time compares as equal,
/// where the reference's heap order is undefined; the store never writes one.
#[must_use]
pub fn order_queue<'q>(
    queued: &'q [QueuedMerge],
    cards_by_id: &HashMap<String, Card>,
    conflicts: &HashMap<String, usize>,
) -> Vec<&'q QueuedMerge> {
    let mut by_card: HashMap<&str, &QueuedMerge> = HashMap::new();
    for r in queued {
        by_card.entry(r.card_id.as_str()).or_insert(r);
    }
    // Row id -> the row (the last of a repeated id, as a dict keeps it) and what it waits for.
    let mut by_id: HashMap<&str, &QueuedMerge> = HashMap::new();
    let mut order: Vec<&str> = Vec::new();
    let mut waiting: HashMap<&str, HashSet<&str>> = HashMap::new();
    for r in queued {
        if by_id.insert(r.id.as_str(), r).is_none() {
            order.push(r.id.as_str());
        }
        waiting.insert(r.id.as_str(), HashSet::new());
    }
    for r in queued {
        let Some(card) = cards_by_id.get(&r.card_id) else {
            continue;
        };
        let deps = waiting.get_mut(r.id.as_str()).expect("every row has a set");
        for dep in &card.spec.depends_on {
            if let Some(d) = by_card.get(dep.as_str())
                && d.id != r.id
            {
                deps.insert(d.id.as_str());
            }
        }
        if card.spec.end_to_end {
            for other in queued {
                let mine = cards_by_id.get(&other.card_id);
                if other.id != r.id
                    && mine.is_some_and(|oc| oc.goal_id == card.goal_id && changes_main(oc))
                {
                    deps.insert(other.id.as_str());
                }
            }
        }
    }
    let key = |r: &'q QueuedMerge| Key {
        conflicts: conflicts.get(&r.card_id).copied().unwrap_or(0),
        enqueued_at: r.enqueued_at,
        number: merge_number(&r.id),
        id: r.id.as_str(),
    };
    let mut heap: BinaryHeap<Entry<'q>> = order
        .iter()
        .filter(|rid| waiting[*rid].is_empty())
        .map(|&rid| Entry(key(by_id[rid]), rid))
        .collect();
    let mut out: Vec<&QueuedMerge> = Vec::new();
    let mut done: HashSet<&str> = HashSet::new();
    while let Some(Entry(_, rid)) = heap.pop() {
        if !done.insert(rid) {
            continue;
        }
        out.push(by_id[rid]);
        for &other in &order {
            let deps = waiting.get_mut(other).expect("every row has a set");
            if deps.remove(rid) && deps.is_empty() && !done.contains(other) {
                heap.push(Entry(key(by_id[other]), other));
            }
        }
    }
    // A dependency ring cannot pass intake; keep any leftovers in key order anyway.
    let mut rest: Vec<&QueuedMerge> = queued
        .iter()
        .filter(|r| !done.contains(r.id.as_str()))
        .collect();
    rest.sort_by(|a, b| key(a).cmp(&key(b)));
    out.extend(rest);
    out
}

/// Why the end-to-end card may or may not enter the queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateWhy {
    /// Its tests are not pinned yet.
    NotPinned,
    /// These cards are not merged yet.
    Waiting(Vec<String>),
    /// Every card of the goal is merged.
    Ready,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct E2EGate {
    pub ready: bool,
    /// Card ids that must merge first.
    pub waiting_on: Vec<String>,
    pub why: GateWhy,
}

/// The card is not the goal's end-to-end card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotEndToEnd;

/// May the goal's end-to-end card enter the merge queue now (§3.1, §9.1 item 1)?
///
/// Ready when its tests are pinned and every other card of the goal that changes main
/// (build, chore, plan) is merged. Cancelled cards are ignored; held or running ones keep it
/// waiting.
///
/// # Errors
/// [`NotEndToEnd`] for any other card.
pub fn e2e_gate<'c>(
    card: &Card,
    goal_cards: impl IntoIterator<Item = &'c Card>,
) -> Result<E2EGate, NotEndToEnd> {
    if !card.spec.end_to_end {
        return Err(NotEndToEnd);
    }
    let waiting: Vec<String> = goal_cards
        .into_iter()
        .filter(|c| {
            c.goal_id == card.goal_id
                && c.id != card.id
                && changes_main(c)
                && !matches!(c.state, CardState::Merged | CardState::Cancelled)
        })
        .map(|c| c.id.clone())
        .collect();
    let pinned = card.acceptance_ref.as_ref().is_some_and(|r| !r.is_empty())
        && matches!(
            card.state,
            CardState::Pinned | CardState::Queued | CardState::Merging
        );
    Ok(if !pinned {
        E2EGate {
            ready: false,
            waiting_on: waiting,
            why: GateWhy::NotPinned,
        }
    } else if !waiting.is_empty() {
        E2EGate {
            ready: false,
            waiting_on: waiting.clone(),
            why: GateWhy::Waiting(waiting),
        }
    } else {
        E2EGate {
            ready: true,
            waiting_on: Vec::new(),
            why: GateWhy::Ready,
        }
    })
}

/// Card ids that must merge before `card` may (§9.1); empty: free to merge.
///
/// A dependency must be merged, except a non-end-to-end test card, which counts once pinned
/// (its tests ride with the build). For the end-to-end card, every card of the goal that
/// changes main ([`e2e_gate`], over `cards` in their order). An unknown id blocks. `cards`
/// holds each id once.
#[must_use]
pub fn merge_blockers(card: &Card, cards: &[Card]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for dep_id in &card.spec.depends_on {
        let Some(dep) = cards.iter().find(|c| c.id == *dep_id) else {
            out.push(dep_id.clone());
            continue;
        };
        if dep.state == CardState::Merged {
            continue;
        }
        if dep.spec.kind == CardKind::Test && !dep.spec.end_to_end && dep.state == CardState::Pinned
        {
            continue;
        }
        out.push(dep_id.clone());
    }
    if let Ok(gate) = e2e_gate(card, cards) {
        out.extend(gate.waiting_on);
    }
    let mut seen = HashSet::new();
    out.retain(|id| seen.insert(id.clone()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_numbers() {
        assert_eq!(merge_number("M12"), 12);
        assert_eq!(merge_number("M3\n"), 3);
        assert_eq!(merge_number("M0"), 0);
        assert_eq!(merge_number("Mx"), 0);
        assert_eq!(merge_number("M99999999999999999999999"), u64::MAX);
        assert_eq!(merge_number("M00000000000000000000000"), 0);
    }

    #[test]
    fn sensitive_words_fold() {
        let none: &[&str] = &[];
        assert_eq!(sensitive_reason("src/OAuth/x.py", none), Some("auth"));
        assert_eq!(sensitive_reason("config/.env.local", none), Some("env"));
        assert_eq!(sensitive_reason("src/app.py", none), None);
    }
}
