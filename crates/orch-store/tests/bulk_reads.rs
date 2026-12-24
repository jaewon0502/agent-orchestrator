//! The reads that take a fact of every card or goal in one query (`read::list_card_heads`,
//! `read::list_card_goal_ids`, `read::list_cards_by_id`, `v4::list_goal_v4_meta`,
//! `v4::ledger_tokens_by_group_and_role`, `v4::latest_goal_bundle_counts`,
//! `v4::list_landings_of_goals`), each checked against the per-goal or per-card read it
//! stands in for: in what it returns, and in which rows can fail it and with what error.

use std::collections::{BTreeMap, HashMap};

use orch_store::read::{self, CardFilter};
use orch_store::v4::{self, BundleCounts};
use orch_store::{Connection, StoreError};

fn debug<T, E: std::fmt::Debug>(r: Result<T, E>) -> String {
    match r {
        Ok(_) => "ok".to_owned(),
        Err(e) => format!("{e:?}"),
    }
}

fn foreign_keys_off(conn: &Connection) {
    conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
}

fn open_v4() -> (tempfile::TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
    assert_eq!(
        orch_store::migrate(&mut conn).unwrap(),
        orch_store::SCHEMA_VERSION
    );
    (dir, conn)
}

fn exec(conn: &Connection, sql: &str, params: impl rusqlite::Params) {
    conn.execute(sql, params)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// Goals G1..G3 of repo R1, and cards with their own lineages, inserted out of id order.
fn seed(conn: &Connection) {
    exec(
        conn,
        "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
         VALUES ('R1', '/src', '/can', 'main', 1.0)",
        [],
    );
    for g in ["G2", "G1", "G3"] {
        exec(
            conn,
            "INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, \
             updated_at) VALUES (?1, 'R1', 'p', 'active', '[]', 1.0, 2.0)",
            [g],
        );
    }
    for (card, goal, kind, state, at) in [
        ("C3", "G1", "build", "merged", 30.0),
        ("C1", "G1", "build", "ready", 10.0),
        ("C2", "G2", "weird", "zombie", 20.0),
        ("C5", "G2", "build", "held", 50.0),
        ("C4", "G3", "build", "running", 40.0),
    ] {
        exec(
            conn,
            "INSERT INTO lineages (id, repo_id, owns_paths, test_ids, created_at, updated_at) \
             VALUES (?1, 'R1', '[]', '[]', 1.0, 1.0)",
            [format!("L{card}")],
        );
        exec(
            conn,
            "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
             acceptance_hashes, created_at, updated_at) \
             VALUES (?1, ?2, 'R1', ?3, ?1, ?4, '{\"n\": 1}', ?5, '[[\"a\",\"b\"]]', 1.0, ?6)",
            (card, goal, format!("L{card}"), kind, state, at),
        );
    }
}

#[test]
fn card_heads_are_the_card_rows_without_their_spec_in_the_same_order() {
    let (_dir, conn) = open_v4();
    assert!(read::list_card_heads(&conn).unwrap().is_empty());
    seed(&conn);
    let heads = read::list_card_heads(&conn).unwrap();
    let rows = read::list_cards(&conn, CardFilter::default()).unwrap();
    assert_eq!(heads.len(), rows.len());
    for (head, row) in heads.iter().zip(&rows) {
        assert_eq!(
            (
                &head.id,
                &head.goal_id,
                &head.kind,
                &head.state,
                head.updated_at
            ),
            (&row.id, &row.goal_id, &row.kind, &row.state, row.updated_at)
        );
    }
    let ids: Vec<&str> = heads.iter().map(|h| h.id.as_str()).collect();
    assert_eq!(ids, ["C3", "C1", "C2", "C5", "C4"]);
    // A spec is not read: only the whole-row read fails on it.
    exec(&conn, "UPDATE cards SET spec = '{bad' WHERE id = 'C1'", []);
    assert_eq!(read::list_card_heads(&conn).unwrap(), heads);
    assert!(read::list_cards(&conn, CardFilter::default()).is_err());
    exec(&conn, "UPDATE cards SET spec = '{}' WHERE id = 'C1'", []);
    // A head that does not decode fails with the whole-row read's error for that row.
    for corrupt in [
        "UPDATE cards SET updated_at = 'x' WHERE id = 'C5'",
        "UPDATE cards SET state = x'00' WHERE id = 'C2'",
        "UPDATE cards SET kind = x'00', spec = '{bad' WHERE id = 'C4'",
    ] {
        conn.execute_batch(&format!("SAVEPOINT c; {corrupt}"))
            .unwrap();
        let err = debug(read::list_card_heads(&conn));
        assert_ne!(err, "ok", "{corrupt}");
        assert_eq!(
            err,
            debug(read::list_cards(&conn, CardFilter::default())),
            "{corrupt}"
        );
        conn.execute_batch("ROLLBACK TO c; RELEASE c").unwrap();
    }
}

