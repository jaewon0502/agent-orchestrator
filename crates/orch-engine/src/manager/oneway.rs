//! A card whose change is hard to undo (DESIGN.md §25.5 U57, §30 X35): what its change holds,
//! its wait for a person between the gates and the merge, and what the person answers.
//!
//! The wait is stored nowhere. A card in the merge queue waits as long as its goal is in the
//! mode that reviews what is important and its last attempt has a flag nobody approved, so a
//! restart, another approval mode and a new attempt each find it as it is.

use std::collections::HashMap;

use orch_contract::{ApprovalMode, ConfirmInfo, OneWayFlag};
use orch_store::read::{self, CardRow};
use orch_store::{Connection, StoreError, Transaction, v4, work};
use serde_json::{Value, json};

use super::codec::card_from_row;
use super::engine::{Result, event};
use super::holds;
use crate::events::Level;
use crate::gitops::{Canonical, EXEC_MODE, FILE_MODE, glob_text};
use crate::model::HoldKind;
use crate::oneway::{Changed, classify};

/// A larger file is generated or data, and counts by its path alone.
const READ_MAX: u64 = 1 << 20;

/// What of the change from `from` to `tree` is hard to undo.
pub(super) fn of_change(
    git: &Canonical,
    from: &str,
    tree: &str,
    globs: &[String],
) -> Result<Vec<OneWayFlag>> {
    let changes = git.changes(from, tree, globs)?;
    let regular = |mode: &str| matches!(mode, FILE_MODE | EXEC_MODE);
    let blobs: Vec<&str> = changes
        .iter()
        .flat_map(|c| [(&c.old_blob, &c.old_mode), (&c.new_blob, &c.new_mode)])
        .filter(|(_, mode)| regular(mode))
        .filter_map(|(blob, _)| blob.as_deref())
        .collect();
    let mut texts: HashMap<&str, String> = HashMap::new();
    git.blob_bytes(&blobs, READ_MAX, |i, data| {
        if let Some(data) = data.filter(|d| !d.contains(&0)) {
            texts.insert(blobs[i], String::from_utf8_lossy(data).into_owned());
        }
        Ok(())
    })?;
    let files: Vec<Changed> = changes
        .iter()
        .map(|c| {
            let text = |blob: &Option<String>| blob.as_deref().map(|b| texts.get(b).cloned());
            let (old, new) = (text(&c.old_blob), text(&c.new_blob));
            let read = !matches!(old, Some(None)) && !matches!(new, Some(None));
            let side = |text: Option<Option<String>>| {
                text.map(|text| text.filter(|_| read).unwrap_or_default())
            };
            Changed {
                path: glob_text(&c.path).into_owned(),
                old: side(old),
                new: side(new),
            }
        })
        .collect();
    Ok(classify(&files))
}

/// Whether nobody looked yet at what is hard to undo in the change of `attempt`, which a version
/// without the classifier made. That is not the empty list of a change that was looked at.
pub(super) fn unclassified(
    conn: &Connection,
    attempt: &str,
) -> std::result::Result<bool, StoreError> {
    Ok(v4::get_attempt_v4_fields(conn, attempt)?.is_some_and(|a| a.one_way.is_none()))
}

/// The flags an attempt keeps, as far as they are known: one that is [`unclassified`] has none
/// yet, and the merge queue classifies it before it merges. `None`: they are of another version
/// and cannot be read, which never means that there are none.
fn read_flags(stored: Option<Value>) -> Option<Vec<OneWayFlag>> {
    stored.map_or_else(
        || Some(Vec::new()),
        |flags| serde_json::from_value(flags).ok(),
    )
}

/// Whether a person who let `old` in has seen all that `new` says.
fn as_shown(old: &OneWayFlag, new: &OneWayFlag) -> bool {
    old.kind == new.kind
        && old.paths == new.paths
        && old.paths_left_out == new.paths_left_out
        && old.why == new.why
}

fn save(
    tx: &Transaction<'_>,
    attempt: &str,
    flags: &[OneWayFlag],
) -> std::result::Result<(), StoreError> {
    let flags = serde_json::to_value(flags)
        .map_err(|_| StoreError::Invalid("a one-way flag does not encode"))?;
    v4::set_attempt_one_way(tx, attempt, &flags)
}

/// Keep what was found in the change of `attempt`. An approval stays with a flag that says the
/// same as before.
pub(super) fn store(
    tx: &Transaction<'_>,
    attempt: &str,
    mut flags: Vec<OneWayFlag>,
) -> std::result::Result<(), StoreError> {
    let before = v4::get_attempt_v4_fields(tx, attempt)?.and_then(|a| a.one_way);
    for old in read_flags(before).unwrap_or_default() {
        if let Some(flag) = flags.iter_mut().find(|f| as_shown(&old, f)) {
            flag.approval = old.approval;
        }
    }
    save(tx, attempt, &flags)
}

/// The flags of the change a card has now, for a screen: that of the last attempt with a result.
pub(crate) fn of_card(
    conn: &Connection,
    card: &str,
) -> std::result::Result<Vec<OneWayFlag>, StoreError> {
    let last = v4::last_one_way(conn, card)?;
    Ok(last
        .and_then(|(_, flags)| read_flags(flags))
        .unwrap_or_default())
}

/// Whether a person is asked about such a change of the goal before it merges (§24.3).
fn reviewed(conn: &Connection, goal: &str) -> std::result::Result<bool, StoreError> {
    let own = v4::get_goal_v4_meta(conn, goal)?.and_then(|m| m.approval_mode);
    Ok(match own {
        Some(mode) => mode != ApprovalMode::Auto.as_str(),
        None => super::apply::applied_policy(conn)
            .is_none_or(|policy| policy.approval.default != ApprovalMode::Auto),
    })
}

