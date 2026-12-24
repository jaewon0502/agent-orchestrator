//! How long the work takes, from what it took on this computer before (DESIGN.md §26.13, `U13`).
//! No model is asked. A step that ran to its end leaves one record under its stage, its model
//! and the size of its card (§32.1 `duration_stats`). A record only makes a later estimate
//! better, so one that cannot be stored is left out and never costs the work it measured.

use std::collections::HashMap;

use orch_contract::{EstimateTier, EtaEstimate, MessageKey, PlanPreview, Scalar};
use orch_store::v4;
use orch_store::{Connection, StoreError, read, write};

use crate::model::{CardSpec, kind_str};
use crate::sizing::Size;
use crate::uxview::{StepRun, message};

/// Fewer records than this give no range: the screens then call the estimate a rough one. With
/// this many, the range leaves out at least the shortest and the longest run.
const ENOUGH: usize = 5;

/// A whole goal from its launch to its briefing, and the part of that each of its cards took.
const GOAL: &str = "goal";
const GOAL_CARD: &str = "goal_card";

/// Record a step that ran to its end. A step without a model or a card names none.
pub(crate) fn record(
    conn: &mut Connection,
    stage: &str,
    model: Option<&str>,
    size: Option<Size>,
    duration_s: f64,
    now: f64,
) {
    // The store refuses a negative duration: a clock that was set back measured nothing.
    let _ = write(conn, |tx| {
        v4::record_duration_stat(tx, stage, model, size.map(Size::as_str), duration_s, now)
    });
}

/// Record a worker's attempt that came to its own end.
pub(crate) fn record_attempt(
    conn: &mut Connection,
    attempt_id: &str,
    spec: &CardSpec,
    model: &str,
) {
    let Ok(Some(attempt)) = read::get_attempt(conn, attempt_id) else {
        return;
    };
    let Some(ended_at) = attempt.ended_at else {
        return;
    };
    record(
        conn,
        kind_str(spec.kind),
        Some(model),
        Some(spec.size_planned),
        ended_at - attempt.started_at,
        ended_at,
    );
}

