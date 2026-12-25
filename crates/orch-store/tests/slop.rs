//! The slop report reads where worker tokens went and changes nothing.

use orch_store::slop::{Bucket, FarOff, Spend, cache_read_share, far_off, report};
use orch_store::{Connection, StoreError, migrate, write};

fn db() -> Result<Connection, StoreError> {
    let mut db = Connection::open_in_memory()?;
    migrate(&mut db)?;
    write(&mut db, |tx| {
        tx.execute_batch(
            "INSERT INTO repos(id, source_path, canonical_path, default_branch, created_at)
                 VALUES ('R1', 'src', 'r.git', 'main', 1);
             INSERT INTO goals(id, repo_id, prompt, state, allowed_effects, created_at, updated_at)
                 VALUES ('G1', 'R1', 'goal', 'active', '[]', 1, 1);
             INSERT INTO lineages(id, repo_id, owns_paths, test_ids, created_at, updated_at)
                 VALUES ('L1', 'R1', '[]', '[]', 1, 1);
             INSERT INTO cards(id, goal_id, repo_id, lineage_id, slug, kind, spec, state, created_at, updated_at)
                 VALUES ('M1', 'G1', 'R1', 'L1', 'm1', 'build', '{}', 'merged', 1, 1),
                        ('M2', 'G1', 'R1', 'L1', 'm2', 'build', '{}', 'merged', 1, 1),
                        ('X1', 'G1', 'R1', 'L1', 'x1', 'build', '{}', 'cancelled', 1, 1),
                        ('O1', 'G1', 'R1', 'L1', 'o1', 'build', '{}', 'ready', 1, 1);",
        )?;
        Ok(())
    })?;
    Ok(db)
}

/// (id, card, outcome, counts_as_failure, tokens_in, tokens_out, cache_read, started, ended)
type Attempt = (
    &'static str,
    &'static str,
    &'static str,
    i64,
    Option<i64>,
    i64,
    i64,
    f64,
    Option<f64>,
);

fn add(db: &mut Connection, rows: &[Attempt]) -> Result<(), StoreError> {
    write(db, |tx| {
        for (id, card, outcome, fail, tin, tout, cache, started, ended) in rows {
            tx.execute(
                "INSERT INTO attempts(id, card_id, lineage_id, role, offering_id, host_id, base_sha,
                     start_tree, started_at, ended_at, outcome, counts_as_failure, tokens_in,
                     tokens_out, cache_read_tokens, cache_write_tokens, usd_est)
                 VALUES (?, ?, 'L1', 'build', 'o', 'h', 'b', 't', ?, ?, ?, ?, ?, ?, ?, 10, 0.5)",
                rusqlite::params![
                    id,
                    card,
                    started,
                    ended,
                    outcome,
                    fail,
                    tin,
                    tin.map(|_| *tout),
                    cache
                ],
            )?;
        }
        Ok(())
    })
}

fn spend(r: &orch_store::slop::SlopReport, b: Bucket) -> Spend {
    r.by_bucket
        .iter()
        .find(|(x, _)| *x == b)
        .map(|(_, s)| s.clone())
        .unwrap_or_default()
}

