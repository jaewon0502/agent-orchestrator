//! Estimate the wait for new builds from completed merges (§12, core.py).

use orch_store::{Connection, StoreError};
use serde::Deserialize;

use super::oneway;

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
    // A change that waits for the person's word keeps nobody waiting behind it (§25.5).
    let asked = oneway::waiting(conn).ok()?.into_iter().map(|w| w.card);
    let asked = asked.collect::<Vec<_>>();
    let queued: i64 = conn
        .query_row(
            "SELECT count(*) FROM merges WHERE repo_id = ? AND status IN ('queued', 'committing') \
             AND card_id NOT IN (SELECT value FROM json_each(?))",
            (repo, serde_json::to_string(&asked).ok()?),
            |r| r.get(0),
        )
        .ok()?;
    if queued == 0 {
        return Some(false);
    }

    let per = merge_time(conn, repo).ok()?.unwrap_or(300.0);
    Some(queued as f64 * per > minutes as f64 * 60.0)
}

/// Merges, and attempts, before their median says anything.
const ENOUGH: usize = 3;

fn median(mut times: Vec<f64>) -> Option<f64> {
    times.sort_by(f64::total_cmp);
    let n = times.len();
    (n >= ENOUGH).then(|| f64::midpoint(times[(n - 1) / 2], times[n / 2]))
}

