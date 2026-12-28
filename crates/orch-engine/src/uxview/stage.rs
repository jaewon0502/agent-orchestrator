//! The step a card is in while no worker is on it, and what the manager does for a goal itself
//! (DESIGN.md §26.2): what it does now, or does next.

use std::collections::HashMap;

use orch_contract::{ActivityVerb, CardRow, CardState, MessageKey, MessageRef, Milestone, Scalar};
use orch_store::read::{self, CardFilter};
use orch_store::{Connection, StoreError};
use serde_json::Value;

use super::settings::message;
use super::snapshot::text_enum;
use super::underway::{Count, Review, Underway};
use crate::hold_actions::premise_report;
use crate::manager::codec::card_from_row;
use crate::manager::premise::{replanned, stopped};
use crate::manager::rules::test_card_ids;
use crate::phase0::{drive, gate};
use crate::router::Diversity;

/// The verb and the stage of a card that is checked, judged or merged, or that waits for its
/// environment. None in every other state.
pub(super) fn step(
    conn: &Connection,
    card: &CardRow,
    underway: &Underway,
) -> Result<Option<(ActivityVerb, MessageRef)>, StoreError> {
    let turn = underway.review.as_ref();
    let turn = turn.filter(|(id, _)| *id == card.card_id).map(|(_, r)| *r);
    if let Some(Review::Prove(count)) = turn {
        let proving = message(MessageKey::ProofProgress, &counted(count));
        return Ok(Some((ActivityVerb::Proving, proving)));
    }
    let (verb, key) = match card.state {
        CardState::Checking => {
            if let Some(Review::Check(count)) = turn {
                let checking = message(MessageKey::StageCheckProgress, &counted(count));
                return Ok(Some((ActivityVerb::Checking, checking)));
            }
            (ActivityVerb::Checking, MessageKey::StageChecking)
        }
        CardState::RedCheck => return red_check(conn, card).map(Some),
        CardState::Judging => {
            // Until its turn comes, the row keeps what came of the last step.
            let before = match turn {
                None => before_judge(conn, card)?,
                Some(_) => None,
            };
            let stage = before.unwrap_or_else(|| message(MessageKey::StageJudging, &[]));
            return Ok(Some((ActivityVerb::Judging, stage)));
        }
        CardState::Queued => (ActivityVerb::Merging, MessageKey::StageQueued),
        CardState::Merging if turn == Some(Review::Recheck) => {
            (ActivityVerb::Merging, MessageKey::StageMergeRecheck)
        }
        CardState::Merging => (ActivityVerb::Merging, MessageKey::StageMerging),
        CardState::WaitingEnv => (ActivityVerb::WaitingEnv, MessageKey::StageWaitingEnv),
        CardState::Ready if underway.full_test => {
            (ActivityVerb::WaitingEnv, MessageKey::StageWaitingEnv)
        }
        _ => return Ok(None),
    };
    Ok(Some((verb, message(key, &[]))))
}

/// What a premise review looks at, for its line: whether another vendor's model does (§26.2).
/// None for every other attempt.
pub(crate) fn reviewing(
    conn: &Connection,
    attempt_id: &str,
) -> Result<Option<MessageRef>, StoreError> {
    let builder = read::kv_get(conn, &format!("attempt:{attempt_id}:builder"))?;
    let far = builder.as_ref().and_then(|b| b["review"].as_str());
    let key = match far {
        None => return Ok(None),
        Some(far) if far == Diversity::CrossVendor.as_str() => {
            MessageKey::PremiseReviewingOtherVendor
        }
        Some(_) => MessageKey::PremiseReviewingSameVendor,
    };
    Ok(Some(message(key, &[])))
}

/// The line of a card that a premise review is on, or that waits for what comes of one: the new
/// plan, or the person's word on a plan that asks for less than before.
pub(super) fn premise(
    conn: &Connection,
    card: &CardRow,
) -> Result<Option<(ActivityVerb, MessageRef)>, StoreError> {
    if let Some(attempt) = &card.attempt_id {
        let stage = reviewing(conn, attempt)?;
        return Ok(stage.map(|stage| (ActivityVerb::PremiseReview, stage)));
    }
    if !matches!(card.state, CardState::Held | CardState::Ready) {
        return Ok(None);
    }
    if replanned(conn, &card.lineage_id)?.as_ref() == Some(&card.card_id)
        && let Some(row) = read::get_card(conn, &card.card_id)?
        && !stopped(conn, &row)?
    {
        let stage = message(MessageKey::PremiseBrokenReplanning, &[]);
        return Ok(Some((ActivityVerb::PremiseReview, stage)));
    }
    let weakens = card.state == CardState::Held
        && orch_store::user_version(conn)? >= 4
        && premise_report(conn, &card.card_id)?.is_some_and(|r| r.weakens_acceptance);
    Ok(weakens.then(|| {
        let stage = message(MessageKey::PremiseBrokenWeakens, &[]);
        (ActivityVerb::Idle, stage)
    }))
}

/// A card that passed its gates and waits for a person's word (§25.5).
pub(super) fn asked() -> (ActivityVerb, MessageRef) {
    let stage = message(MessageKey::OneWayWaiting, &[]);
    (ActivityVerb::Idle, stage)
}

fn int(n: usize) -> Scalar {
    Scalar::Int(i64::try_from(n).unwrap_or(i64::MAX))
}

