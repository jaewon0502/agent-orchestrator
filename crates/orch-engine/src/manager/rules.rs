//! Pure scheduling rules from `manager/repos.py` and `manager/schedule.py`.

use std::collections::{HashMap, HashSet};

use orch_store::work::StrikeRow;

use crate::acceptance::{self, NarrowError, Pin};
use crate::intake::same_test;
use crate::model::{Acceptance, Card, CardKind, CardState};
use crate::testfiles::runs_as_test;
use crate::{gitops, protected};

fn build_acceptance<'a>(card: &'a Card, test_card: &Card) -> Option<&'a Acceptance> {
    card.spec
        .acceptance
        .as_ref()
        .filter(|a| card.spec.kind == CardKind::Build && a.card == test_card.id)
}

/// The active builds that depend on this test card, in repository order.
#[must_use]
pub fn build_cards_of<'a>(test_card: &Card, repo_cards: &'a [Card]) -> Vec<&'a Card> {
    repo_cards
        .iter()
        .filter(|c| c.state != CardState::Cancelled && build_acceptance(c, test_card).is_some())
        .collect()
}

/// Placement and pin narrowing still need a cancelled sibling's paths.
/// Its test IDs and preview are inactive (checking.red_check_builds).
pub(super) fn red_check_builds<'a>(test: &Card, cards: &'a [Card]) -> Vec<&'a Card> {
    cards
        .iter()
        .filter(|c| build_acceptance(c, test).is_some())
        .collect()
}

fn test_acceptances<'a>(
    card: &'a Card,
    repo_cards: &'a [Card],
) -> impl Iterator<Item = &'a Acceptance> {
    std::iter::once(card)
        .chain(build_cards_of(card, repo_cards))
        .filter_map(|c| c.spec.acceptance.as_ref())
}

// As in dict.fromkeys, the first occurrence fixes each item's position.
fn unique<'a>(items: impl Iterator<Item = &'a String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items.filter(|&s| seen.insert(s)).cloned().collect()
}

/// AP(T) (§3.1): pin the card's own acceptance paths and its builds' paths together.
/// In the absence of either, pin the paths the test card owns.
#[must_use]
pub fn test_card_paths(card: &Card, repo_cards: &[Card]) -> Vec<String> {
    let paths = unique(test_acceptances(card, repo_cards).flat_map(|a| &a.paths));
    if paths.is_empty() {
        unique(card.spec.owns_paths.iter())
    } else {
        paths
    }
}

/// Every test id expected of this test card, including its own requirements.
#[must_use]
pub fn test_card_ids(card: &Card, repo_cards: &[Card]) -> Vec<String> {
    unique(test_acceptances(card, repo_cards).flat_map(|a| &a.test_ids))
}

/// Acceptance globs and test ids across the whole goal for static checks (§8.1).
#[must_use]
pub fn goal_acceptance(goal_cards: &[Card]) -> (Vec<String>, Vec<String>) {
    let active = goal_cards
        .iter()
        .filter(|c| c.state != CardState::Cancelled)
        .filter_map(|c| c.spec.acceptance.as_ref());
    (
        unique(active.clone().flat_map(|a| &a.paths)),
        unique(active.flat_map(|a| &a.test_ids)),
    )
}

/// A build also depends on its test card. A pinned dependency counts only for a
/// non-end-to-end test card (§3.1, §9.1).
#[must_use]
pub fn deps_ready(card: &Card, repo_cards: &[Card]) -> bool {
    let test = card
        .spec
        .acceptance
        .as_ref()
        .filter(|_| card.spec.kind == CardKind::Build)
        .map(|a| &a.card);
    card.spec.depends_on.iter().chain(test).all(|id| {
        repo_cards.iter().find(|c| &c.id == id).is_some_and(|dep| {
            dep.state == CardState::Merged
                || (dep.spec.kind == CardKind::Test
                    && !dep.spec.end_to_end
                    && dep.state == CardState::Pinned)
        })
    })
}

