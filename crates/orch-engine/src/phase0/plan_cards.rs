//! Cards from a plan preview (`PlanPreview`, DESIGN.md §25.4). A goal's launch and an accepted
//! replan of a held card (§25.5 U54) both make them here, so dependencies, lineages and first
//! states follow one rule.

use std::collections::{HashMap, HashSet};

use orch_contract::PlanCard;
use orch_store::work::{NewCard, insert_cards, insert_lineage, issue_id};
use orch_store::write::IdKind;
use orch_store::{StoreError, Transaction};
use serde_json::Value;

use crate::model::{CardSpec, kind_str};

/// What is wrong with the dependencies of a plan's cards.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DepsFault {
    DuplicateSlug,
    OnItself,
    Unknown,
    Cycle,
}

/// Check that every dependency names another card of the plan or one that `exists` knows, and
/// that the plan's cards do not wait for each other (§3.2).
pub(crate) fn check_deps(
    cards: &[PlanCard],
    exists: impl Fn(&str) -> bool,
) -> Result<(), DepsFault> {
    let mut index: HashMap<&str, usize> = HashMap::with_capacity(cards.len());
    for (i, card) in cards.iter().enumerate() {
        if index.insert(&card.slug, i).is_some() {
            return Err(DepsFault::DuplicateSlug);
        }
    }
    let mut edges = Vec::with_capacity(cards.len());
    for card in cards {
        let mut on = Vec::with_capacity(card.depends_on.len());
        for dep in &card.depends_on {
            if dep == &card.slug {
                return Err(DepsFault::OnItself);
            }
            match index.get(dep.as_str()) {
                Some(&i) => on.push(i),
                None if exists(dep) => {}
                None => return Err(DepsFault::Unknown),
            }
        }
        edges.push(on);
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Seen {
        No,
        Open,
        Done,
    }
    fn visit(node: usize, edges: &[Vec<usize>], seen: &mut [Seen]) -> Result<(), DepsFault> {
        seen[node] = Seen::Open;
        for &next in &edges[node] {
            match seen[next] {
                Seen::No => visit(next, edges, seen)?,
                Seen::Open => return Err(DepsFault::Cycle),
                Seen::Done => {}
            }
        }
        seen[node] = Seen::Done;
        Ok(())
    }
    let mut seen = vec![Seen::No; cards.len()];
    for node in 0..cards.len() {
        if seen[node] == Seen::No {
            visit(node, &edges, &mut seen)?;
        }
    }
    Ok(())
}

/// A card id no card has.
pub(crate) fn new_card_id(tx: &Transaction<'_>) -> Result<String, StoreError> {
    unused_id(tx, IdKind::Card, "SELECT 1 FROM cards WHERE id = ?1")
}

/// A lineage id no lineage has.
pub(crate) fn new_lineage_id(tx: &Transaction<'_>) -> Result<String, StoreError> {
    unused_id(tx, IdKind::Lineage, "SELECT 1 FROM lineages WHERE id = ?1")
}

fn unused_id(tx: &Transaction<'_>, kind: IdKind, taken: &str) -> Result<String, StoreError> {
    loop {
        let id = issue_id(tx, kind)?;
        if !tx.prepare(taken)?.exists([&id])? {
            return Ok(id);
        }
    }
}

/// Where a plan's cards go.
pub(crate) struct Place<'a> {
    pub goal_id: &'a str,
    pub repo_id: &'a str,
    /// The person starts them later: they are held instead of ready or waiting.
    pub held: bool,
    /// The paths of each zone of the confirmed design.
    pub zone_owns: &'a HashMap<String, Vec<String>>,
}