/// Record a goal that has its first completion briefing. One that is finished again, after an
/// undo or a repair, would count the days in between as work.
pub(crate) fn record_goal(conn: &mut Connection, goal_id: &str, now: f64) {
    let found: Result<(u32, Option<f64>, u32), _> = conn.query_row(
        "SELECT COUNT(*), MIN(created_at), \
             (SELECT COUNT(*) FROM briefings WHERE goal_id = ?1 AND scope = 'goal_done') \
         FROM cards WHERE goal_id = ?1 AND state != 'cancelled'",
        [goal_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    );
    let Ok((cards, Some(launched), 1)) = found else {
        return;
    };
    let took = now - launched;
    record(conn, GOAL, None, None, took, now);
    record(conn, GOAL_CARD, None, None, took / f64::from(cards), now);
}

/// The last attempt of a card: when it started and ended, with the names its times are recorded
/// under.
struct Last {
    started_at: f64,
    ended_at: Option<f64>,
    model: Option<String>,
    kind: String,
    size: Option<String>,
}

impl Last {
    fn of(conn: &Connection, card_id: &str) -> Result<Option<Self>, StoreError> {
        let mut stmt = conn.prepare_cached(
            "SELECT a.started_at, a.ended_at, o.model, c.kind, json_extract(c.spec, '$.size_planned') \
             FROM attempts a JOIN cards c ON c.id = a.card_id \
             LEFT JOIN offerings o ON o.id = a.offering_id \
             WHERE a.card_id = ?1 ORDER BY a.started_at DESC, a.rowid DESC LIMIT 1",
        )?;
        let mut rows = stmt.query([card_id])?;
        let Some(r) = rows.next()? else {
            return Ok(None);
        };
        Ok(Some(Self {
            started_at: r.get(0)?,
            ended_at: r.get(1)?,
            model: r.get(2)?,
            kind: r.get(3)?,
            size: r.get(4)?,
        }))
    }

    /// The stage of what is left from the start of the attempt, and from its end.
    fn stages(&self) -> [String; 2] {
        ["to_end", "review"].map(|left| format!("{}_{left}", self.kind))
    }
}

/// Record how long a card took from the start of its last attempt, and from the end of it, to
/// its own end `now`: its merge, or the pin of a test card.
pub(crate) fn record_card(conn: &mut Connection, card_id: &str, now: f64) {
    let Ok(Some(last)) = Last::of(conn, card_id) else {
        return;
    };
    let [to_end, review] = last.stages();
    let size = last.size.as_deref().and_then(Size::parse);
    let model = last.model.as_deref();
    record(conn, &to_end, model, size, now - last.started_at, now);
    if let Some(ended_at) = last.ended_at {
        record(conn, &review, None, size, now - ended_at, now);
    }
}

/// Since when each card and each goal goes on without a stop, by its id: one that waited for a
/// person, an account or other work did nothing meanwhile. The manager that runs keeps it, so
/// the time it was not there counts as a wait too.
pub(crate) type GoesOn = HashMap<String, f64>;

/// What is left of a card whose worker runs, or that is in review and goes on since `goes_on`.
/// Only its last attempt is measured, so the ones before it never made it late.
pub(crate) fn card_left(
    conn: &Connection,
    card_id: &str,
    goes_on: f64,
    now: f64,
) -> Result<Option<EtaEstimate>, StoreError> {
    let Some(last) = Last::of(conn, card_id)? else {
        return Ok(None);
    };
    let [to_end, review] = last.stages();
    let size = last.size.as_deref();
    let (stage, since, whole) = match last.ended_at {
        None => {
            let model = last.model.as_deref();
            let whole = range(conn, &to_end, model, size)?;
            (last.kind.as_str(), last.started_at, whole)
        }
        Some(ended_at) => {
            let whole = range(conn, &review, None, size)?;
            ("review", ended_at.max(goes_on), whole)
        }
    };
    let elapsed = whole_minutes(now - since);
    Ok(whole.and_then(|whole| whole.left(stage, elapsed, elapsed, 0)))
}

/// What is left of each goal of `goes_on` that runs, by goal: as many cards as are not done
/// yet, less the time since the last one was done or since the goal goes on. One that was done
/// before and runs again after an undo is left out, as it is in [`record_goal`].
pub(crate) fn goals_left(
    conn: &Connection,
    goes_on: &GoesOn,
    now: f64,
) -> Result<HashMap<String, EtaEstimate>, StoreError> {
    let mut left = HashMap::new();
    let Some(card) = range(conn, GOAL_CARD, None, None)? else {
        return Ok(left);
    };
    // A test card is done with its pin.
    let mut stmt = conn.prepare(
        "SELECT g.id, MIN(c.created_at), SUM(c.state NOT IN ('merged', 'pinned')), \
             MAX(CASE WHEN c.state IN ('merged', 'pinned') THEN c.updated_at END) \
         FROM goals g JOIN cards c ON c.goal_id = g.id \
         WHERE g.phase = 'running' AND c.state != 'cancelled' AND NOT EXISTS ( \
             SELECT 1 FROM briefings b WHERE b.goal_id = g.id AND b.scope = 'goal_done') \
         GROUP BY g.id",
    )?;
    let mut again = conn.prepare(
        "SELECT COUNT(*) FROM attempts a JOIN cards c ON c.id = a.card_id \
         WHERE c.goal_id = ?1 AND a.started_at > ?2 AND EXISTS ( \
             SELECT 1 FROM attempts b WHERE b.card_id = a.card_id AND b.started_at < a.started_at)",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let (goal_id, launched, open): (String, f64, f64) = (r.get(0)?, r.get(1)?, r.get(2)?);
        let Some(&since) = goes_on.get(&goal_id).filter(|_| open > 0.0) else {
            continue;
        };
        let since = r
            .get::<_, Option<f64>>(3)?
            .map_or(since, |at| since.max(at));
        let elapsed = whole_minutes(now - launched);
        let worked = (launched + elapsed - since).max(0.0);
        let retries = again.query_row((&goal_id, since), |r| r.get(0))?;
        if let Some(eta) = card.times(open).left("run", elapsed, worked, retries) {
            left.insert(goal_id, eta);
        }
    }
    Ok(left)
}

/// Seconds in whole minutes, since each change of an estimate goes to every screen.
fn whole_minutes(seconds: f64) -> f64 {
    (seconds / 60.0).floor().max(0.0) * 60.0
}

/// How long the step `run` before a launch takes from its start to its end.
pub(crate) fn step(conn: &Connection, run: &StepRun) -> Result<Option<EtaEstimate>, StoreError> {
    let whole = range(conn, run.stage, run.model.as_deref(), None)?;
    Ok(whole.map(|whole| whole.whole(run.stage)))
}

/// The estimate of a goal whose cards are not known yet.
pub(crate) fn goal(conn: &Connection, first: EtaEstimate) -> Result<EtaEstimate, StoreError> {
    learned(conn, first, GOAL, 1)
}

/// The estimates of a plan by the number of its cards.
pub(crate) fn plan(conn: &Connection, plan: &mut PlanPreview) -> Result<(), StoreError> {
    use orch_contract::Milestone::M1;
    let demo = plan.cards.iter().filter(|c| c.milestone == M1).count();
    for (eta, cards) in [
        (&mut plan.m1_eta, demo),
        (&mut plan.total_eta, plan.cards.len()),
    ] {
        *eta = learned(conn, eta.clone(), GOAL_CARD, cards)?;
        // §27.14: only the estimate of a design, before its cards are known, is provisional.
        eta.provisional = false;
    }
    Ok(())
}

/// `first`, with the range of `times` such steps once enough of them were measured.
fn learned(
    conn: &Connection,
    first: EtaEstimate,
    stage: &str,
    times: usize,
) -> Result<EtaEstimate, StoreError> {
    if times == 0 {
        return Ok(first);
    }
    Ok(match range(conn, stage, None, None)? {
        Some(one) => EtaEstimate {
            provisional: first.provisional,
            ..one.times(times as f64).whole(&first.stage)
        },
        None => first,
    })
}

/// How long a step takes, in seconds: from the first quarter of its records to the third, so
/// that one odd run does not count.
struct Range {
    min: f64,
    middle: f64,
    max: f64,
}

/// The range of a step, or `None` before enough runs of it were measured.
fn range(
    conn: &Connection,
    stage: &str,
    model: Option<&str>,
    size: Option<&str>,
) -> Result<Option<Range>, StoreError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(None);
    }
    let mut took: Vec<f64> = v4::list_duration_stats(conn, stage, model, size)?
        .iter()
        .map(|row| row.duration_s)
        .collect();
    if took.len() < ENOUGH {
        return Ok(None);
    }
    took.sort_by(f64::total_cmp);
    let last = took.len() - 1;
    Ok(Some(Range {
        min: took[last / 4],
        middle: took[last / 2],
        max: took[(3 * last).div_ceil(4)],
    }))
}

