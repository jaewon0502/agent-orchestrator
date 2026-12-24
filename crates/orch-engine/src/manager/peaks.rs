//! How much memory the workers of this machine have really taken (§17.3).
//!
//! The manager measures every running worker with the processes it started. When a worker
//! comes to its own end, its highest measurement is kept with those of its CLI and card kind;
//! once there are [`LEARN_MIN_SAMPLES`](crate::admission::LEARN_MIN_SAMPLES) of them,
//! admission counts on them instead of the prior. A worker that was stopped, or that its time
//! limit, its CLI or its login cut short, tells nothing about how large it would have grown.

use orch_store::{Connection, read, write::kv_set};

use super::engine::Result;
use crate::admission::{expected_peak, prior_peak};
use crate::model::{CardKind, kind_str};

/// The newest measurements kept for one CLI and card kind.
const KEPT: usize = 50;

fn key(harness: &str, kind: CardKind) -> String {
    format!("worker_peak:{harness}:{}", kind_str(kind))
}

fn measured(conn: &Connection, harness: &str, kind: CardKind) -> Result<Vec<i64>> {
    Ok(read::kv_get(conn, &key(harness, kind))?
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default())
}

/// The memory to set aside for a worker of `harness` on a card of `kind`.
pub(super) fn expected(conn: &Connection, harness: &str, kind: CardKind) -> Result<i64> {
    let prior = prior_peak(harness, kind, None, None);
    Ok(expected_peak(&measured(conn, harness, kind)?, prior, &[]))
}

/// What admission asks for the same worker while no other one runs: never more than the prior.
/// The measurements change only when a worker ends, so one that no longer fits in what the
/// machine has free would otherwise keep every later worker from starting, for good.
pub(super) fn alone(expected: i64, harness: &str, kind: CardKind) -> i64 {
    expected.min(prior_peak(harness, kind, None, None))
}

/// Keep the highest measurement of a worker that came to its own end.
pub(super) fn record(
    conn: &mut Connection,
    harness: &str,
    kind: CardKind,
    bytes: i64,
    now: f64,
) -> Result<()> {
    let mut all = measured(conn, harness, kind)?;
    all.push(bytes);
    all.drain(..all.len().saturating_sub(KEPT));
    orch_store::write(conn, |tx| {
        kv_set(tx, &key(harness, kind), &serde_json::json!(all), now)
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission::{GIB, LEARN_MIN_SAMPLES};

    #[test]
    fn measurements_replace_the_prior_once_there_are_enough_and_the_oldest_go() {
        let mut db = Connection::open_in_memory().unwrap();
        orch_store::migrate(&mut db).unwrap();
        let build = CardKind::Build;
        let prior = prior_peak("claude", build, None, None);
        for _ in 1..LEARN_MIN_SAMPLES {
            record(&mut db, "claude", build, GIB, 1.0).unwrap();
        }
        assert_eq!(expected(&db, "claude", build).unwrap(), prior);
        record(&mut db, "claude", build, GIB, 2.0).unwrap();
        assert_eq!(
            expected(&db, "claude", build).unwrap(),
            (GIB as f64 * 1.2) as i64
        );
        // Another CLI and another kind of card learn on their own.
        assert_eq!(expected(&db, "agy", build).unwrap(), prior);
        assert_eq!(
            expected(&db, "claude", CardKind::Test).unwrap(),
            prior_peak("claude", CardKind::Test, None, None)
        );
        for _ in 0..KEPT {
            record(&mut db, "claude", build, 3 * GIB, 3.0).unwrap();
        }
        assert_eq!(measured(&db, "claude", build).unwrap(), [3 * GIB; KEPT]);
    }
}