/// The seconds one of the last ten merges took once its turn had come, `None` with too few.
fn merge_time(conn: &Connection, repo: &str) -> Result<Option<f64>, StoreError> {
    // The eleventh row bounds the oldest of the ten service times.
    let mut query = conn.prepare(
        "SELECT enqueued_at, merged_at FROM merges WHERE repo_id = ? AND status = 'merged'
         AND merged_at IS NOT NULL ORDER BY merged_at DESC LIMIT 11",
    )?;
    let rows = query
        .query_map([repo], |r| Ok((r.get::<_, f64>(0)?, r.get::<_, f64>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let times = rows
        .iter()
        .take(10)
        .enumerate()
        .map(|(i, &(enqueued, merged))| {
            let start = rows
                .get(i + 1)
                .map_or(enqueued, |prev| enqueued.max(prev.1));
            (merged - start).max(0.0)
        });
    Ok(median(times.collect()))
}

/// How many workers the merges of `repo` can keep up with (§12): merges go one at a time, so
/// that many a worker's attempt holds. `None` with too little history.
pub(crate) fn effective_width(conn: &Connection, repo: &str) -> Result<Option<f64>, StoreError> {
    let Some(merge) = merge_time(conn, repo)?.filter(|per| *per > 0.0) else {
        return Ok(None);
    };
    let mut query = conn.prepare(
        "SELECT ended_at - started_at FROM attempts WHERE outcome = 'succeeded'
         AND offering_id <> 'human'
         AND card_id IN (SELECT card_id FROM merges WHERE repo_id = ? AND status = 'merged'
             ORDER BY merged_at DESC LIMIT 10)",
    )?;
    let took = query
        .query_map([repo], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(median(took).map(|attempt| attempt / merge))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn back_to_back_merges_count_only_their_service_time() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE merges(repo_id, status, enqueued_at, merged_at, card_id DEFAULT 'C1');
             INSERT INTO merges(repo_id, status, enqueued_at, merged_at) VALUES ('R1','merged',0,1800),('R1','merged',0,3600),
                ('R1','merged',0,5400),('R1','queued',6000,NULL),('R1','queued',6000,NULL),
                ('R2','queued',6000,NULL),('R1','failed',0,NULL);",
        )
        .unwrap();
        assert_eq!(blocked(&db, "R1", ""), Some(false));
        db.execute(
            "INSERT INTO merges VALUES ('R1','committing',6000,NULL,'C1')",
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
    fn changes_that_wait_for_the_person_do_not_fill_the_queue() {
        let mut db = Connection::open_in_memory().unwrap();
        orch_store::migrate(&mut db).unwrap();
        db.execute_batch(
            r#"INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at)
                VALUES ('R1', 'src', 'r.git', 'main', 1);
            INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, updated_at)
                VALUES ('G1', 'R1', 'goal', 'active', '[]', 1, 1);
            INSERT INTO lineages (id, repo_id, owns_paths, test_ids, created_at, updated_at)
                VALUES ('L1', 'R1', '[]', '[]', 1, 1);
            INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, created_at, updated_at)
                VALUES ('C1', 'G1', 'R1', 'L1', 'a', 'build', '{}', 'queued', 1, 1),
                       ('C2', 'G1', 'R1', 'L1', 'b', 'build', '{}', 'queued', 1, 1);
            INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, base_sha, start_tree,
                started_at, outcome, result_tree, one_way_json)
                VALUES ('A1', 'C1', 'L1', 'build', 'o', 'h', '', '', 1, 'succeeded', 't',
                    '[{"kind":"license","paths":["LICENSE"],"why":{"key":"one_way.license.why"},
                       "undo":{"key":"one_way.license.undo"},"judge_note":null}]');
            INSERT INTO merges (id, repo_id, card_id, status, enqueued_at, updated_at)
                VALUES ('M1', 'R1', 'C1', 'queued', 1, 1), ('M2', 'R1', 'C2', 'queued', 1, 1);"#,
        )
        .unwrap();
        let policy = "[merge_queue]\nbackpressure_threshold_min=5";
        assert_eq!(blocked(&db, "R1", policy), Some(false));
        // Nobody is asked in Auto, so both are in the queue.
        db.execute("UPDATE goals SET approval_mode = 'auto'", [])
            .unwrap();
        assert_eq!(blocked(&db, "R1", policy), Some(true));
    }

    /// §12: a merge at a time, so an attempt's time holds as many merges as workers it pays to run.
    #[test]
    fn the_width_is_the_merges_in_the_time_of_an_attempt() {
        let mut db = Connection::open_in_memory().unwrap();
        orch_store::migrate(&mut db).unwrap();
        db.execute_batch(
            "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at)
                VALUES ('R1', 'src', 'r.git', 'main', 1);
            INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, updated_at)
                VALUES ('G1', 'R1', 'goal', 'active', '[]', 1, 1);
            INSERT INTO lineages (id, repo_id, owns_paths, test_ids, created_at, updated_at)
                VALUES ('L1', 'R1', '[]', '[]', 1, 1);",
        )
        .unwrap();
        let merged = |n: u32, took: f64, merging: f64| {
            let done = f64::from(n) * 10_000.0;
            db.execute_batch(&format!(
                "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state,
                    created_at, updated_at)
                    VALUES ('C{n}', 'G1', 'R1', 'L1', 'c{n}', 'build', '{{}}', 'merged', 1, 1);
                INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, base_sha,
                    start_tree, started_at, ended_at, outcome)
                    VALUES ('A{n}', 'C{n}', 'L1', 'build', 'o', 'h', '', '', 5, {took} + 5,
                        'succeeded'),
                        ('F{n}', 'C{n}', 'L1', 'build', 'o', 'h', '', '', 1, 2, 'transient');
                INSERT INTO merges (id, repo_id, card_id, status, enqueued_at, updated_at, merged_at)
                    VALUES ('M{n}', 'R1', 'C{n}', 'merged', {done} - {merging}, 1, {done});"
            ))
            .unwrap();
        };
        merged(1, 900.0, 200.0);
        merged(2, 4000.0, 100.0);
        assert_eq!(effective_width(&db, "R1").unwrap(), None);
        merged(3, 1000.0, 9.0);
        assert_eq!(effective_width(&db, "R1").unwrap(), Some(10.0));
        // How long the person had the folder of a card open is no worker's time.
        merged(4, 36_000.0, 150.0);
        merged(5, 36_000.0, 100.0);
        db.execute(
            "UPDATE attempts SET offering_id = 'human', host_id = 'human' WHERE id IN ('A4', 'A5')",
            [],
        )
        .unwrap();
        assert_eq!(effective_width(&db, "R1").unwrap(), Some(10.0));
        assert_eq!(effective_width(&db, "R2").unwrap(), None);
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