fn counted(count: Count) -> [(&'static str, Scalar); 2] {
    [("done", int(count.done)), ("total", int(count.total))]
}

/// What came last of a card that waits for a judge: an answer that decided nothing, or its
/// checks.
fn before_judge(conn: &Connection, card: &CardRow) -> Result<Option<MessageRef>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT (SELECT v.verdict FROM verdicts v WHERE v.card_id = a.card_id \
                 AND v.attempt_id = a.id ORDER BY v.created_at DESC, v.rowid DESC LIMIT 1), \
             (SELECT r.report FROM check_results r JOIN cards c ON c.repo_id = r.repo_id \
                 WHERE c.id = a.card_id AND r.purpose = 'attempt' AND r.from_tree = a.start_tree \
                 AND r.tree = a.result_tree AND r.outcome IN ('pass', 'flaky') \
                 ORDER BY r.checked_at DESC, r.id DESC LIMIT 1) \
         FROM attempts a WHERE a.card_id = ?1 ORDER BY a.started_at DESC, a.rowid DESC LIMIT 1",
    )?;
    let mut rows = stmt.query([&card.card_id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    if row.get::<_, Option<String>>(0)?.as_deref() == Some("ERROR") {
        return Ok(Some(message(MessageKey::StageJudgeError, &[])));
    }
    let report: Option<Value> = row
        .get::<_, Option<String>>(1)?
        .and_then(|report| serde_json::from_str(&report).ok());
    // A check an older version stored does not say what ran.
    let ran = report.as_ref().and_then(|r| r["ran"].as_array());
    Ok(ran.map(|ran| message(MessageKey::StageChecksPassed, &[("total", int(ran.len()))])))
}

/// The line of a card that goes back to a worker because its last merge met a conflict. A
/// failure of an attempt after that says more.
pub(super) fn conflict(conn: &Connection, card_id: &str) -> Result<Option<MessageRef>, StoreError> {
    let met: bool = conn
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM merges m WHERE m.card_id = ?1 AND m.status = 'conflict' \
             AND NOT EXISTS (SELECT 1 FROM attempts a WHERE a.card_id = ?1 \
                 AND a.ended_at > m.updated_at))",
        )?
        .query_row([card_id], |r| r.get(0))?;
    Ok(met.then(|| message(MessageKey::StageMergeConflict, &[])))
}

/// What the manager does for each goal that runs, and not for one of its cards: the proofs of a
/// milestone, and the plan of a repair. That the proofs are all there is told until the next merge.
pub(super) fn goals(
    conn: &Connection,
    underway: &Underway,
) -> Result<HashMap<String, MessageRef>, StoreError> {
    let mut stages = HashMap::new();
    if orch_store::user_version(conn)? < 4 {
        return Ok(stages);
    }
    let mut stmt = conn.prepare(
        "SELECT b.goal_id, b.milestone, COUNT(*) FROM goals g \
         JOIN proof_bundles b ON b.id = (SELECT l.id FROM proof_bundles l \
             WHERE l.goal_id = g.id AND l.card_id IS NULL \
             ORDER BY l.created_at DESC, l.rowid DESC LIMIT 1) \
         JOIN proof_artifacts a ON a.bundle_id = b.id \
         WHERE g.phase = 'running' AND NOT EXISTS (SELECT 1 FROM cards c \
             JOIN merges m ON m.card_id = c.id WHERE c.goal_id = g.id \
             AND m.status = 'merged' AND m.merged_at > b.created_at) \
         GROUP BY b.id HAVING MIN(a.status = 'pass' AND NOT a.flaky)",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if let Some(milestone) = text_enum::<Milestone>(&row.get::<_, String>(1)?) {
            let done = [
                ("milestone", Scalar::Str(milestone.as_str().to_owned())),
                ("total", Scalar::Int(row.get(2)?)),
            ];
            let done = message(MessageKey::StageMilestoneProofDone, &done);
            stages.insert(row.get(0)?, done);
        }
    }
    for goal in gate::running_goals(conn, None)? {
        let fix = drive::load(conn, &goal, drive::Step::Fix)?;
        // Without an account the goal has a row that says so.
        if fix.ask.is_some() && fix.wait.is_none() {
            stages.insert(goal, message(MessageKey::StageRepairPlanning, &[]));
        }
    }
    if let Some(run) = underway.proofs.as_ref().filter(|run| run.count.total > 0) {
        let [done, total] = counted(run.count);
        let milestone = Scalar::Str(run.milestone.as_str().to_owned());
        let proving = [done, ("milestone", milestone), total];
        let proving = message(MessageKey::StageMilestoneProof, &proving);
        stages.insert(run.goal_id.clone(), proving);
    }
    Ok(stages)
}

/// How many new tests must fail without the work they are for (§30 X34).
fn red_check(conn: &Connection, card: &CardRow) -> Result<(ActivityVerb, MessageRef), StoreError> {
    let rows = read::list_cards(
        conn,
        CardFilter {
            goal_id: Some(&card.goal_id),
            ..CardFilter::default()
        },
    )?;
    let cards: Vec<_> = rows.iter().filter_map(|r| card_from_row(r).ok()).collect();
    let tests = cards
        .iter()
        .find(|c| c.id == card.card_id)
        .map_or(0, |c| test_card_ids(c, &cards).len());
    let stage = match tests {
        0 => message(MessageKey::StageChecking, &[]),
        n => message(MessageKey::StageRedCheck, &[("tests", int(n))]),
    };
    Ok((ActivityVerb::Checking, stage))
}