/// Store `cards` under `ids`, in the same order. Cards of one zone share a lineage and its
/// paths; a card without a zone gets its own. `existing` finds the card of a dependency
/// outside the plan. The dependencies passed [`check_deps`].
pub(crate) fn insert<'a>(
    tx: &Transaction<'_>,
    place: &Place<'_>,
    cards: &'a [PlanCard],
    ids: &'a [String],
    existing: impl Fn(&str) -> Option<&'a str>,
    now: f64,
) -> Result<(), StoreError> {
    struct Row {
        lineage: String,
        spec: Value,
        deps: Vec<String>,
    }
    let by_slug: HashMap<&str, &str> = cards
        .iter()
        .zip(ids)
        .map(|(card, id)| (card.slug.as_str(), id.as_str()))
        .collect();
    let mut zone_lineages: HashMap<&str, String> = HashMap::new();
    let mut rows = Vec::with_capacity(cards.len());
    for card in cards {
        let zone = card.zone_id.as_deref();
        let owns = zone
            .and_then(|z| place.zone_owns.get(z).cloned())
            .unwrap_or_default();
        let lineage = match zone.and_then(|z| zone_lineages.get(z)) {
            Some(id) => id.clone(),
            None => {
                let id = new_lineage_id(tx)?;
                insert_lineage(tx, &id, place.repo_id, &owns, &[], now)?;
                if let Some(zone) = zone {
                    zone_lineages.insert(zone, id.clone());
                }
                id
            }
        };
        let mut deps = Vec::with_capacity(card.depends_on.len());
        let mut seen = HashSet::new();
        for dep in &card.depends_on {
            let id = by_slug
                .get(dep.as_str())
                .copied()
                .or_else(|| existing(dep))
                .ok_or(StoreError::Invalid("plan card depends on an unknown card"))?;
            if seen.insert(id) {
                deps.push(id.to_owned());
            }
        }
        let mut spec = CardSpec::new(&card.slug, card.kind, &card.title.text, &card.title.text);
        spec.depends_on.clone_from(&deps);
        spec.owns_paths = owns;
        spec.milestone = Some(card.milestone.as_str().to_owned());
        rows.push(Row {
            lineage,
            spec: crate::manager::codec::spec_to_value(&spec),
            deps,
        });
    }
    let new: Vec<NewCard<'_>> = cards
        .iter()
        .zip(ids)
        .zip(&rows)
        .map(|((card, id), row)| NewCard {
            id,
            goal_id: place.goal_id,
            repo_id: place.repo_id,
            lineage_id: &row.lineage,
            slug: &card.slug,
            kind: kind_str(card.kind),
            spec: &row.spec,
            depends_on: &row.deps,
            state: if place.held {
                "held"
            } else if row.deps.is_empty() {
                "ready"
            } else {
                "waiting"
            },
            acceptance_ref: None,
            acceptance_hashes: &[],
            hold_reason: place.held.then_some("launch_hold"),
            hold_kind: place.held.then_some("human"),
            created_at: Some(now),
        })
        .collect();
    insert_cards(tx, &new, now)
}

/// Write what only the plan says about its cards: milestone, zone, playbook and arena.
pub(crate) fn mark(
    tx: &Transaction<'_>,
    cards: &[PlanCard],
    ids: &[String],
) -> Result<(), StoreError> {
    for (card, id) in cards.iter().zip(ids) {
        tx.execute(
            "UPDATE cards SET milestone = ?1, zone_id = ?2, playbook = ?3, arena = ?4 \
             WHERE id = ?5",
            (
                card.milestone.as_str(),
                card.zone_id.as_deref(),
                card.playbook.as_str(),
                i64::from(card.arena),
                id,
            ),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_contract::{CardKind, DisplayText, Milestone, PlaybookKind, TextOrigin};

    fn card(slug: &str, on: &[&str]) -> PlanCard {
        PlanCard {
            card_id: None,
            slug: slug.into(),
            title: DisplayText::new(slug, TextOrigin::Model),
            kind: CardKind::Chore,
            milestone: Milestone::M1,
            zone_id: None,
            depends_on: on.iter().map(|s| (*s).to_owned()).collect(),
            playbook: PlaybookKind::Feature,
            arena: false,
            requirement_ids: None,
            difficulty: None,
            route: None,
            model: None,
            skills: None,
        }
    }

    #[test]
    fn dependencies_name_other_cards_and_never_go_round() {
        let check = |cards: &[PlanCard]| check_deps(cards, |dep| dep == "C00009");
        // Named before it is listed, twice, and a card outside the plan.
        let fine = [card("a", &["b", "b", "C00009"]), card("b", &[])];
        assert_eq!(check(&fine), Ok(()));
        for (cards, fault) in [
            (
                vec![card("a", &[]), card("a", &[])],
                DepsFault::DuplicateSlug,
            ),
            (vec![card("a", &["a"])], DepsFault::OnItself),
            (vec![card("a", &["C00008"])], DepsFault::Unknown),
            (
                vec![card("a", &["b"]), card("b", &["c"]), card("c", &["a"])],
                DepsFault::Cycle,
            ),
        ] {
            assert_eq!(check(&cards), Err(fault));
        }
    }
}
