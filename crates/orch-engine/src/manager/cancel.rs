//! A running goal that a person gives up (DESIGN.md §27.5 `goal_cancel`): what has not merged
//! ends, what has merged stays. The goal ends at once. A card that the manager works on ends in
//! the first step that finds it free, so a restart in between loses nothing.

use std::collections::{BTreeSet, HashSet};

use orch_store::write::{StopScope, clear_stop};
use orch_store::{Connection, StoreError, Transaction, read, work, write};
use serde_json::json;

use super::engine::{LOCK, event};
use crate::events::Level;
use crate::gitops::Canonical;

/// The states of a card that no step of the manager is in the middle of.
const AT_REST: &[&str] = &["waiting", "ready", "held", "stopped"];

/// End the goal and its cards at rest, and return those cards. `None` for a goal that is not
/// between its launch and its briefing.
pub(crate) fn cancel_goal(
    conn: &mut Connection,
    goal_id: &str,
    now: f64,
) -> Result<Option<Vec<String>>, StoreError> {
    write(conn, |tx| {
        let goal = orch_store::v4::get_goal_v4_meta(tx, goal_id)?;
        if goal.is_none_or(|g| g.phase != "running") {
            return Ok(None);
        }
        work::set_goal_state(tx, goal_id, "cancelled", now)?;
        event(
            tx,
            "goal_state",
            Level::Info,
            &[("goal", goal_id)],
            json!({"state":"cancelled"}),
            now,
        )?;
        end_cards(tx, goal_id, |c| AT_REST.contains(&c.state.as_str()), now).map(Some)
    })
}

/// End what is left of the cancelled goals of `repo`. Never while a card is checked, judged or
/// merged beside the call: that step would find its card gone.
pub(super) fn end_left(
    conn: &mut Connection,
    git: &Canonical,
    repo: &str,
    now: f64,
) -> Result<bool, StoreError> {
    let left: Vec<String> = conn
        .prepare(
            "SELECT DISTINCT g.id FROM goals g JOIN cards c ON c.goal_id = g.id \
             WHERE g.repo_id = ?1 AND g.state = 'cancelled' \
             AND c.state NOT IN ('merged', 'cancelled')",
        )?
        .query_map([repo], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    if left.is_empty() {
        return Ok(false);
    }
    // The end of a worker, and of a merge that may have reached `main`, is recorded first.
    let attempts = read::list_running_attempts(conn)?;
    let merges = work::get_committing(conn, Some(repo))?;
    let busy: HashSet<String> = attempts
        .into_iter()
        .map(|a| a.card_id)
        .chain(merges.into_iter().map(|m| m.card_id))
        .collect();
    let ended = write(conn, |tx| {
        let mut ended = Vec::new();
        for goal in &left {
            ended.extend(end_cards(tx, goal, |c| !busy.contains(&c.id), now)?);
        }
        for row in work::list_queued_merges(tx, repo)? {
            if ended.contains(&row.card_id) {
                let left = work::MergeMove {
                    status: "failed",
                    reason: Some("goal cancelled"),
                    ..work::MergeMove::default()
                };
                work::set_merge_status(tx, &row.id, &left, now)?;
            }
        }
        Ok(ended)
    })?;
    drop_snapshots(conn, git, &ended);
    Ok(!ended.is_empty())
}

/// Whether the goal was cancelled.
pub(super) fn cancelled(conn: &Connection, goal_id: &str) -> Result<bool, StoreError> {
    Ok(read::get_goal(conn, goal_id)?.is_some_and(|g| g.state == "cancelled"))
}

fn end_cards(
    tx: &Transaction<'_>,
    goal_id: &str,
    free: impl Fn(&read::CardRow) -> bool,
    now: f64,
) -> Result<Vec<String>, StoreError> {
    let filter = read::CardFilter {
        goal_id: Some(goal_id),
        ..read::CardFilter::default()
    };
    let mut cards = read::list_cards(tx, filter)?;
    cards.retain(|c| !work::TERMINAL_CARD_STATES.contains(&c.state.as_str()) && free(c));
    let mut held = BTreeSet::new();
    for c in &cards {
        if work::unhold_card(tx, &c.id, Some("cancelled"), now)? {
            held.insert(&c.lineage_id);
        } else {
            work::set_card_state(tx, &c.id, "cancelled", None, now)?;
        }
        // Nothing is left that a person could resume.
        clear_stop(tx, StopScope::Card, Some(&c.id), now)?;
        event(
            tx,
            "card_state",
            Level::Info,
            &[
                ("card", &c.id),
                ("goal", &c.goal_id),
                ("repo", &c.repo_id),
                ("lineage", &c.lineage_id),
            ],
            json!({"state":"cancelled"}),
            now,
        )?;
    }
    for lineage in held {
        crate::hold_actions::release_lineage_if_clear(tx, lineage, now)?;
    }
    Ok(cards.into_iter().map(|c| c.id).collect())
}

/// Drop what git keeps of the attempts of `cards`. Best effort: what is left goes once the disk
/// is short.
pub(crate) fn drop_snapshots(conn: &Connection, git: &Canonical, cards: &[String]) {
    let attempts: Vec<String> = cards
        .iter()
        .filter_map(|c| read::list_attempts_for_card(conn, c).ok())
        .flatten()
        .map(|a| a.id)
        .collect();
    let ids: Vec<&str> = attempts.iter().map(String::as_str).collect();
    if !ids.is_empty()
        && let Ok(_lock) = git.lock(LOCK)
    {
        let _ = git.drop_wip_refs(&ids);
    }
}
