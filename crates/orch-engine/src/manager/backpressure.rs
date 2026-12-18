//! Estimate the wait for new builds from completed merges (§12, core.py).

use orch_store::Connection;
use serde::Deserialize;

#[derive(Deserialize)]
struct Policy {
    #[serde(default)]
    merge_queue: Queue,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Queue {
    backpressure_enabled: Option<bool>,
    backpressure_threshold_min: Option<u64>,
}

pub(super) fn blocked(conn: &Connection, repo: &str, policy: &str) -> Option<bool> {
    let queue = toml::from_str::<Policy>(policy).ok()?.merge_queue;
    let minutes = queue.backpressure_threshold_min.unwrap_or(60);
    if minutes == 0 {
        return None;
    }
    if queue.backpressure_enabled == Some(false) {
        return Some(false);
    }
    let queued: i64 = conn
        .query_row(
            "SELECT count(*) FROM merges WHERE repo_id = ? AND status IN ('queued', 'committing')",
            [repo],
            |r| r.get(0),
        )
        .ok()?;
    if queued == 0 {
        return Some(false);
    }

    // The eleventh row bounds the oldest of the ten service times.
    let mut query = conn
        .prepare(
            "SELECT enqueued_at, merged_at FROM merges WHERE repo_id = ? AND status = 'merged'
             AND merged_at IS NOT NULL ORDER BY merged_at DESC LIMIT 11",
        )
        .ok()?;
    let rows = query
        .query_map([repo], |r| Ok((r.get::<_, f64>(0)?, r.get::<_, f64>(1)?)))
        .ok()?
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let per = if rows.len() < 3 {
        300.0
    } else {
        let mut times = Vec::new();
        for (i, &(enqueued, merged)) in rows.iter().take(10).enumerate() {
            let start = rows
                .get(i + 1)
                .map_or(enqueued, |prev| enqueued.max(prev.1));
            times.push((merged - start).max(0.0));
        }
        times.sort_by(f64::total_cmp);
        let n = times.len();
        (times[(n - 1) / 2] + times[n / 2]) / 2.0
    };
    Some(queued as f64 * per > minutes as f64 * 60.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn back_to_back_merges_count_only_their_service_time() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE merges(repo_id, status, enqueued_at, merged_at);
             INSERT INTO merges VALUES ('R1','merged',0,1800),('R1','merged',0,3600),
                ('R1','merged',0,5400),('R1','queued',6000,NULL),('R1','queued',6000,NULL),
                ('R2','queued',6000,NULL),('R1','failed',0,NULL);",
        )
        .unwrap();
        assert_eq!(blocked(&db, "R1", ""), Some(false));
        db.execute(
            "INSERT INTO merges VALUES ('R1','committing',6000,NULL)",
            [],
        )
        .unwrap();
        assert_eq!(blocked(&db, "R1", ""), Some(true));
        assert_eq!(
            blocked(&db, "R1", "[merge_queue]\nbackpressure_enabled=false"),
            Some(false)
        );
        // R2 has no history and uses the five-minute prior.
        assert_eq!(
            blocked(&db, "R2", "[merge_queue]\nbackpressure_threshold_min=5"),
            Some(false)
        );
        assert_eq!(
            blocked(&db, "R2", "[merge_queue]\nbackpressure_threshold_min=4"),
            Some(true)
        );
    }

    #[test]
    fn invalid_queue_policy_or_unreadable_ledger_is_not_a_clear_queue() {
        let db = Connection::open_in_memory().unwrap();
        assert_eq!(blocked(&db, "R1", ""), None);
        db.execute("CREATE TABLE merges(repo_id, status)", [])
            .unwrap();
        for bad in [
            "backpressure_threshold_min=0",
            "backpressure_enabled=1",
            "unknown=true",
        ] {
            let text = format!("[merge_queue]\n{bad}");
            assert_eq!(blocked(&db, "R1", &text), None);
        }
    }
}