impl Range {
    fn times(&self, times: f64) -> Self {
        Self {
            min: self.min * times,
            middle: self.middle * times,
            max: self.max * times,
        }
    }

    /// The whole of it.
    fn whole(&self, stage: &str) -> EtaEstimate {
        EtaEstimate {
            stage: stage.to_owned(),
            elapsed_s: 0,
            min_s: Some(self.min.floor() as u64),
            max_s: Some(self.max.ceil() as u64),
            tier: Some(match self.middle {
                t if t < 1200.0 => EstimateTier::Short,
                t if t <= 2400.0 => EstimateTier::Medium,
                _ => EstimateTier::Long,
            }),
            provisional: false,
            overrun_reason: None,
            from_history: true,
        }
    }

    /// What is left of it after `worked` seconds, `elapsed` seconds after its start. Past its end
    /// there is no range: only `retries`, when they are why.
    fn left(&self, stage: &str, elapsed: f64, worked: f64, retries: i64) -> Option<EtaEstimate> {
        let late = self.max <= worked;
        if late && retries == 0 {
            return None;
        }
        let rest = |end: f64| (!late).then(|| (end - worked).max(0.0) as u64);
        let retrying = || {
            message(
                MessageKey::EtaOverrunRetrying,
                &[("retries", Scalar::Int(retries))],
            )
        };
        Some(EtaEstimate {
            elapsed_s: elapsed as u64,
            min_s: rest(self.min.floor()),
            max_s: rest(self.max.ceil()),
            tier: None,
            overrun_reason: late.then(retrying),
            ..self.whole(stage)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first() -> EtaEstimate {
        EtaEstimate {
            stage: "blueprint".to_owned(),
            elapsed_s: 0,
            min_s: None,
            max_s: None,
            tier: Some(EstimateTier::Medium),
            provisional: true,
            overrun_reason: None,
            from_history: false,
        }
    }

    #[test]
    fn a_range_needs_enough_records_and_leaves_the_odd_run_out() {
        let mut db = Connection::open_in_memory().unwrap();
        orch_store::migrate(&mut db).unwrap();
        for took in [600.0, 900.0] {
            record(&mut db, GOAL, None, None, took, took);
        }
        // A clock that went back, another stage and another model are no records of it.
        record(&mut db, GOAL, None, None, -5.0, 1.0);
        record(&mut db, "check", None, Some(Size::Small), 5.0, 1.0);
        record(&mut db, GOAL, Some("model-a"), None, 5.0, 1.0);
        assert_eq!(goal(&db, first()).unwrap(), first());

        for took in [1000.0, 90_000.0] {
            record(&mut db, GOAL, None, None, took, took);
        }
        assert_eq!(goal(&db, first()).unwrap(), first());

        record(&mut db, GOAL, None, None, 1100.0, 1100.0);
        let eta = goal(&db, first()).unwrap();
        assert_eq!((eta.min_s, eta.max_s), (Some(900), Some(1100)));
        assert_eq!(eta.tier, Some(EstimateTier::Short));
        assert!(eta.from_history && eta.provisional);
    }

    #[test]
    fn one_odd_run_is_never_an_end_of_the_range() {
        for odd in [1.0, 90_000.0] {
            let mut db = Connection::open_in_memory().unwrap();
            orch_store::migrate(&mut db).unwrap();
            record(&mut db, GOAL, None, None, odd, 1.0);
            for n in 0..11 {
                let took = 600.0 + 10.0 * f64::from(n);
                record(&mut db, GOAL, None, None, took, 1.0);
                let eta = goal(&db, first()).unwrap();
                for end in [eta.min_s, eta.max_s].into_iter().flatten() {
                    assert!((600..=700).contains(&end), "{odd} among {n} more: {eta:?}");
                }
            }
        }
    }

    #[test]
    fn a_goal_teaches_how_long_it_takes_when_it_is_done_for_the_first_time() {
        let mut db = Connection::open_in_memory().unwrap();
        orch_store::migrate(&mut db).unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state,
                 created_at, updated_at)
               VALUES ('C1', 'G1', 'R1', 'L1', 'a', 'build', '{}', 'merged', 100, 1),
                 ('C2', 'G1', 'R1', 'L2', 'b', 'build', '{}', 'merged', 160, 1),
                 ('C3', 'G1', 'R1', 'L3', 'c', 'build', '{}', 'cancelled', 50, 1);",
        )
        .unwrap();
        let briefed = |db: &Connection, id: &str| {
            let sql = "INSERT INTO briefings (id, scope, goal_id, period_from, period_to,
                 payload_json, created_at) VALUES (?1, 'goal_done', 'G1', 0, 1, '{}', 1)";
            db.execute(sql, [id]).unwrap();
        };
        briefed(&db, "B1");
        record_goal(&mut db, "G1", 1300.0);
        record_goal(&mut db, "G2", 1300.0);
        // Undone and finished again days later.
        briefed(&db, "B2");
        record_goal(&mut db, "G1", 200_000.0);
        let took = |stage| -> Vec<f64> {
            let rows = v4::list_duration_stats(&db, stage, None, None).unwrap();
            rows.iter().map(|row| row.duration_s).collect()
        };
        assert_eq!((took(GOAL), took(GOAL_CARD)), (vec![1200.0], vec![600.0]));
    }
}