#[test]
fn card_goal_ids_are_the_text_ids_and_no_row_fails_them() {
    let (_dir, conn) = open_v4();
    seed(&conn);
    let heads = read::list_card_heads(&conn).unwrap();
    let pairs: Vec<(String, String)> = heads
        .iter()
        .map(|h| (h.id.clone(), h.goal_id.clone()))
        .collect();
    assert_eq!(read::list_card_goal_ids(&conn).unwrap(), pairs);
    foreign_keys_off(&conn);
    exec(
        &conn,
        "UPDATE cards SET updated_at = 'x', kind = x'00', spec = '{bad' WHERE id = 'C1'",
        [],
    );
    exec(
        &conn,
        "UPDATE cards SET goal_id = x'4731' WHERE id = 'C3'",
        [],
    );
    exec(
        &conn,
        "UPDATE cards SET id = CAST(id AS BLOB) WHERE id = 'C2'",
        [],
    );
    let got = read::list_card_goal_ids(&conn).unwrap();
    let want: Vec<(String, String)> = pairs
        .into_iter()
        .filter(|(id, _)| id != "C3" && id != "C2")
        .collect();
    assert_eq!(got, want);
}

#[test]
fn cards_by_id_read_whole_rows_in_insertion_order_once_each() {
    let (_dir, conn) = open_v4();
    seed(&conn);
    assert!(read::list_cards_by_id(&conn, &[]).unwrap().is_empty());
    let all = read::list_cards(&conn, CardFilter::default()).unwrap();
    let got = read::list_cards_by_id(&conn, &["C4", "C9", "C3", "C4", "C2"]).unwrap();
    let want: Vec<_> = all
        .into_iter()
        .filter(|c| ["C3", "C2", "C4"].contains(&c.id.as_str()))
        .collect();
    assert_eq!(got, want);
    // An id with JSON's special characters is matched as itself.
    assert!(
        read::list_cards_by_id(&conn, &["C1\", \"C2"])
            .unwrap()
            .is_empty()
    );
    // More ids than SQLite takes host parameters.
    let many: Vec<String> = (0..40_000).map(|n| format!("X{n}")).collect();
    let mut ids: Vec<&str> = many.iter().map(String::as_str).collect();
    ids.push("C5");
    let got = read::list_cards_by_id(&conn, &ids).unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].id, "C5");
}

