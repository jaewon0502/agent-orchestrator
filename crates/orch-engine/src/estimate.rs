//! How long the work takes, from what it took on this computer before (DESIGN.md §26.13, `U13`).
//! No model is asked. A step that ran to its end leaves one record under its stage, its model
//! and the size of its card (§32.1 `duration_stats`). A record only makes a later estimate
//! better, so one that cannot be stored is left out and never costs the work it measured.

use orch_contract::{EstimateTier, EtaEstimate, PlanPreview};
use orch_store::v4;
use orch_store::{Connection, StoreError, read, write};

use crate::model::{CardSpec, kind_str};
use crate::sizing::Size;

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

/// `first`, with the range of `times` such steps once enough of them were measured: from the
/// first quarter of the records to the third, so that one odd run does not count.
fn learned(
    conn: &Connection,
    mut first: EtaEstimate,
    stage: &str,
    times: usize,
) -> Result<EtaEstimate, StoreError> {
    if times == 0 || orch_store::user_version(conn)? < 4 {
        return Ok(first);
    }
    let mut took: Vec<f64> = v4::list_duration_stats(conn, stage, None, None)?
        .iter()
        .map(|row| row.duration_s * times as f64)
        .collect();
    if took.len() < ENOUGH {
        return Ok(first);
    }
    took.sort_by(f64::total_cmp);
    let last = took.len() - 1;
    first.min_s = Some(took[last / 4].floor() as u64);
    first.max_s = Some(took[(3 * last).div_ceil(4)].ceil() as u64);
    first.tier = Some(match took[last / 2] {
        t if t < 1200.0 => EstimateTier::Short,
        t if t <= 2400.0 => EstimateTier::Medium,
        _ => EstimateTier::Long,
    });
    first.from_history = true;
    Ok(first)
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
