//! What the proofs of a milestone hold back (DESIGN.md §25.5, §27.8 rule 10): a milestone is
//! done when its cards are merged and its required proofs pass on `main`. Until then the goal
//! has no M1 preview and no completion briefing, and a person gets the `proof_failed` row.

use orch_contract::{Blueprint, Milestone, ProofBundle, ProofStep};
use orch_store::write::kv_set;
use orch_store::{Connection, StoreError, Transaction, read};
use serde_json::json;

use super::blueprint::{BlueprintError, load_blueprint};
use super::drive::{self, Drive, Step};
use super::proof::{ProofSelector, any_ran, bundle_gate_passed, load_bundle};

/// The goals of `repo`, or of all, whose cards are being worked on or were all merged, before
/// their completion briefing.
pub(crate) fn running_goals(
    conn: &Connection,
    repo: Option<&str>,
) -> Result<Vec<String>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT g.id FROM goals g JOIN phase0_sessions s ON s.goal_id = g.id \
         WHERE (?1 IS NULL OR g.repo_id = ?1) AND g.state IN ('active', 'done') AND g.phase = 'running' \
         ORDER BY g.id",
    )?;
    let rows = stmt.query_map([repo], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The goal's design, when it has one.
pub(crate) fn design(conn: &Connection, goal_id: &str) -> Result<Option<Blueprint>, StoreError> {
    load_blueprint(conn, goal_id, None).map_err(|e| match e {
        BlueprintError::Store(e) => e,
        BlueprintError::Invalid(m) => StoreError::Invalid(m),
    })
}

/// The proof steps of each milestone of the goal's design that has any.
pub(crate) fn steps(
    conn: &Connection,
    goal_id: &str,
) -> Result<Vec<(Milestone, Vec<ProofStep>)>, StoreError> {
    let Some(bp) = design(conn, goal_id)? else {
        return Ok(Vec::new());
    };
    let proofs = &bp.contracts.verification.proofs;
    Ok(bp
        .contracts
        .work
        .milestones
        .iter()
        .map(|m| {
            let named = |p: &&ProofStep| m.proofs.contains(&p.proof_id);
            (m.milestone, proofs.iter().filter(named).cloned().collect())
        })
        .filter(|(_, steps): &(_, Vec<_>)| !steps.is_empty())
        .collect())
}

/// When the last card of a finished milestone was merged; `None` while one is open. A
/// milestone without cards ends with the goal. A dropped card holds nothing open, but the
/// revert of one that was undone first changed main as a merge does.
pub(crate) fn merged_at(
    conn: &Connection,
    goal_id: &str,
    milestone: Milestone,
) -> Result<Option<f64>, StoreError> {
    let count = |of: Option<&str>| {
        conn.query_row(
            "SELECT COALESCE(SUM(c.state != 'cancelled'), 0), \
                    COALESCE(SUM(c.state = 'merged'), 0), \
                    MAX((SELECT MAX(m.merged_at) FROM merges m \
                         WHERE m.card_id = c.id AND m.status = 'merged')) \
             FROM cards c WHERE c.goal_id = ?1 \
               AND (?2 IS NULL OR c.milestone = ?2)",
            (goal_id, of),
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<f64>>(2)?,
                ))
            },
        )
    };
    let mut found = count(Some(milestone.as_str()))?;
    if found.0 == 0 {
        found = count(None)?;
    }
    let (cards, merged, at) = found;
    Ok((cards > 0 && cards == merged).then(|| at.unwrap_or(0.0)))
}

/// The latest goal-level bundle of a milestone. Older rows are not read, so a damaged one
/// among them stops nothing.
fn latest(
    conn: &Connection,
    goal_id: &str,
    milestone: Milestone,
) -> Result<Option<ProofBundle>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT id FROM proof_bundles \
         WHERE goal_id = ?1 AND card_id IS NULL AND milestone = ?2 \
         ORDER BY created_at DESC, rowid DESC LIMIT 1",
    )?;
    let mut rows = stmt.query((goal_id, milestone.as_str()))?;
    let id: Option<String> = match rows.next()? {
        Some(row) => Some(row.get(0)?),
        None => None,
    };
    match id {
        Some(id) => load_bundle(conn, ProofSelector::Bundle(&id)),
        None => Ok(None),
    }
}

fn rerun_key(goal_id: &str, milestone: Milestone) -> String {
    format!("proof:rerun:{goal_id}:{}", milestone.as_str())
}

/// Whether a person asked for the proofs again.
fn rerun_asked(conn: &Connection, goal_id: &str, milestone: Milestone) -> Result<bool, StoreError> {
    Ok(read::kv_get(conn, &rerun_key(goal_id, milestone))?.is_some())
}

/// The commit a person asked to prove again, `None` for `main` as it is.
pub(crate) fn rerun_sha(
    conn: &Connection,
    goal_id: &str,
    milestone: Milestone,
) -> Result<Option<String>, StoreError> {
    Ok(read::kv_get(conn, &rerun_key(goal_id, milestone))?
        .and_then(|v| v["sha"].as_str().map(str::to_owned)))
}