#[test]
fn goal_v4_meta_of_all_goals_matches_each_goal_read() {
    let (_dir, conn) = open_v4();
    seed(&conn);
    exec(
        &conn,
        "UPDATE goals SET phase = 'briefing', approval_mode = 'auto', form = 'cli', \
         model_override_json = '{\"build\": \"m\"}', playbook = 'bugfix' WHERE id = 'G1'",
        [],
    );
    let all = v4::list_goal_v4_meta(&conn, |_| true).unwrap();
    let ids: Vec<&str> = all.iter().map(|m| m.goal_id.as_str()).collect();
    assert_eq!(ids, ["G2", "G1", "G3"]);
    for meta in &all {
        assert_eq!(
            Some(meta),
            v4::get_goal_v4_meta(&conn, &meta.goal_id).unwrap().as_ref()
        );
    }
    assert_eq!(all[1].phase, "briefing");
    let some = v4::list_goal_v4_meta(&conn, |g| g != "G2").unwrap();
    assert_eq!(some, all[1..]);
    // A corrupt row fails the read as it fails that goal's, only when the goal is taken.
    for corrupt in [
        "UPDATE goals SET model_override_json = '{bad' WHERE id = 'G3'",
        "UPDATE goals SET phase = x'00' WHERE id = 'G3'",
    ] {
        conn.execute_batch(&format!("SAVEPOINT c; {corrupt}"))
            .unwrap();
        let err = debug(v4::get_goal_v4_meta(&conn, "G3"));
        assert_ne!(err, "ok", "{corrupt}");
        assert_eq!(
            debug(v4::list_goal_v4_meta(&conn, |_| true)),
            err,
            "{corrupt}"
        );
        assert_eq!(
            v4::list_goal_v4_meta(&conn, |g| g != "G3").unwrap(),
            all[..2],
            "{corrupt}"
        );
        conn.execute_batch("ROLLBACK TO c; RELEASE c").unwrap();
    }
}

fn attempt(conn: &Connection, id: &str, card: &str) {
    exec(
        conn,
        "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, base_sha, \
         start_tree, started_at) VALUES (?1, ?2, ?3, 'build', 'o', 'local', 'b', 't', 1.0)",
        (id, card, format!("L{card}")),
    );
}

fn ledger(conn: &Connection, attempt: Option<&str>, tokens: (i64, i64), role: Option<&str>) {
    exec(
        conn,
        "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, role_tag) \
         VALUES (1.0, ?1, 'o', ?2, ?3, ?4)",
        (attempt, tokens.0, tokens.1, role),
    );
}

fn no_goal(_: &str) -> Option<&'static str> {
    None
}

/// A call without an attempt, such as a planning turn, of `goal`.
fn ledger_of_goal(conn: &Connection, goal: &str, tokens: i64, role: &str) {
    exec(
        conn,
        "INSERT INTO ledger (ts, goal_id, offering_id, tokens_in, tokens_out, role_tag) \
         VALUES (1.0, ?1, 'o', ?2, 0, ?3)",
        (goal, tokens, role),
    );
}

#[test]
fn ledger_tokens_by_group_match_each_goal_read() {
    let (_dir, conn) = open_v4();
    seed(&conn);
    for (a, card) in [
        ("A1", "C1"),
        ("A2", "C3"),
        ("A3", "C2"),
        ("A4", "C5"),
        ("A5", "C4"),
    ] {
        attempt(&conn, a, card);
    }
    ledger(&conn, Some("A1"), (10, 5), Some("verify"));
    ledger(&conn, Some("A2"), (7, 3), Some("verify"));
    ledger(&conn, Some("A2"), (100, 0), Some("build"));
    ledger(&conn, Some("A1"), (1, 1), None);
    ledger(&conn, Some("A3"), (4, 4), Some("build"));
    ledger(&conn, Some("A4"), (-9, 0), None);
    ledger(&conn, Some("A5"), (50, 50), Some("plan"));
    ledger(&conn, None, (1000, 0), Some("verify"));
    ledger(&conn, Some("A404"), (1000, 0), Some("verify"));
    ledger_of_goal(&conn, "G1", 40, "plan");
    ledger_of_goal(&conn, "G3", 30, "plan");
    let heads = read::list_card_heads(&conn).unwrap();
    let goal_of: HashMap<String, String> = heads
        .iter()
        .map(|h| (h.id.clone(), h.goal_id.clone()))
        .collect();
    let of_card = |card: &str| goal_of.get(card).cloned();
    let of_goal = |goal: &str| Some(goal.to_owned());
    let by_goal = v4::ledger_tokens_by_group_and_role(&conn, of_card, of_goal).unwrap();
    for g in ["G1", "G2", "G3"] {
        assert_eq!(
            by_goal.get(g),
            Some(&v4::ledger_tokens_by_role(&conn, g).unwrap()),
            "{g}"
        );
    }
    assert_eq!(
        by_goal["G1"],
        BTreeMap::from([
            (None, 2),
            (Some("build".to_owned()), 100),
            (Some("plan".to_owned()), 40),
            (Some("verify".to_owned()), 25),
        ])
    );
    // Only the cards and goals a group takes count, and a group with no rows is left out.
    let g3 = |goal: &str| (goal == "G3").then_some(3u8);
    let g3_card = |card: &str| goal_of.get(card).and_then(|goal| g3(goal));
    let only_g3 = v4::ledger_tokens_by_group_and_role(&conn, g3_card, g3).unwrap();
    assert_eq!(only_g3.len(), 1);
    assert_eq!(only_g3[&3], v4::ledger_tokens_by_role(&conn, "G3").unwrap());
    exec(
        &conn,
        "DELETE FROM ledger WHERE attempt_id = 'A5' OR goal_id = 'G3'",
        [],
    );
    let by_goal = v4::ledger_tokens_by_group_and_role(&conn, of_card, of_goal).unwrap();
    assert!(!by_goal.contains_key("G3"));
    assert!(v4::ledger_tokens_by_role(&conn, "G3").unwrap().is_empty());
    // An integer sum past i64 is SQLite's error, as the per-goal SUM's.
    ledger(&conn, Some("A2"), (i64::MAX, 0), Some("verify"));
    let err = debug(v4::ledger_tokens_by_role(&conn, "G1"));
    assert!(err.contains("integer overflow"), "{err}");
    assert_eq!(
        debug(v4::ledger_tokens_by_group_and_role(&conn, of_card, of_goal)),
        err
    );
    // Only for a group taken.
    let not_g1 = v4::ledger_tokens_by_group_and_role(
        &conn,
        |card| of_card(card).filter(|g| g != "G1"),
        |goal| of_goal(goal).filter(|g| g != "G1"),
    )
    .unwrap();
    assert_eq!(not_g1.len(), 1);
}

