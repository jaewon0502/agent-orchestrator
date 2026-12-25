//! Schema 6 (`migrations/V6.sql`) on a version 5 database that already has rows.

use orch_store::Connection;

/// Every row of `table` in `rowid` order, only the columns named.
fn rows(conn: &Connection, table: &str, columns: &[String]) -> Vec<Vec<String>> {
    let quoted: Vec<String> = columns.iter().map(|c| format!("quote({c})")).collect();
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {} FROM {table} ORDER BY rowid",
            quoted.join(", ")
        ))
        .unwrap();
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
fn a_version_5_database_keeps_its_rows_and_gets_empty_new_columns() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
    assert_eq!(orch_store::migrate_to(&mut conn, 5).unwrap(), 5);
    conn.execute_batch(
        "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at)
           VALUES ('R1', '/tmp/r1', '/tmp/r1.git', 'main', 1.0);
         INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, updated_at,
                            phase, single_judge_at, single_judge_by)
           VALUES ('G1', 'R1', 'p', 'done', '[]', 1.0, 2.0, 'done', 1.5, 'human');
         INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, updated_at,
                            phase, follows_goal)
           VALUES ('G2', 'R1', 'q', 'active', '[]', 3.0, 3.0, 'running', 'G1');
         INSERT INTO ledger (ts, offering_id, tokens_in, role_tag, goal_id, paid)
           VALUES (1.0, 'x', 10, 'plan', 'G1', 0), (2.0, 'x', 20, 'plan', 'G2', 1);",
    )
    .unwrap();
    let tables = ["goals", "ledger"];
    let old: Vec<_> = tables.iter().map(|t| columns(&conn, t)).collect();
    let read = |conn: &Connection| -> Vec<_> {
        tables
            .iter()
            .zip(&old)
            .map(|(t, c)| rows(conn, t, c))
            .collect()
    };
    let before = read(&conn);

    let outcome = orch_store::migrate_with_report(&mut conn).unwrap();
    assert_eq!((outcome.from, outcome.to), (5, orch_store::SCHEMA_VERSION));
    assert_eq!(outcome.backup, None);
    assert_eq!(read(&conn), before);
    for (table, column) in [("goals", "origin"), ("ledger", "quota_pct")] {
        assert!(columns(&conn, table).contains(&column.to_owned()));
        let set: i64 = conn
            .query_row(&format!("SELECT count({column}) FROM {table}"), [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(set, 0, "{table}.{column}");
    }

    conn.execute_batch(
        "UPDATE goals SET origin = 'single_card' WHERE id = 'G2';
         UPDATE ledger SET quota_pct = '{\"5h\": 1.5}' WHERE goal_id = 'G2';",
    )
    .unwrap();
    let used: f64 = conn
        .query_row(
            "SELECT json_extract(quota_pct, '$.\"5h\"') FROM ledger WHERE goal_id = 'G2'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!((used - 1.5).abs() < f64::EPSILON);
    assert_eq!(
        orch_store::migrate(&mut conn).unwrap(),
        orch_store::SCHEMA_VERSION
    );
}
