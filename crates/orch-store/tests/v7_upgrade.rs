//! Schema 7 (`migrations/V7.sql`) on a version 6 database that already has rows.

const TABLES: [&str; 5] = [
    "arenas",
    "lessons",
    "ratchet_baselines",
    "spec_amendments",
    "rule_firings",
];

#[test]
fn a_version_6_database_gets_the_quality_tables_and_keeps_its_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
    assert_eq!(orch_store::migrate_to(&mut conn, 6).unwrap(), 6);
    conn.execute_batch(
        "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at)
           VALUES ('R1', '/tmp/r1', '/tmp/r1.git', 'main', 1.0);
         INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, updated_at,
                            phase, origin)
           VALUES ('G1', 'R1', 'p', 'active', '[]', 1.0, 2.0, 'running', 'sentence');
         INSERT INTO lineages (id, repo_id, owns_paths, test_ids, created_at, updated_at)
           VALUES ('L1', 'R1', '[]', '[]', 1.0, 1.0);
         INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, created_at,
                            updated_at)
           VALUES ('C1', 'G1', 'R1', 'L1', 'c', 'build', '{}', 'merged', 1.0, 1.0);",
    )
    .unwrap();
    let outcome = orch_store::migrate_with_report(&mut conn).unwrap();
    assert_eq!((outcome.from, outcome.to), (6, orch_store::SCHEMA_VERSION));
    assert_eq!(outcome.backup, None);
    let count = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(
        count("SELECT count(*) FROM goals WHERE origin = 'sentence'"),
        1
    );
    for table in TABLES {
        assert_eq!(
            count(&format!("SELECT count(*) FROM {table}")),
            0,
            "{table}"
        );
    }

    conn.execute_batch(
        "INSERT INTO arenas (goal_id, card_id, question_json, attempt_ids_json, updated_at)
           VALUES ('G1', 'C1', '{}', '[]', 1.0);
         INSERT INTO lessons (id, signature, source, guard_kind, state, summary_json,
                              draft_card_json, updated_at)
           VALUES ('N1', 's', 'recurrence', 'lint_rule', 'suggested', '{}', '{}', 1.0);
         INSERT INTO ratchet_baselines VALUES ('R1', 'lint', 'a.py', 3, 1.0);
         INSERT INTO spec_amendments (goal_id, card_id, kind, decided_by, created_at)
           VALUES ('G1', 'C1', 'weaken', 'human', 1.0);
         INSERT INTO rule_firings (rule_id, source, goal_id, created_at)
           VALUES ('lint', 'check', 'G1', 1.0);",
    )
    .unwrap();
    // One mistake is one row, however often it comes, and so is one rule in one file.
    for again in [
        "INSERT INTO lessons (id, signature, source, guard_kind, state, summary_json, \
         draft_card_json, updated_at) VALUES ('N2', 's', 'setup', 'x', 'suggested', '{}', '{}', 1)",
        "INSERT INTO ratchet_baselines VALUES ('R1', 'lint', 'a.py', 9, 2.0)",
        "INSERT INTO rule_firings (rule_id, source, goal_id, created_at) VALUES ('r', 'check', 'G9', 1)",
    ] {
        assert!(conn.execute(again, []).is_err(), "{again}");
    }
}