/// Does this merge or pin clear an open strike of the same lineage (§5, DN-30)?
/// Plan changes answer none. Legacy strikes and those whose card is gone can be
/// answered by any other card. A live sibling's tests must all be covered.
#[must_use]
pub fn answered(card: &Card, strike: &StrikeRow, repo_cards: &[Card]) -> bool {
    if card.spec.kind == CardKind::Plan {
        return false;
    }
    let Some(id) = &strike.card_id else {
        return true;
    };
    if id == &card.id {
        return true;
    }
    if card.spec.kind == CardKind::Build
        && !strike.test_ids.is_empty()
        && card.spec.acceptance.as_ref().is_some_and(|a| {
            strike
                .test_ids
                .iter()
                .all(|t| a.test_ids.iter().any(|b| same_test(b, t)))
        })
    {
        return true;
    }
    repo_cards
        .iter()
        .find(|c| &c.id == id)
        .is_none_or(|c| matches!(c.state, CardState::Merged | CardState::Cancelled))
}

/// The part of a test card's pin used at build start, checks, merge and recheck (§3.1).
/// Carry shared data and helpers, excluding unclaimed tests and every sibling build's
/// paths. Even a cancelled sibling may have red tests in the original pin.
///
/// # Errors
/// [`NarrowError`] for missing acceptance, no paths or an invalid glob.
pub fn build_card_pin(
    full: &Pin,
    card: &Card,
    test_card: &Card,
    repo_cards: &[Card],
) -> Result<Pin, NarrowError> {
    let own = &card
        .spec
        .acceptance
        .as_ref()
        .ok_or(NarrowError::NoPaths)?
        .paths;
    let others: Vec<&String> = repo_cards
        .iter()
        .filter(|c| c.id != card.id)
        .filter_map(|c| build_acceptance(c, test_card))
        .flat_map(|a| &a.paths)
        .collect();
    let mut extra = Vec::new();
    for g in test_card.spec.acceptance.iter().flat_map(|a| &a.paths) {
        if !full.paths.contains(g) || own.contains(g) {
            continue;
        }
        let mut under = Vec::new();
        for f in full.file_hashes.keys() {
            if gitops::path_matches(f, g).map_err(NarrowError::BadGlob)?
                && !gitops::matches_any(f, own).map_err(NarrowError::BadGlob)?
            {
                under.push(f.as_str());
            }
        }
        if !others
            .iter()
            .any(|o| protected::globs_may_overlap(g, o, true))
            && !under.iter().any(|f| runs_as_test(f))
        {
            extra.push(g.clone());
        } else {
            extra.extend(helper_globs(g, &under, &others));
        }
    }
    let mut paths = own.clone();
    paths.extend(unique(extra.iter()));
    acceptance::narrow(full, &paths)
}

fn parents(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(i, _)| &path[..i])
}

/// Cover helpers with the highest safe directories inside the test card's glob (T10).
/// If no such directory exists, only literal names without glob characters are safe.
fn helper_globs(glob: &str, under: &[&str], others: &[&String]) -> Vec<String> {
    let mut blocked = HashSet::new();
    let mut kept = Vec::new();
    for &file in under {
        if runs_as_test(file) || protected::matches_any(file, others, true) {
            blocked.extend(parents(file));
        } else {
            kept.push(file);
        }
    }

    let mut whole = HashMap::new();
    let mut out = Vec::new();
    for file in kept {
        let dir = parents(file).find(|&d| {
            *whole.entry(d).or_insert_with(|| {
                let pattern = format!("{d}/**");
                !blocked.contains(d)
                    && !d.contains(['*', '?'])
                    && protected::glob_covers(glob, &pattern, false)
                    && !others
                        .iter()
                        .any(|o| protected::globs_may_overlap(&pattern, o, true))
            })
        });
        if let Some(d) = dir {
            out.push(format!("{d}/**"));
        } else if !file.contains(['*', '?']) {
            out.push(file.to_owned());
        }
    }
    unique(out.iter())
}