#[test]
fn strikes_not_outcomes_mark_failed_attempts_and_merged_cards_carry_their_failures()
-> Result<(), StoreError> {
    let mut db = db()?;
    add(
        &mut db,
        &[
            // M1: a rejected attempt (outcome stays succeeded), then the one that merged.
            ("A1", "M1", "succeeded", 0, Some(100), 50, 7, 1.0, Some(2.0)),
            ("A2", "M1", "succeeded", 0, Some(200), 90, 0, 3.0, Some(4.0)),
            // M2: a worker failure and a quota stop, then the merge.
            ("A3", "M2", "task_fail", 1, Some(40), 0, 0, 5.0, Some(6.0)),
            ("A4", "M2", "quota_exhausted", 0, None, 0, 0, 7.0, Some(8.0)),
            ("A5", "M2", "succeeded", 0, Some(60), 30, 0, 9.0, Some(10.0)),
            ("A6", "X1", "succeeded", 0, Some(5), 5, 0, 11.0, Some(12.0)),
            ("A7", "O1", "succeeded", 0, Some(1), 1, 0, 13.0, Some(14.0)),
            // Still running: not counted.
            ("A8", "O1", "succeeded", 0, Some(999), 999, 0, 15.0, None),
        ],
    )?;
    write(&mut db, |tx| {
        tx.execute(
            "INSERT INTO lineage_strikes(lineage_id, card_id, attempt_id, created_at)
             VALUES ('L1', 'M1', 'A1', 2)",
            [],
        )?;
        Ok(())
    })?;
    let r = report(&db, None)?;
    assert_eq!(r.total.attempts, 7);
    // tokens = in + out + cache writes (10 each); cache reads apart. An attempt with no
    // recorded usage counts as an attempt, not as tokens.
    let failed = spend(&r, Bucket::Failed);
    assert_eq!(
        (failed.attempts, failed.tokens, failed.cache_read),
        (2, 210, 7)
    );
    let delivered = spend(&r, Bucket::Delivered);
    assert_eq!((delivered.attempts, delivered.tokens), (2, 400));
    let uncounted = spend(&r, Bucket::Uncounted);
    assert_eq!(
        (uncounted.attempts, uncounted.unmeasured, uncounted.tokens),
        (1, 1, 0)
    );
    assert_eq!(spend(&r, Bucket::Abandoned).tokens, 20);
    assert_eq!(spend(&r, Bucket::Pending).tokens, 12);
    assert_eq!(r.total.tokens, 642);
    assert_eq!(r.merged_cards, 2);
    assert_eq!(r.merged_card_spend.tokens, 610);
    assert_eq!(r.tokens_per_merged_card(), Some(305.0));
    let share = r.waste_share().unwrap();
    assert!((share - 230.0 / 642.0).abs() < 1e-12);
    let outcomes: Vec<_> = r
        .by_outcome
        .iter()
        .map(|(o, s)| (o.as_str(), s.attempts))
        .collect();
    assert_eq!(
        outcomes,
        [("quota_exhausted", 1), ("succeeded", 5), ("task_fail", 1)]
    );
    assert!((r.total.usd_est - 3.5).abs() < 1e-12);
    Ok(())
}

#[test]
fn a_window_and_an_empty_database_give_no_ratios() -> Result<(), StoreError> {
    let mut db = db()?;
    let empty = report(&db, None)?;
    assert_eq!(empty.total, Spend::default());
    assert_eq!(empty.tokens_per_merged_card(), None);
    assert_eq!(empty.waste_share(), None);
    add(
        &mut db,
        &[
            ("A1", "M1", "succeeded", 0, Some(100), 0, 0, 1.0, Some(2.0)),
            ("A2", "O1", "transient", 0, Some(5), 0, 0, 20.0, Some(21.0)),
        ],
    )?;
    let late = report(&db, Some(10.0))?;
    assert_eq!(late.total.attempts, 1);
    assert_eq!(late.merged_cards, 0);
    assert_eq!(late.tokens_per_merged_card(), None);
    assert_eq!(late.waste_share(), Some(1.0));
    Ok(())
}

#[test]
fn judge_runs_are_a_separate_total_from_the_ledger() -> Result<(), StoreError> {
    use orch_store::work::{LedgerRow, Usage, ledger_append};
    let mut db = db()?;
    write(&mut db, |tx| {
        let call = |tokens_in, ts, attempt_id, role: Option<&str>| {
            let row = LedgerRow {
                attempt_id,
                offering_id: "judge",
                usage: Usage {
                    tokens_in,
                    tokens_out: 5,
                    cache_read_tokens: 7,
                    cache_write_tokens: 1,
                    usd_est: Some(0.25),
                    ..Usage::default()
                },
                duration_s: Some(3.0),
            };
            let id = ledger_append(tx, &row, ts)?;
            orch_store::v4::set_ledger_role_tag(tx, id, role)
        };
        call(100, 10.0, None, None)?;
        call(40, 50.0, Some("A1"), Some("verify"))?;
        // A worker's turn and a planner's are no judge's.
        call(1000, 50.0, Some("A1"), Some("build"))?;
        call(1000, 50.0, None, Some("plan"))?;
        Ok(())
    })?;
    let all = report(&db, None)?;
    assert_eq!(all.judge.attempts, 2);
    assert_eq!(all.judge.tokens, 100 + 5 + 1 + 40 + 5 + 1);
    assert_eq!(all.judge.cache_read, 14);
    assert!((all.judge.usd_est - 0.5).abs() < 1e-9);
    // Worker totals never include verifier rows.
    assert_eq!(all.total, Spend::default());
    let late = report(&db, Some(20.0))?;
    assert_eq!(late.judge.attempts, 1);
    assert_eq!(late.judge.tokens, 46);
    Ok(())
}

