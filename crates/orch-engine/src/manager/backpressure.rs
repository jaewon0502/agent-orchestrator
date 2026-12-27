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

/// The seconds one of the last ten merges took once its turn had come, `None` with too few. The
/// rows an undo writes took no time.
fn merge_time(conn: &Connection, repo: &str) -> Result<Option<f64>, StoreError> {
    let own = if orch_store::user_version(conn)? >= 4 {
        "AND revert_of IS NULL"
    } else {
        ""
    };
    // The eleventh row bounds the oldest of the ten service times.
    let mut query = conn.prepare(&format!(
        "SELECT enqueued_at, merged_at FROM merges WHERE repo_id = ? AND status = 'merged'
         AND merged_at IS NOT NULL {own} ORDER BY merged_at DESC LIMIT 11",
    ))?;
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

/// The last ten cards of the repository `?1` that were merged.
const LAST: &str = "SELECT card_id, enqueued_at, merged_at FROM merges WHERE repo_id = ?1 \
     AND status = 'merged' AND merged_at IS NOT NULL AND revert_of IS NULL \
     ORDER BY merged_at DESC LIMIT 10";

/// The seconds one of the last ten merged cards took to be checked, judged and merged, `None`
/// with too few. While another card was in review this one waited, and a person who had to let
/// it merge answered between its verdict and its time in the queue.
fn review_time(conn: &Connection, repo: &str) -> Result<Option<f64>, StoreError> {
    let mut query = conn.prepare(&format!(
        "SELECT m.card_id, m.enqueued_at, m.merged_at, a.ended_at,
             (SELECT MAX(created_at) FROM verdicts WHERE card_id = m.card_id
                  AND created_at BETWEEN a.ended_at AND m.enqueued_at)
         FROM ({LAST}) m JOIN attempts a ON a.card_id = m.card_id
         WHERE a.ended_at = (SELECT MAX(ended_at) FROM attempts WHERE card_id = m.card_id
             AND outcome = 'succeeded' AND ended_at <= m.enqueued_at) GROUP BY m.card_id"
    ))?;
    let cards = query
        .query_map([repo], |r| {
            let (enqueued, judged): (f64, Option<f64>) = (r.get(1)?, r.get(4)?);
            let review = (r.get(3)?, judged.unwrap_or(enqueued));
            Ok((r.get(0)?, review, (enqueued, r.get(2)?)))
        })?
        .collect::<Result<Vec<(String, (f64, f64), (f64, f64))>, _>>()?;
    let since = cards.iter().map(|c| c.1.0).fold(f64::INFINITY, f64::min);
    // When a check, a judge or a merge of a card was over.
    let mut query = conn.prepare(
        "SELECT * FROM (
             SELECT v.card_id, v.created_at AS at FROM verdicts v JOIN cards c ON c.id = v.card_id
                 WHERE c.repo_id = ?1
             UNION ALL SELECT card_id, checked_at FROM check_results
                 WHERE repo_id = ?1 AND card_id IS NOT NULL
             UNION ALL SELECT card_id, merged_at FROM merges
                 WHERE repo_id = ?1 AND status = 'merged' AND revert_of IS NULL)
         WHERE at > ?2",
    )?;
    let ends = query
        .query_map((repo, since), |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<Vec<(String, f64)>, _>>()?;
    let own = |card: &str, (from, to): (f64, f64)| {
        let others = ends.iter().filter(|(of, at)| of != card && *at < to);
        (to - others.map(|(_, at)| *at).fold(from, f64::max)).max(0.0)
    };
    let times = cards
        .iter()
        .map(|(card, review, merge)| own(card, *review) + own(card, *merge));
    Ok(median(times.collect()))
}

/// How many workers the review and the merges of `repo` keep up with (§12): cards are checked,
/// judged and merged one at a time, so as many as go through that while a worker's attempt
/// runs. `None` with too little history.
pub(crate) fn effective_width(conn: &Connection, repo: &str) -> Result<Option<f64>, StoreError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(None);
    }
    let Some(review) = review_time(conn, repo)?.filter(|per| *per > 0.0) else {
        return Ok(None);
    };
    let mut query = conn.prepare(&format!(
        "SELECT ended_at - started_at FROM attempts WHERE outcome = 'succeeded'
         AND offering_id <> 'human' AND card_id IN (SELECT card_id FROM ({LAST}))",
    ))?;
    let took = query
        .query_map([repo], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(median(took).map(|attempt| attempt / review))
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

    /// Cards of `R1` that went through the queue.
    struct Done(Connection);

    impl Done {
        fn new() -> Self {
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
            Self(db)
        }

        /// The card `n`, whose worker ran `took` seconds until `ended`. Its verdict came at
        /// `judged`, and it was merged at `merged` after `merging` seconds in the queue.
        fn card(&self, n: u32, took: f64, ended: f64, judged: f64, merging: f64, merged: f64) {
            self.0
                .execute_batch(&format!(
                    "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state,
                        created_at, updated_at)
                        VALUES ('C{n}', 'G1', 'R1', 'L1', 'c{n}', 'build', '{{}}', 'merged', 1, 1);
                    INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id,
                        base_sha, start_tree, started_at, ended_at, outcome)
                        VALUES ('A{n}', 'C{n}', 'L1', 'build', 'o', 'h', '', '', {ended} - {took},
                            {ended}, 'succeeded'),
                            ('F{n}', 'C{n}', 'L1', 'build', 'o', 'h', '', '', 1, 2, 'transient');
                    INSERT INTO verdicts (id, card_id, attempt_id, head_sha, patch_id, diff_sha256,
                        verifier_offering, diversity, rubric_version, verdict, findings,
                        repro_tests, created_at)
                        VALUES ('V{n}', 'C{n}', 'A{n}', '', '', '', 'o', 'cross_vendor', '1',
                            'PASS', '[]', '[]', {judged});
                    INSERT INTO merges (id, repo_id, card_id, status, enqueued_at, updated_at,
                        merged_at)
                        VALUES ('M{n}', 'R1', 'C{n}', 'merged', {merged} - {merging}, 1, {merged});"
                ))
                .unwrap();
        }

        fn width(&self) -> Option<f64> {
            effective_width(&self.0, "R1").unwrap()
        }
    }

    /// §12: checks, judging and merges take one card at a time, so an attempt's time holds as
    /// many cards as workers it pays to run.
    #[test]
    fn the_width_is_the_cards_checked_judged_and_merged_in_the_time_of_an_attempt() {
        let done = Done::new();
        // `main` had not moved, so its check was not run again and the merge took a second.
        done.card(1, 1200.0, 10_000.0, 10_299.0, 1.0, 10_300.0);
        done.card(2, 4000.0, 20_000.0, 20_299.0, 1.0, 20_300.0);
        assert_eq!(done.width(), None);
        done.card(3, 900.0, 30_000.0, 30_020.0, 1.0, 30_021.0);
        assert_eq!(done.width(), Some(4.0));
        // How long the person had the folder of a card open is no worker's time.
        done.card(4, 36_000.0, 80_000.0, 80_299.0, 1.0, 80_300.0);
        done.card(5, 36_000.0, 120_000.0, 120_299.0, 1.0, 120_300.0);
        done.0
            .execute(
                "UPDATE attempts SET offering_id = 'human', host_id = 'human'
                 WHERE id IN ('A4', 'A5')",
                [],
            )
            .unwrap();
        assert_eq!(done.width(), Some(4.0));
        assert_eq!(effective_width(&done.0, "R2").unwrap(), None);
    }

    /// Three workers end at once: the second card waits for the first, the third for both, and
    /// for one whose change failed. None of that is its own time.
    #[test]
    fn the_time_a_card_waited_for_another_one_or_a_person_is_not_its_own() {
        let done = Done::new();
        done.card(1, 1200.0, 10_000.0, 10_290.0, 10.0, 10_300.0);
        done.card(2, 1200.0, 10_000.0, 10_590.0, 10.0, 10_600.0);
        done.card(3, 1200.0, 10_000.0, 11_090.0, 10.0, 11_100.0);
        done.card(4, 1200.0, 9_000.0, 10_800.0, 10.0, 90_000.0);
        done.0
            .execute_batch(
                "DELETE FROM merges WHERE id = 'M4';
                 UPDATE verdicts SET verdict = 'FAIL' WHERE id = 'V4';",
            )
            .unwrap();
        assert_eq!(done.width(), Some(4.0));
        // The person took a day to let each merge, and the time in the queue began anew.
        done.0
            .execute(
                "UPDATE merges SET enqueued_at = enqueued_at + 86400, merged_at = merged_at + 86400",
                [],
            )
            .unwrap();
        assert_eq!(done.width(), Some(4.0));
    }

    /// An undo writes a merge for each change it takes back, all at one time.
    #[test]
    fn what_an_undo_took_back_is_no_merge() {
        let done = Done::new();
        for n in 1..=10 {
            let at = f64::from(n) * 10_000.0;
            done.card(n, 1200.0, at, at + 1.0, 299.0, at + 300.0);
        }
        let before = (done.width(), merge_time(&done.0, "R1").unwrap());
        assert_eq!(before, (Some(4.0), Some(299.0)));
        done.0
            .execute_batch(
                "INSERT INTO merges (id, repo_id, card_id, status, enqueued_at, updated_at,
                     merged_at, revert_of)
                 SELECT 'R' || id, repo_id, card_id, status, 200000, 200000, 200000, id FROM merges
                 WHERE id NOT IN ('M1', 'M2', 'M3', 'M4');",
            )
            .unwrap();
        assert_eq!((done.width(), merge_time(&done.0, "R1").unwrap()), before);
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