/// Prove the commit of `bundle` again. One in which nothing ran is no evidence of its commit,
/// which may not even be known to be `main`: then `main` is read anew.
pub(crate) fn request_rerun(
    tx: &Transaction<'_>,
    bundle: &ProofBundle,
    now: f64,
) -> Result<(), StoreError> {
    let key = rerun_key(&bundle.goal_id, bundle.milestone);
    let sha = any_ran(bundle).then_some(&bundle.sha);
    kv_set(tx, &key, &json!({"sha": sha}), now)
}

pub(crate) fn clear_rerun(
    tx: &Transaction<'_>,
    goal_id: &str,
    milestone: Milestone,
) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM kv WHERE key = ?1",
        [&rerun_key(goal_id, milestone)],
    )?;
    Ok(())
}

pub(crate) fn request_fix(
    tx: &Transaction<'_>,
    bundle: &ProofBundle,
    now: f64,
) -> Result<(), StoreError> {
    let drive = Drive {
        ask: Some(bundle.bundle_id.clone()),
        ..Drive::new(Step::Fix)
    };
    drive::save(tx, &bundle.goal_id, &drive, now)
}

/// Whether the proofs of `milestone` must run: its cards are merged, and nothing has shown
/// them since, or a person asked again.
pub(crate) fn due(
    conn: &Connection,
    goal_id: &str,
    milestone: Milestone,
) -> Result<bool, StoreError> {
    let Some(at) = merged_at(conn, goal_id, milestone)? else {
        return Ok(false);
    };
    if rerun_asked(conn, goal_id, milestone)? {
        return Ok(true);
    }
    let latest = latest(conn, goal_id, milestone)?;
    Ok(latest.is_none_or(|b| b.created_at < at))
}

/// The bundle a person has to decide on: the first milestone whose cards are merged and whose
/// latest proofs do not pass, while nothing works on it.
pub(crate) fn failing(conn: &Connection, goal_id: &str) -> Result<Option<ProofBundle>, StoreError> {
    for milestone in Milestone::ALL {
        let latest = latest(conn, goal_id, milestone)?;
        let Some(bundle) = latest.filter(|b| !b.artifacts.is_empty() && !bundle_gate_passed(b))
        else {
            continue;
        };
        if merged_at(conn, goal_id, milestone)?.is_none_or(|at| bundle.created_at < at)
            || rerun_asked(conn, goal_id, milestone)?
            || drive::load(conn, goal_id, Step::Fix)?.ask.is_some()
        {
            continue;
        }
        return Ok(Some(bundle));
    }
    Ok(None)
}

/// The finished Screen 0 goals of `repo`, or of all, whose phase is still `running`, i.e. without
/// a completion briefing. A goal from before Screen 0 has that phase too and is just done.
pub(crate) fn unbriefed_goals(
    conn: &Connection,
    repo: Option<&str>,
) -> Result<Vec<String>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT g.id FROM goals g JOIN phase0_sessions s ON s.goal_id = g.id \
         WHERE (?1 IS NULL OR g.repo_id = ?1) AND g.state = 'done' AND g.phase = 'running' \
         ORDER BY g.id",
    )?;
    let rows = stmt.query_map([repo], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn unwritten_key(goal_id: &str) -> String {
    format!("goal:{goal_id}:briefing_unwritten")
}

/// How often in a row the completion briefing of the goal could not be written, and when last.
pub(crate) fn unwritten(
    conn: &Connection,
    goal_id: &str,
) -> Result<Option<(u32, f64)>, StoreError> {
    let kept = read::kv_get(conn, &unwritten_key(goal_id))?;
    Ok(kept.and_then(|v| serde_json::from_value(v).ok()))
}

pub(crate) fn note_unwritten(
    tx: &Transaction<'_>,
    goal_id: &str,
    tries: u32,
    now: f64,
) -> Result<(), StoreError> {
    kv_set(tx, &unwritten_key(goal_id), &json!([tries, now]), now)
}

pub(crate) fn clear_unwritten(tx: &Transaction<'_>, goal_id: &str) -> Result<(), StoreError> {
    tx.execute("DELETE FROM kv WHERE key = ?1", [&unwritten_key(goal_id)])?;
    Ok(())
}

/// Whether proofs still hold back the completion briefing of a goal whose cards are merged.
pub(crate) fn holds_briefing(conn: &Connection, goal_id: &str) -> Result<bool, StoreError> {
    Ok(goes_on(conn, goal_id)? || failing(conn, goal_id)?.is_some())
}

/// Whether the manager still has proofs to run for the goal, or a repair to plan.
pub(crate) fn goes_on(conn: &Connection, goal_id: &str) -> Result<bool, StoreError> {
    if drive::load(conn, goal_id, Step::Fix)?.ask.is_some() {
        return Ok(true);
    }
    for (milestone, _) in steps(conn, goal_id)? {
        if due(conn, goal_id, milestone)? {
            return Ok(true);
        }
    }
    Ok(false)
}