#[test]
fn ledger_tokens_by_group_join_attempts_as_sql_compares_them() {
    let (_dir, conn) = open_v4();
    seed(&conn);
    foreign_keys_off(&conn);
    for (a, card) in [("A1", "C1"), ("A2", "C3"), ("A3", "C1")] {
        attempt(&conn, a, card);
    }
    ledger(&conn, Some("A1"), (10, 0), Some("verify"));
    ledger(&conn, Some("A2"), (20, 0), Some("build"));
    ledger(&conn, Some("A3"), (40, 0), Some("plan"));
    // A blob attempt id joins a blob ledger row with the same bytes, and nothing else; an
    // attempt naming its card by a blob joins no card.
    exec(
        &conn,
        "UPDATE attempts SET id = CAST(id AS BLOB) WHERE id = 'A1'",
        [],
    );
    exec(
        &conn,
        "UPDATE ledger SET attempt_id = CAST(attempt_id AS BLOB) WHERE attempt_id IN ('A1', 'A2')",
        [],
    );
    exec(
        &conn,
        "UPDATE attempts SET card_id = CAST(card_id AS BLOB) WHERE id = 'A3'",
        [],
    );
    let g1 = |card: &str| ["C1", "C3"].contains(&card).then_some("G1");
    let by_goal = v4::ledger_tokens_by_group_and_role(&conn, g1, no_goal).unwrap();
    assert_eq!(
        by_goal["G1"],
        v4::ledger_tokens_by_role(&conn, "G1").unwrap()
    );
    assert_eq!(
        by_goal["G1"],
        BTreeMap::from([(Some("verify".to_owned()), 10)])
    );
}

