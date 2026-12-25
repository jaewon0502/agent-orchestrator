//! The signals of DESIGN.md §27.6: a card was merged, the proofs of a milestone are done, the
//! first demo can be tried, a briefing can be read, a premise review began. Each is told once, by the refresh that
//! first sees it, so what happened before the feed started is not told again.

use orch_contract::{
    AttemptMode, CardState, PreviewInfo, Snapshot, TodoItem, TodoKind, UxEventBody,
};
use orch_store::{Connection, StoreError};

use super::snapshot::text_enum;
use crate::manager::previews;
use crate::phase0::proof::{ProofSelector, load_bundle};

/// The newest rows of two tables no row is removed from.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Marks {
    bundle: i64,
    briefing: i64,
}

impl Marks {
    pub(super) fn read(conn: &Connection) -> Result<Self, StoreError> {
        if orch_store::user_version(conn)? < 4 {
            return Ok(Self::default());
        }
        let newest = |sql| conn.query_row(sql, [], |r| r.get(0));
        Ok(Self {
            bundle: newest("SELECT COALESCE(MAX(rowid), 0) FROM proof_bundles")?,
            briefing: newest("SELECT COALESCE(MAX(rowid), 0) FROM briefings")?,
        })
    }
}

/// What happened from `prev` to `next`, in the order it did for one goal. `marks` were read
/// before each of them. A goal the screens do not have is left out: the reducer refuses it.
pub(super) fn between(
    conn: &Connection,
    prev: &Snapshot,
    next: &Snapshot,
    marks: (Marks, Marks),
) -> Result<Vec<UxEventBody>, StoreError> {
    let shown = |goal: &str| prev.goals.iter().any(|g| g.goal_id == goal);
    let mut out = Vec::new();
    for card in next.cards.iter().filter(|c| c.state == CardState::Merged) {
        let before = prev.cards.iter().find(|c| c.card_id == card.card_id);
        if before.is_some_and(|c| c.state != CardState::Merged)
            && shown(&card.goal_id)
            && let Some(merged) = merged(conn, &card.card_id, &card.goal_id)?
        {
            out.push(merged);
        }
    }
    let (from, to) = marks;
    if from.bundle < to.bundle {
        let mut stmt = conn.prepare(
            "SELECT id, goal_id, milestone, card_id FROM proof_bundles \
             WHERE rowid > ?1 AND rowid <= ?2 ORDER BY rowid",
        )?;
        let mut rows = stmt.query([from.bundle, to.bundle])?;
        while let Some(row) = rows.next()? {
            let goal_id: String = row.get(1)?;
            if let Some(milestone) = text_enum(&row.get::<_, String>(2)?)
                && shown(&goal_id)
            {
                out.push(UxEventBody::ProofReady {
                    goal_id,
                    milestone,
                    bundle_id: row.get(0)?,
                    card_id: row.get(3)?,
                });
            }
        }
    }
    for row in next
        .todo
        .fyi
        .iter()
        .filter(|i| i.kind == TodoKind::M1Preview)
    {
        let same = |i: &TodoItem| i.item_id == row.item_id && i.created_at == row.created_at;
        if let Some(goal) = row.target.as_ref().map(|t| &t.id)
            && !prev.todo.fyi.iter().any(same)
            && shown(goal)
            && let Some(preview) = preview(conn, goal)?
        {
            out.push(UxEventBody::M1PreviewReady {
                goal_id: goal.clone(),
                preview,
            });
        }
    }
    if from.briefing < to.briefing {
        let mut stmt = conn.prepare(
            "SELECT id, scope, goal_id FROM briefings \
             WHERE rowid > ?1 AND rowid <= ?2 AND read_at IS NULL ORDER BY rowid",
        )?;
        let mut rows = stmt.query([from.briefing, to.briefing])?;
        while let Some(row) = rows.next()? {
            let goal_id: Option<String> = row.get(2)?;
            if let Some(scope) = text_enum(&row.get::<_, String>(1)?)
                && goal_id.as_deref().is_none_or(shown)
            {
                out.push(UxEventBody::BriefingReady {
                    briefing_id: row.get(0)?,
                    scope,
                    goal_id,
                });
            }
        }
    }
    Ok(out)
}

/// The premise reviews that began from `prev` to `next`. Each comes after the row of its card,
/// which names the attempt.
pub(super) fn reviews(prev: &Snapshot, next: &Snapshot) -> Vec<UxEventBody> {
    let mut out = Vec::new();
    for card in &next.cards {
        let Some(attempt) = (card.attempt_id.as_ref())
            .filter(|_| card.attempt_mode == Some(AttemptMode::PremiseReview))
        else {
            continue;
        };
        let before = prev.cards.iter().find(|c| c.card_id == card.card_id);
        if before.is_none_or(|c| c.attempt_id.as_ref() != Some(attempt)) {
            out.push(UxEventBody::PremiseReviewStarted {
                card_id: card.card_id.clone(),
                attempt_id: attempt.clone(),
            });
        }
    }
    out
}

/// The last merge of a card. A test card that is done with its builds has none of its own.
fn merged(
    conn: &Connection,
    card_id: &str,
    goal_id: &str,
) -> Result<Option<UxEventBody>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT id, repo_id, candidate_sha FROM merges \
         WHERE card_id = ?1 AND status = 'merged' AND candidate_sha IS NOT NULL \
         ORDER BY merged_at DESC, rowid DESC LIMIT 1",
    )?;
    let mut rows = stmt.query([card_id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let sha: String = row.get(2)?;
    Ok(Some(UxEventBody::Merged {
        merge_id: row.get(0)?,
        card_id: card_id.to_owned(),
        goal_id: goal_id.to_owned(),
        repo_id: row.get(1)?,
        short_sha: sha.chars().take(7).collect(),
    }))
}

fn preview(conn: &Connection, goal_id: &str) -> Result<Option<PreviewInfo>, StoreError> {
    let Some(preview) = previews::published(conn, goal_id)? else {
        return Ok(None);
    };
    Ok(Some(PreviewInfo {
        goal_id: goal_id.to_owned(),
        path_display: preview.folder.display().to_string(),
        proof: load_bundle(conn, ProofSelector::Bundle(&preview.bundle_id))?,
        run: Some(preview.run),
        url: None,
        arena: None,
    }))
}