#[test]
fn a_window_that_is_not_a_number_is_refused_not_reported_empty() -> Result<(), StoreError> {
    let mut db = db()?;
    add(
        &mut db,
        &[("A1", "M1", "succeeded", 0, Some(100), 0, 0, 1.0, Some(2.0))],
    )?;
    // NaN binds as NULL: unguarded, the report would say nothing was spent.
    assert!(matches!(
        report(&db, Some(f64::NAN)),
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(report(&db, Some(f64::NEG_INFINITY))?.total.attempts, 1);
    assert_eq!(report(&db, Some(f64::INFINITY))?.total.attempts, 0);
    Ok(())
}

#[test]
fn a_reverted_card_was_not_delivered() -> Result<(), StoreError> {
    let mut db = db()?;
    add(
        &mut db,
        &[
            ("A1", "M1", "succeeded", 0, Some(90), 0, 0, 1.0, Some(2.0)),
            ("A2", "M2", "succeeded", 0, Some(290), 0, 0, 1.0, Some(2.0)),
        ],
    )?;
    let merge = |db: &Connection, id: &str, card: &str, of: Option<&str>| {
        db.execute(
            "INSERT INTO merges(id, card_id, repo_id, status, candidate_sha, \
                 expected_old_sha, enqueued_at, updated_at, revert_of) \
             VALUES (?1, ?2, 'R1', 'merged', ?1, 'o', 1, 1, ?3)",
            rusqlite::params![id, card, of],
        )
        .map(drop)
    };
    merge(&db, "G1", "M1", None)?;
    merge(&db, "G2", "M2", None)?;
    merge(&db, "G3", "M2", Some("G2"))?;
    let after = report(&db, None)?;
    assert_eq!(after.merged_cards, 1);
    assert_eq!(after.tokens_per_merged_card(), Some(100.0));
    assert_eq!(after.waste_share(), Some(0.75));
    // It was put back in another merge.
    merge(&db, "G4", "M2", None)?;
    assert_eq!(report(&db, None)?.merged_cards, 2);
    Ok(())
}

#[test]
fn the_cache_share_is_of_all_that_was_read() -> Result<(), StoreError> {
    let db = db()?;
    assert_eq!(cache_read_share(&db, 0.0)?, None);
    for (ts, read, cached) in [(1.0, 900, 0), (10.0, 100, 800), (11.0, 0, 100)] {
        db.execute(
            "INSERT INTO ledger(ts, offering_id, tokens_in, tokens_out, cache_read_tokens) \
             VALUES (?1, 'o', ?2, 5000, ?3)",
            rusqlite::params![ts, read, cached],
        )?;
    }
    assert_eq!(cache_read_share(&db, 10.0)?, Some(0.9));
    Ok(())
}

/// §12: thirty done cards of the size say what one costs, whatever paid for them.
#[test]
fn a_card_far_over_the_median_of_its_size_is_found() -> Result<(), StoreError> {
    let db = db()?;
    let card = |id: &str, size: &str, state: &str, calls: &[i64]| {
        db.execute(
            "INSERT INTO cards(id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
                 created_at, updated_at) \
             VALUES (?1, 'G1', 'R1', 'L1', ?1, 'build', json_object('size_planned', ?2), ?3, 1, 1)",
            [id, size, state],
        )?;
        db.execute(
            "INSERT INTO attempts(id, card_id, lineage_id, role, offering_id, host_id, base_sha, \
                 start_tree, started_at) VALUES ('A' || ?1, ?1, 'L1', 'build', 'o', 'h', '', '', 1)",
            [id],
        )?;
        // The worker's call, then those of its judges. Reading the cache costs next to nothing.
        for tokens in calls {
            db.execute(
                "INSERT INTO ledger(ts, attempt_id, offering_id, tokens_in, tokens_out, \
                     cache_write_tokens, cache_read_tokens) \
                 VALUES (1, 'A' || ?1, 'o', ?2 - 2, 1, 1, 900000)",
                rusqlite::params![id, tokens],
            )?;
        }
        Ok::<_, StoreError>(())
    };
    card("now", "small", "running", &[900, 101])?;
    card("big", "large", "running", &[9000])?;
    for n in 0..29 {
        card(&format!("s{n}"), "small", "merged", &[60, 40])?;
    }
    // Neither a card that was given up nor one that nothing measured is of the thirty.
    card("gone", "small", "cancelled", &[5])?;
    card("none", "small", "merged", &[])?;
    assert_eq!(far_off(&db, "now")?, None);
    card("last", "small", "pinned", &[5000])?;
    let found = FarOff {
        tokens: 1001.0,
        usual: 100.0,
    };
    assert_eq!(far_off(&db, "now")?, Some(found));
    assert_eq!(far_off(&db, "s0")?, None);
    // No other card is of that size.
    assert_eq!(far_off(&db, "big")?, None);
    db.execute(
        "DELETE FROM ledger WHERE attempt_id = 'Anow' AND tokens_in < 200",
        [],
    )?;
    assert_eq!(far_off(&db, "now")?, None);
    Ok(())
}