#[test]
fn ledger_tokens_by_group_refuse_a_sum_the_per_goal_read_refuses() {
    let (_dir, conn) = open_v4();
    seed(&conn);
    attempt(&conn, "A1", "C1");
    exec(
        &conn,
        "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, role_tag) \
         VALUES (1.0, 'A1', 'o', 1.5, 1, 'verify')",
        [],
    );
    let err = debug(v4::ledger_tokens_by_role(&conn, "G1"));
    assert_ne!(err, "ok");
    let g1 = |card: &str| (card == "C1").then_some("G1");
    assert_eq!(
        debug(v4::ledger_tokens_by_group_and_role(&conn, g1, no_goal)),
        err
    );
    // A role that is not text, with that query's error.
    exec(&conn, "DELETE FROM ledger", []);
    ledger(&conn, Some("A1"), (1, 1), None);
    exec(&conn, "UPDATE ledger SET role_tag = x'00'", []);
    let err = debug(v4::ledger_tokens_by_role(&conn, "G1"));
    assert_ne!(err, "ok");
    assert_eq!(
        debug(v4::ledger_tokens_by_group_and_role(&conn, g1, no_goal)),
        err
    );
    // A card no group takes is never read.
    assert!(
        v4::ledger_tokens_by_group_and_role(&conn, |_| None::<u8>, |_| None)
            .unwrap()
            .is_empty()
    );
}

fn bundle(conn: &Connection, id: &str, goal: &str, card: Option<&str>, milestone: &str, at: f64) {
    exec(
        conn,
        "INSERT INTO proof_bundles (id, goal_id, card_id, milestone, sha, playbook, created_at) \
         VALUES (?1, ?2, ?3, ?4, 's', 'feature', ?5)",
        (id, goal, card, milestone, at),
    );
}

fn artifact(conn: &Connection, bundle: &str, required: bool, status: &str, flaky: bool) {
    exec(
        conn,
        "INSERT INTO proof_artifacts (bundle_id, kind, title_json, how_json, required, status, \
         flaky, sha, created_at) VALUES (?1, 'cli_transcript', '{}', '{}', ?2, ?3, ?4, 's', 1.0)",
        (bundle, required, status, flaky),
    );
}

#[test]
fn latest_goal_bundle_counts_take_each_goal_latest_goal_level_bundle() {
    let (_dir, conn) = open_v4();
    seed(&conn);
    assert!(
        v4::latest_goal_bundle_counts(&conn, "M1", |_| true)
            .unwrap()
            .is_empty()
    );
    // G1: the later bundle wins over an earlier passing one; a card bundle and another
    // milestone, though later, never count.
    bundle(&conn, "PB1", "G1", None, "M1", 10.0);
    artifact(&conn, "PB1", true, "pass", false);
    bundle(&conn, "PB2", "G1", None, "M1", 20.0);
    artifact(&conn, "PB2", true, "fail", false);
    artifact(&conn, "PB2", false, "pass", false);
    bundle(&conn, "PB3", "G1", Some("C1"), "M1", 30.0);
    bundle(&conn, "PB4", "G1", None, "M2", 40.0);
    // G2: a tie on time goes to the later row; a flaky required pass counts as failed.
    bundle(&conn, "PB6", "G2", None, "M1", 50.0);
    artifact(&conn, "PB6", true, "pass", true);
    bundle(&conn, "PB5", "G2", None, "M1", 50.0);
    artifact(&conn, "PB5", true, "pass", false);
    artifact(&conn, "PB5", false, "fail", true);
    // G3: an empty bundle.
    bundle(&conn, "PB7", "G3", None, "M1", 5.0);
    let m1 = v4::latest_goal_bundle_counts(&conn, "M1", |_| true).unwrap();
    assert_eq!(
        m1,
        HashMap::from([
            (
                "G1".to_owned(),
                BundleCounts {
                    artifacts: 2,
                    failed_required: 1
                }
            ),
            (
                "G2".to_owned(),
                BundleCounts {
                    artifacts: 2,
                    failed_required: 0
                }
            ),
            ("G3".to_owned(), BundleCounts::default()),
        ])
    );
    let m2 = v4::latest_goal_bundle_counts(&conn, "M2", |_| true).unwrap();
    assert_eq!(m2.len(), 1);
    assert_eq!(m2["G1"].artifacts, 0);
    let not_g2 = v4::latest_goal_bundle_counts(&conn, "M1", |g| g != "G2").unwrap();
    assert_eq!(not_g2.len(), 2);
    assert!(!not_g2.contains_key("G2"));
    // Of a bundle only the latest's id is decoded, and only for a goal taken; a bundle
    // naming its goal by a blob is no goal's.
    foreign_keys_off(&conn);
    exec(
        &conn,
        "UPDATE proof_bundles SET id = x'00' WHERE id = 'PB1'",
        [],
    );
    exec(
        &conn,
        "UPDATE proof_bundles SET goal_id = x'4733', id = x'01' WHERE id = 'PB7'",
        [],
    );
    let m1 = v4::latest_goal_bundle_counts(&conn, "M1", |_| true).unwrap();
    assert_eq!(m1.len(), 2);
    assert_eq!(m1["G1"].failed_required, 1);
    exec(
        &conn,
        "UPDATE proof_bundles SET id = x'02' WHERE id = 'PB5'",
        [],
    );
    let latest_id = conn.query_row(
        "SELECT id FROM proof_bundles WHERE goal_id = ?1 AND card_id IS NULL AND milestone = 'M1' \
         ORDER BY created_at DESC, rowid DESC LIMIT 1",
        ["G2"],
        |r| r.get::<_, String>(0),
    );
    let err = debug(latest_id.map_err(StoreError::Sqlite));
    assert_ne!(err, "ok");
    assert_eq!(
        debug(v4::latest_goal_bundle_counts(&conn, "M1", |_| true)),
        err
    );
    assert!(v4::latest_goal_bundle_counts(&conn, "M1", |g| g != "G2").is_ok());
}