/// The flags the person has to answer before this change of `goal` may merge, if there are any.
/// An empty list: there are some that cannot be read. Such a change waits, and nobody can let it
/// in, but the person can put it aside and have it made again.
pub(super) fn asks(
    conn: &Connection,
    goal: &str,
    card: &str,
) -> std::result::Result<Option<Vec<OneWayFlag>>, StoreError> {
    let Some((_, flags)) = v4::last_one_way(conn, card)? else {
        return Ok(None);
    };
    let flags = read_flags(flags);
    let open = flags
        .as_ref()
        .is_none_or(|all| all.iter().any(|f| f.approval.is_none()));
    Ok((open && reviewed(conn, goal)?).then(|| flags.unwrap_or_default()))
}

/// A card that passed its gates and waits for the person's word.
pub(crate) struct Waiting {
    pub card: String,
    pub since: f64,
    pub flags: Vec<OneWayFlag>,
}

/// # Errors
/// A database failure.
pub(crate) fn waiting(conn: &Connection) -> std::result::Result<Vec<Waiting>, StoreError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(Vec::new());
    }
    let mut query = conn.prepare(
        "SELECT c.id, c.goal_id, c.updated_at FROM cards c JOIN goals g ON g.id = c.goal_id \
         WHERE c.state = 'queued' AND g.state = 'active' ORDER BY c.id",
    )?;
    let queued = query
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<std::result::Result<Vec<(String, String, f64)>, _>>()?;
    let mut found = Vec::new();
    for (card, goal, since) in queued {
        if let Some(flags) = asks(conn, &goal, &card)? {
            found.push(Waiting { card, since, flags });
        }
    }
    Ok(found)
}

pub(crate) enum Answered {
    Done,
    /// The card does not wait for this answer any longer.
    Stale,
    NotFound,
}

/// Whether the card is held because a person put its change aside.
pub(crate) fn held(card: &CardRow) -> bool {
    card.state == "held" && card.hold_kind.as_deref() == Some("one_way")
}

fn waits(conn: &Connection, card: &CardRow) -> std::result::Result<bool, StoreError> {
    Ok(card.state == "queued" && asks(conn, &card.goal_id, &card.id)?.is_some())
}

/// The person lets the change merge, from its row or out of the hold they put it in.
///
/// # Errors
/// A database failure.
pub(crate) fn approve(conn: &mut Connection, id: &str, now: f64) -> Result<Answered> {
    let Some(card) = read::get_card(conn, id)? else {
        return Ok(Answered::NotFound);
    };
    let last = v4::last_one_way(conn, id)?;
    let Some((attempt, flags)) = last.filter(|_| held(&card) || card.state == "queued") else {
        return Ok(Answered::Stale);
    };
    if !held(&card) && !waits(conn, &card)? {
        return Ok(Answered::Stale);
    }
    let Some(mut flags) = read_flags(flags) else {
        return Ok(Answered::Stale);
    };
    orch_store::write(conn, |tx| {
        for flag in &mut flags {
            flag.approval.get_or_insert_with(|| ConfirmInfo {
                at: now,
                by: "human".to_owned(),
            });
        }
        save(tx, &attempt, &flags)?;
        if !held(&card) {
            // How long the person took says nothing about how long a merge takes (§12).
            return work::restart_queued_merge(tx, id, now);
        }
        work::unhold_card(tx, id, Some("queued"), now)?;
        let patch = work::last_patch_id(tx, id)?;
        work::enqueue_merge(tx, &card.repo_id, id, patch.as_deref(), now)?;
        event(
            tx,
            "unheld",
            Level::Info,
            &[("card", id), ("lineage", &card.lineage_id)],
            json!({"cards": [id], "action": "one_way_approve"}),
            now,
        )
    })?;
    Ok(Answered::Done)
}

/// The person puts the change aside: no failure, and nothing merges until they let it.
///
/// # Errors
/// A database failure.
pub(crate) fn hold(conn: &mut Connection, id: &str, now: f64) -> Result<Answered> {
    let Some(row) = read::get_card(conn, id)? else {
        return Ok(Answered::NotFound);
    };
    if !waits(conn, &row)? {
        return Ok(Answered::Stale);
    }
    let card = card_from_row(&row)?;
    let queued = work::list_queued_merges(conn, &row.repo_id)?;
    orch_store::write(conn, |tx| {
        let why = "a person put this hard-to-undo change aside";
        holds::hold(tx, &card, HoldKind::OneWay, why, None, None::<&Value>, now)?;
        for merge in queued.iter().filter(|m| m.card_id == id) {
            let left = work::MergeMove {
                status: "failed",
                reason: Some("one_way"),
                ..work::MergeMove::default()
            };
            work::set_merge_status(tx, &merge.id, &left, now)?;
        }
        Ok(())
    })?;
    Ok(Answered::Done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_approval_does_not_reach_files_that_joined_past_the_named_ones() {
        let steps = |n: usize| -> Vec<Changed> {
            let step = "def upgrade():\n    op.add_column('a', c)\n";
            (0..n)
                .map(|i| Changed {
                    path: format!("alembic/versions/{i:02}.py"),
                    old: None,
                    new: Some(step.to_owned()),
                })
                .collect()
        };
        let flag = |n| classify(&steps(n)).remove(0);
        assert!(as_shown(&flag(21), &flag(21)));
        assert_eq!(flag(21).paths, flag(22).paths);
        assert!(!as_shown(&flag(21), &flag(22)));
        assert!(!as_shown(&flag(20), &flag(21)));
    }
}
