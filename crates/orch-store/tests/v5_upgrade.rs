//! Schema 5 (`migrations/V5.sql`) on a version 4 database that already has rows.

use orch_store::Connection;

/// Every value of `table`, rows in `rowid` order, only the columns version 4 had.
fn rows(conn: &Connection, table: &str, columns: &[String]) -> Vec<Vec<String>> {
    let sql = format!(
        "SELECT {} FROM {table} ORDER BY rowid",
        columns
            .iter()
            .map(|c| format!("quote({c})"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let mut stmt = conn.prepare(&sql).unwrap();
    stmt.query_map([], |r| (0..columns.len()).map(|i| r.get(i)).collect())
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn columns(conn: &Connection, table: &str) -> Vec<String> {
    let mut stmt = conn
        .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
        .unwrap();
    stmt.query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn a_version_4_database_keeps_its_rows_and_gets_empty_new_columns() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
    assert_eq!(orch_store::migrate_to(&mut conn, 4).unwrap(), 4);
    conn.execute_batch(
        "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at)
           VALUES ('R1', '/tmp/r1', '/tmp/r1.git', 'main', 1.0);
         INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, updated_at, phase)
           VALUES ('G1', 'R1', 'p', 'done', '[]', 1.0, 2.0, 'done'),
                  ('G2', 'R1', 'q', 'active', '[]', 3.0, 3.0, 'running');
         INSERT INTO lineages (id, repo_id, owns_paths, test_ids, created_at, updated_at)
           VALUES ('L1', 'R1', '[]', '[]', 1.0, 1.0);
         INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, created_at, updated_at)
           VALUES ('C1', 'G1', 'R1', 'L1', 's', 'build', '{}', 'merged', 1.0, 2.0);
         INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, base_sha, start_tree, started_at)
           VALUES ('A1', 'C1', 'L1', 'worker', 'x', 'local', 'aa', 'bb', 1.0);
         INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, role_tag)
           VALUES (1.0, 'A1', 'x', 10, 'build'), (2.0, NULL, 'x', 20, 'plan');",
    )
    .unwrap();
    let tables = ["goals", "attempts", "ledger"];
    let old: Vec<_> = tables.iter().map(|t| columns(&conn, t)).collect();
    let before: Vec<_> = tables
        .iter()
        .zip(&old)
        .map(|(t, c)| rows(&conn, t, c))
        .collect();

    let follows = |conn: &Connection| orch_store::read::follows_goal(conn, "G2").unwrap();
    assert_eq!(follows(&conn), None, "no such column yet");
    let outcome = orch_store::migrate_with_report(&mut conn).unwrap();
    assert_eq!((outcome.from, outcome.to), (4, orch_store::SCHEMA_VERSION));
    // The backup belongs to the step from version 3, which the Python program cannot undo.
    assert_eq!(outcome.backup, None);

    let after: Vec<_> = tables
        .iter()
        .zip(&old)
        .map(|(t, c)| rows(&conn, t, c))
        .collect();
    assert_eq!(after, before);
    for (table, column) in [
        ("goals", "follows_goal"),
        ("goals", "single_judge_at"),
        ("goals", "single_judge_by"),
        ("attempts", "peak_bytes"),
        ("ledger", "goal_id"),
        ("ledger", "paid"),
    ] {
        let set: i64 = conn
            .query_row(&format!("SELECT count({column}) FROM {table}"), [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(set, 0, "{table}.{column}");
    }
    assert_eq!(follows(&conn), None);

    conn.execute_batch(
        "UPDATE goals SET follows_goal = 'G1', single_judge_at = 4.0, single_judge_by = 'human'
           WHERE id = 'G2';
         UPDATE attempts SET peak_bytes = 5368709120 WHERE id = 'A1';
         UPDATE ledger SET goal_id = 'G1', paid = 1 WHERE attempt_id IS NULL;",
    )
    .unwrap();
    assert_eq!(follows(&conn).as_deref(), Some("G1"));
    let planning: i64 = conn
        .query_row(
            "SELECT SUM(tokens_in) FROM ledger WHERE goal_id = 'G1' AND role_tag = 'plan'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(planning, 20);
    for wrong in [
        "UPDATE goals SET follows_goal = 'G9' WHERE id = 'G2'",
        "UPDATE ledger SET goal_id = 'G9'",
    ] {
        assert!(conn.execute(wrong, []).is_err(), "{wrong}");
    }
    assert_eq!(
        orch_store::migrate(&mut conn).unwrap(),
        orch_store::SCHEMA_VERSION
    );
}