fn landing(conn: &Connection, goal: &str, state: &str, undo: Option<&str>) {
    exec(
        conn,
        "INSERT INTO landings (goal_id, repo_id, target, branch, sha, state, undo_of_merge_id, \
         created_at, updated_at) VALUES (?1, 'R1', 'branch', 'b', 's', ?2, ?3, 1.0, 1.0)",
        (goal, state, undo),
    );
}

#[test]
fn landings_of_goals_match_each_goal_read() {
    let (_dir, conn) = open_v4();
    seed(&conn);
    exec(
        &conn,
        "INSERT INTO merges (id, repo_id, card_id, status, enqueued_at, updated_at) \
         VALUES ('M1', 'R1', 'C3', 'merged', 1.0, 1.0)",
        [],
    );
    assert!(
        v4::list_landings_of_goals(&conn, |_| true)
            .unwrap()
            .is_empty()
    );
    landing(&conn, "G1", "landed", None);
    landing(&conn, "G2", "landed", Some("M1"));
    landing(&conn, "G1", "reverted", None);
    landing(&conn, "G2", "reverted", None);
    landing(&conn, "G1", "failed", None);
    landing(&conn, "G2", "landed", Some("M1"));
    landing(&conn, "G3", "pushing", None);
    let all = v4::list_landings_of_goals(&conn, |_| true).unwrap();
    assert_eq!(all.len(), 3);
    for g in ["G1", "G2", "G3"] {
        assert_eq!(all[g], v4::list_landings(&conn, g).unwrap(), "{g}");
    }
    assert_eq!(
        all["G1"].iter().map(|l| l.landing_seq).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    let some = v4::list_landings_of_goals(&conn, |g| g == "G2").unwrap();
    assert_eq!(some.len(), 1);
    assert_eq!(some["G2"], all["G2"]);
    // Rows of a goal not taken, or naming theirs by a blob, are not decoded; a row of one
    // taken fails as that goal's read fails.
    foreign_keys_off(&conn);
    exec(
        &conn,
        "UPDATE landings SET created_at = 'x' WHERE goal_id = 'G3'",
        [],
    );
    exec(
        &conn,
        "UPDATE landings SET goal_id = x'4731', repo_id = x'00' WHERE goal_id = 'G1' \
         AND state = 'failed'",
        [],
    );
    let not_g3 = v4::list_landings_of_goals(&conn, |g| g != "G3").unwrap();
    assert_eq!(not_g3["G1"], v4::list_landings(&conn, "G1").unwrap());
    assert_eq!(not_g3["G1"].len(), 2);
    let err = debug(v4::list_landings(&conn, "G3"));
    assert_ne!(err, "ok");
    assert_eq!(debug(v4::list_landings_of_goals(&conn, |_| true)), err);
}
