//! Integration tests for DB schema 4 (`migrations/V4.sql`) and the α07 `orch_store::v4` DAO.
//!
//! Opens a real SQLite database, runs `orch_store::migrate` (V1..V4) or upgrades a V3 database
//! via `orch_store::migrate_to(&mut conn, 3)` followed by `orch_store::migrate(&mut conn)`, and
//! exercises every V4 column, table, foreign key, retention policy, and transaction rollback
//! invariant from `20261216-db-v4.md`.

use std::collections::BTreeMap;

use orch_store::v4::{
    self, BlueprintRow, BriefingRow, FeedbackRow, GoalV4Update, NewLanding, NewProofArtifact,
    NewProofBundle, NewRevertMerge, PackageRequestRow, PersonalSkillRow, Phase0SessionRow,
    RepoProfileRow,
};
use orch_store::{Connection, StoreError};
use serde_json::json;

fn open_v4() -> (tempfile::TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("orch.db");
    let mut conn = orch_store::open(&path).unwrap();
    assert_eq!(
        orch_store::migrate(&mut conn).unwrap(),
        orch_store::SCHEMA_VERSION
    );
    (dir, conn)
}

fn apply_v4(conn: &mut Connection) {
    assert_eq!(
        orch_store::migrate(conn).unwrap(),
        orch_store::SCHEMA_VERSION
    );
}

fn seed_repo(conn: &mut Connection, id: &str, path: &str) {
    orch_store::write(conn, |tx| {
        tx.execute(
            "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
             VALUES (?, ?, ?, 'main', 100.0)",
            [id, path, &format!("/var/orch/{id}.git")],
        )?;
        Ok(())
    })
    .unwrap();
}

fn seed_lineage_and_card(
    conn: &mut Connection,
    repo_id: &str,
    goal_id: &str,
    lineage_id: &str,
    card_id: &str,
    slug: &str,
) {
    orch_store::write(conn, |tx| {
        tx.execute(
            "INSERT OR IGNORE INTO lineages (id, repo_id, owns_paths, test_ids, created_at, updated_at) \
             VALUES (?, ?, '[\"src/**\"]', '[\"t1\"]', 100.0, 100.0)",
            [lineage_id, repo_id],
        )?;
        tx.execute(
            "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'build', '{}', 'ready', 100.0, 100.0)",
            [card_id, goal_id, repo_id, lineage_id, slug],
        )?;
        Ok(())
    })
    .unwrap();
}

fn seed_attempt(conn: &mut Connection, attempt_id: &str, card_id: &str, lineage_id: &str) {
    orch_store::write(conn, |tx| {
        tx.execute(
            "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, base_sha, start_tree, started_at) \
             VALUES (?, ?, ?, 'worker', 'claude.sonnet', 'local', 'aaaa', 'bbbb', 100.0)",
            [attempt_id, card_id, lineage_id],
        )?;
        Ok(())
    })
    .unwrap();
}

#[test]
fn v3_upgrade_fills_goal_phases_and_v3_card_file_goals() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.db");
    let mut conn = orch_store::open(&path).unwrap();
    assert_eq!(orch_store::migrate_to(&mut conn, 3).unwrap(), 3);
    seed_repo(&mut conn, "R1", "/tmp/r1");

    // Seed schema 3 goals before V4 migration.
    orch_store::write(&mut conn, |tx| {
        for (id, state) in [
            ("G1", "needs_cards"),
            ("G2", "active"),
            ("G3", "done"),
            ("G4", "cancelled"),
        ] {
            tx.execute(
                "INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, updated_at) \
                 VALUES (?, 'R1', 'p', ?, '[]', 100.0, 100.0)",
                [id, state],
            )?;
        }
        Ok(())
    })
    .unwrap();

    apply_v4(&mut conn);

    let g1 = v4::get_goal_v4_meta(&conn, "G1").unwrap().unwrap();
    assert_eq!(g1.phase, "intake");
    assert_eq!(g1.effective_playbook(), "feature");
    assert_eq!(
        v4::get_goal_v4_meta(&conn, "G2").unwrap().unwrap().phase,
        "running"
    );
    assert_eq!(
        v4::get_goal_v4_meta(&conn, "G3").unwrap().unwrap().phase,
        "done"
    );
    assert_eq!(
        v4::get_goal_v4_meta(&conn, "G4").unwrap().unwrap().phase,
        "cancelled"
    );

    // Only G1 is listed in v3_card_file_goals, and it satisfies intake validation.
    assert_eq!(v4::list_v3_card_file_goals(&conn).unwrap(), vec!["G1"]);
    assert!(v4::is_v3_card_file_goal(&conn, "G1").unwrap());
    v4::validate_intake_goal(&conn, "G1").unwrap();

    // Accepting G1 updates state + phase and removes it from v3_card_file_goals in one tx.
    orch_store::write(&mut conn, |tx| {
        v4::accept_v3_card_file_goal(tx, "G1", "active", "running", 200.0)
    })
    .unwrap();
    assert!(!v4::is_v3_card_file_goal(&conn, "G1").unwrap());
    assert_eq!(
        v4::get_goal_v4_meta(&conn, "G1").unwrap().unwrap().phase,
        "running"
    );

    // A new V4 intake goal without a phase0_sessions row is refused by validate_intake_goal.
    orch_store::write(&mut conn, |tx| {
        v4::insert_goal_v4(
            tx,
            "G5",
            "R1",
            "new goal",
            "needs_cards",
            "intake",
            None,
            &[],
            &GoalV4Update::default(),
            210.0,
        )
    })
    .unwrap();
    assert!(!v4::is_v3_card_file_goal(&conn, "G5").unwrap());
    assert!(matches!(
        v4::validate_intake_goal(&conn, "G5"),
        Err(StoreError::Invalid(_))
    ));
}

#[test]
fn repo_profile_phase0_pins_and_blueprints_roundtrip() {
    let (_dir, mut conn) = open_v4();
    seed_repo(&mut conn, "R1", "/tmp/r1");

    // RepoProfile upsert & read back.
    let profile = RepoProfileRow {
        repo_id: "R1".into(),
        profile_version: 1,
        source_kind: "git".into(),
        default_branch: "main".into(),
        remote: Some(json!({"name": "origin", "url": "https://example.invalid/repo.git"})),
        form: "cli".into(),
        languages: vec!["rust".into()],
        manifests: vec!["Cargo.toml".into()],
        verification: json!({"commands": ["cargo test"]}),
        env: json!({"rust": "1.100"}),
        guardrail_tools: vec![json!({"name": "clippy"})],
        guardrail_gaps: vec![],
        protected_extra: vec!["docs/**".into()],
        landing_default: "branch".into(),
        hash: "sha256:abc".into(),
        confirmed_at: 110.0,
    };
    orch_store::write(&mut conn, |tx| v4::upsert_repo_profile(tx, &profile)).unwrap();
    assert_eq!(v4::get_repo_profile(&conn, "R1").unwrap(), Some(profile));

    // Goal + Phase0Session + preview pins -> replan prune -> promote to cards.pinned_offering.
    orch_store::write(&mut conn, |tx| {
        v4::insert_goal_v4(
            tx,
            "G1",
            "R1",
            "build cli",
            "needs_cards",
            "intake",
            Some("M1"),
            &["write".into()],
            &GoalV4Update {
                approval_mode: Some("balanced"),
                landing_target: Some("branch"),
                form: Some("cli"),
                playbook: Some("feature"),
                model_override: Some(&json!({"role_pins": {"worker": "claude.opus"}})),
                ..GoalV4Update::default()
            },
            120.0,
        )?;
        v4::upsert_phase0_session(
            tx,
            &Phase0SessionRow {
                goal_id: "G1".into(),
                questions: vec![json!({"id": "q1", "topic": "scope"})],
                attachments: vec![json!({"sha256": "deadbeef", "name": "spec.md"})],
                folder: json!({"kind": "git"}),
                prepare: Some(json!({"step": "scan", "status": "done"})),
                plan: Some(json!({"cards": [{"slug": "a"}, {"slug": "b"}]})),
                pins: BTreeMap::from([
                    ("a".into(), "claude.opus".into()),
                    ("b".into(), "codex.5".into()),
                ]),
                failure: None,
                countdown_purpose: Some("start".into()),
                countdown_deadline: Some(500.0),
                updated_at: 120.0,
            },
        )?;
        Ok(())
    })
    .unwrap();

    // Intake goal with a phase0_sessions row is valid.
    v4::validate_intake_goal(&conn, "G1").unwrap();

    // Replan drops slug "b" and adds pin for "c".
    orch_store::write(&mut conn, |tx| {
        v4::set_phase0_pin(tx, "G1", "c", Some("agy.pro"), 125.0)?;
        v4::prune_phase0_pins_for_replan(tx, "G1", &["a", "c"], 126.0)
    })
    .unwrap();
    let sess = v4::get_phase0_session(&conn, "G1").unwrap().unwrap();
    assert_eq!(
        sess.pins,
        BTreeMap::from([
            ("a".into(), "claude.opus".into()),
            ("c".into(), "agy.pro".into()),
        ])
    );

    // A pin with no card is refused before anything is written: both pins stay.
    seed_lineage_and_card(&mut conn, "R1", "G1", "L1", "C00001", "a");
    assert!(matches!(
        orch_store::write(&mut conn, |tx| {
            v4::promote_phase0_pins_to_cards(tx, "G1", 128.0)
        }),
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(
        v4::get_phase0_session(&conn, "G1")
            .unwrap()
            .unwrap()
            .pins
            .len(),
        2
    );
    assert_eq!(
        v4::get_card_v4_fields(&conn, "C00001")
            .unwrap()
            .unwrap()
            .pinned_offering,
        None
    );

    // Promote pins when cards are inserted; pins_json empties atomically.
    seed_lineage_and_card(&mut conn, "R1", "G1", "L1", "C00002", "c");
    let promoted = orch_store::write(&mut conn, |tx| {
        v4::promote_phase0_pins_to_cards(tx, "G1", 130.0)
    })
    .unwrap();
    assert_eq!(promoted, 2);
    assert!(
        v4::get_phase0_session(&conn, "G1")
            .unwrap()
            .unwrap()
            .pins
            .is_empty()
    );
    assert_eq!(
        v4::get_card_v4_fields(&conn, "C00001")
            .unwrap()
            .unwrap()
            .pinned_offering
            .as_deref(),
        Some("claude.opus")
    );
    assert_eq!(
        v4::get_card_v4_fields(&conn, "C00002")
            .unwrap()
            .unwrap()
            .pinned_offering
            .as_deref(),
        Some("agy.pro")
    );

    // Blueprint versions & confirmation.
    let bp1 = BlueprintRow {
        goal_id: "G1".into(),
        version: 1,
        hash: "h1".into(),
        form: "cli".into(),
        form_label: Some(json!({"key": "form.cli"})),
        approval_mode: "balanced".into(),
        summary: json!({"goal": "build cli"}),
        contracts: json!({"items": []}),
        skeleton: vec![json!({"path": "src/main.rs"})],
        field_origins: BTreeMap::from([("form".into(), json!("inferred"))]),
        quality: json!({"playbook": "feature"}),
        violations: vec![],
        applied_skills: vec![json!("K1")],
        origin: "initial".into(),
        made_by: Some(json!({"offering": "claude.opus"})),
        confirmed_at: None,
        confirmed_by: None,
        created_at: 131.0,
    };
    let mut bp2 = bp1.clone();
    bp2.version = 2;
    bp2.hash = "h2".into();
    bp2.created_at = 135.0;
    orch_store::write(&mut conn, |tx| {
        v4::insert_blueprint(tx, &bp1)?;
        v4::insert_blueprint(tx, &bp2)?;
        v4::confirm_blueprint(tx, "G1", 2, "human", 136.0)?;
        Ok(())
    })
    .unwrap();
    let latest = v4::latest_blueprint(&conn, "G1").unwrap().unwrap();
    assert_eq!(latest.version, 2);
    assert_eq!(latest.confirmed_by.as_deref(), Some("human"));
    assert_eq!(latest.confirmed_at, Some(136.0));
}

#[test]
fn attempts_cards_ledger_and_revert_merge_invariants() {
    let (_dir, mut conn) = open_v4();
    seed_repo(&mut conn, "R1", "/tmp/r1");
    seed_repo(&mut conn, "R2", "/tmp/r2");
    orch_store::write(&mut conn, |tx| {
        v4::insert_goal_v4(
            tx,
            "G1",
            "R1",
            "g1",
            "active",
            "running",
            None,
            &[],
            &GoalV4Update::default(),
            100.0,
        )?;
        v4::insert_goal_v4(
            tx,
            "G2",
            "R1",
            "g2",
            "active",
            "running",
            None,
            &[],
            &GoalV4Update::default(),
            100.0,
        )?;
        Ok(())
    })
    .unwrap();
    seed_lineage_and_card(&mut conn, "R1", "G1", "L1", "C00001", "one");
    seed_lineage_and_card(&mut conn, "R1", "G1", "L1", "C00002", "two");
    seed_attempt(&mut conn, "A1", "C00001", "L1");

    // Attempt, Card, Ledger V4 columns.
    orch_store::write(&mut conn, |tx| {
        v4::set_attempt_v4_fields(
            tx,
            "A1",
            Some("claude-opus-5-5"),
            &["K1".into()],
            "normal",
            Some(&json!({"safe": true})),
            Some(&json!({"checked": true})),
        )?;
        v4::set_card_v4_fields(
            tx,
            "C00001",
            Some("medium"),
            Some("M1"),
            Some("Z1"),
            Some("feature"),
            true,
            Some("claude.opus"),
            105.0,
        )?;
        tx.execute(
            "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out) \
             VALUES (105.0, 'A1', 'claude.opus', 100, 50)",
            [],
        )?;
        let lid1 = tx.last_insert_rowid();
        v4::set_ledger_role_tag(tx, lid1, Some("build"))?;
        tx.execute(
            "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out) \
             VALUES (106.0, 'A1', 'codex.5', 200, 100)",
            [],
        )?;
        let lid2 = tx.last_insert_rowid();
        v4::set_ledger_role_tag(tx, lid2, Some("verify"))?;
        Ok(())
    })
    .unwrap();

    let att = v4::get_attempt_v4_fields(&conn, "A1").unwrap().unwrap();
    assert_eq!(att.reported_model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(att.skills_used, vec!["K1"]);
    let card = v4::get_card_v4_fields(&conn, "C00001").unwrap().unwrap();
    assert!(card.arena);
    assert_eq!(card.difficulty.as_deref(), Some("medium"));
    let by_role = v4::ledger_tokens_by_role(&conn, "G1").unwrap();
    assert_eq!(by_role.get(&Some("build".into())), Some(&150));
    assert_eq!(by_role.get(&Some("verify".into())), Some(&300));

    // Seed two landed merges + one unlanded merge.
    orch_store::write(&mut conn, |tx| {
        tx.execute(
            "INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, expected_old_sha, \
                                 enqueued_at, updated_at, merged_at) \
             VALUES ('M1', 'R1', 'C00001', 'merged', 'c1', 'o1', 110.0, 111.0, 111.0)",
            [],
        )?;
        tx.execute(
            "INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, expected_old_sha, \
                                 enqueued_at, updated_at, merged_at) \
             VALUES ('M2', 'R1', 'C00002', 'merged', 'c2', 'c1', 112.0, 113.0, 113.0)",
            [],
        )?;
        tx.execute(
            "INSERT INTO merges (id, repo_id, card_id, status, enqueued_at, updated_at) \
             VALUES ('M3', 'R1', 'C00002', 'queued', 114.0, 114.0)",
            [],
        )?;
        Ok(())
    })
    .unwrap();

    // Proposal 16 checks: unlanded merge refused, wrong goal/repo/card refused.
    assert!(
        orch_store::write(&mut conn, |tx| {
            v4::insert_revert_merge(
                tx,
                &NewRevertMerge {
                    id: "M4",
                    repo_id: "R1",
                    goal_id: "G1",
                    card_id: "C00002",
                    revert_of: "M3",
                    status: "queued",
                    now: 120.0,
                },
            )
        })
        .is_err()
    );
    assert!(
        orch_store::write(&mut conn, |tx| {
            v4::insert_revert_merge(
                tx,
                &NewRevertMerge {
                    id: "M4",
                    repo_id: "R1",
                    goal_id: "G2",
                    card_id: "C00001",
                    revert_of: "M1",
                    status: "queued",
                    now: 120.0,
                },
            )
        })
        .is_err()
    );

    // Valid revert succeeds; duplicate open revert is refused.
    orch_store::write(&mut conn, |tx| {
        v4::insert_revert_merge(
            tx,
            &NewRevertMerge {
                id: "M4",
                repo_id: "R1",
                goal_id: "G1",
                card_id: "C00001",
                revert_of: "M1",
                status: "queued",
                now: 120.0,
            },
        )
    })
    .unwrap();
    assert!(
        orch_store::write(&mut conn, |tx| {
            v4::insert_revert_merge(
                tx,
                &NewRevertMerge {
                    id: "M5",
                    repo_id: "R1",
                    goal_id: "G1",
                    card_id: "C00001",
                    revert_of: "M1",
                    status: "queued",
                    now: 121.0,
                },
            )
        })
        .is_err()
    );

    // An undo takes its merge out of the count, and is no merge itself.
    assert_eq!(orch_store::read::merged_since(&conn, 100.0).unwrap(), 2);
    // Even if M4 lands as 'merged', build counts leave revert rows out and undo order is reverse.
    orch_store::write(&mut conn, |tx| {
        tx.execute(
            "UPDATE merges SET status = 'merged', merged_at = 122.0 WHERE id = 'M4'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(orch_store::read::merged_since(&conn, 100.0).unwrap(), 1);
    assert_eq!(v4::count_build_merges(&conn, "G1").unwrap(), 2);
    assert_eq!(
        v4::list_landed_merges_for_undo(&conn, "G1").unwrap(),
        vec!["M2", "M1"]
    );
}

#[test]
fn undo_order_follows_landing_time_and_skips_merges_without_a_commit() {
    let (dir, mut conn) = open_v4();
    seed_repo(&mut conn, "R1", "/tmp/r1");
    orch_store::write(&mut conn, |tx| {
        v4::insert_goal_v4(
            tx,
            "G1",
            "R1",
            "g1",
            "active",
            "running",
            None,
            &[],
            &GoalV4Update::default(),
            100.0,
        )
    })
    .unwrap();
    for (card, slug) in [
        ("C1", "a"),
        ("C2", "b"),
        ("C3", "c"),
        ("C4", "d"),
        ("C5", "e"),
        ("C6", "f"),
        ("C7", "g"),
    ] {
        seed_lineage_and_card(&mut conn, "R1", "G1", "L1", card, slug);
    }
    // Queued M1 then M2, but M2 landed first. M3 closed as already in main (DN-35): merged
    // with no SHAs. M4 and M5 landed at the same moment; M5 was inserted later. M6 and M7
    // carry only one of the two SHAs and must likewise be excluded from undo and revert.
    orch_store::write(&mut conn, |tx| {
        for (id, card, cand, old, enq, at) in [
            ("M1", "C1", Some("c1"), Some("c2"), 110.0, 130.0),
            ("M2", "C2", Some("c2"), Some("o0"), 111.0, 120.0),
            ("M3", "C3", None, None, 112.0, 140.0),
            ("M4", "C4", Some("c4"), Some("c1"), 113.0, 150.0),
            ("M5", "C5", Some("c5"), Some("c4"), 114.0, 150.0),
            ("M6", "C6", Some("c6"), None, 115.0, 155.0),
            ("M7", "C7", None, Some("o7"), 116.0, 156.0),
        ] {
            tx.execute(
                "INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, \
                                     expected_old_sha, enqueued_at, updated_at, merged_at) \
                 VALUES (?, 'R1', ?, 'merged', ?, ?, ?, ?, ?)",
                rusqlite::params![id, card, cand, old, enq, at, at],
            )?;
        }
        Ok(())
    })
    .unwrap();
    let want = vec!["M5", "M4", "M1", "M2"];
    assert_eq!(v4::list_landed_merges_for_undo(&conn, "G1").unwrap(), want);
    drop(conn);
    let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
    assert_eq!(v4::list_landed_merges_for_undo(&conn, "G1").unwrap(), want);

    // The DN-35 row cannot be reverted either; a real merge still can.
    let revert = |id, card, of| NewRevertMerge {
        id,
        repo_id: "R1",
        goal_id: "G1",
        card_id: card,
        revert_of: of,
        status: "queued",
        now: 160.0,
    };
    for (rev_id, card, of) in [("R3", "C3", "M3"), ("R6", "C6", "M6"), ("R7", "C7", "M7")] {
        assert!(matches!(
            orch_store::write(&mut conn, |tx| v4::insert_revert_merge(
                tx,
                &revert(rev_id, card, of)
            )),
            Err(StoreError::Invalid(_))
        ));
    }
    orch_store::write(&mut conn, |tx| {
        v4::insert_revert_merge(tx, &revert("R1x", "C1", "M1"))
    })
    .unwrap();
}

#[test]
fn count_build_merges_requires_build_card_and_both_shas() {
    let (dir, mut conn) = open_v4();
    seed_repo(&mut conn, "R1", "/tmp/r1");
    for goal in ["G1", "G2"] {
        orch_store::write(&mut conn, |tx| {
            v4::insert_goal_v4(
                tx,
                goal,
                "R1",
                goal,
                "active",
                "running",
                None,
                &[],
                &GoalV4Update::default(),
                100.0,
            )
        })
        .unwrap();
    }
    // G1 has one real build merge, one real chore merge, a DN-35 build merge (both SHAs NULL),
    // two half-SHA build merges, and a landed revert merge with both SHAs populated.
    for (card, slug) in [
        ("CB1", "build-real"),
        ("CB2", "build-dn35"),
        ("CB3", "build-cand-only"),
        ("CB4", "build-old-only"),
    ] {
        seed_lineage_and_card(&mut conn, "R1", "G1", "L1", card, slug);
    }
    seed_lineage_and_card(&mut conn, "R1", "G2", "L1", "CG2", "g2-dn35");
    orch_store::write(&mut conn, |tx| {
        tx.execute(
            "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
                                created_at, updated_at) \
             VALUES ('CC1', 'G1', 'R1', 'L1', 'chore-real', 'chore', '{}', 'ready', 100.0, 100.0)",
            [],
        )?;
        for (id, card, cand, old, at, rev_of) in [
            ("MB1", "CB1", Some("c1"), Some("o1"), 110.0, None),
            ("MC1", "CC1", Some("c2"), Some("c1"), 111.0, None),
            ("MB2", "CB2", None, None, 112.0, None),
            ("MB3", "CB3", Some("c3"), None, 113.0, None),
            ("MB4", "CB4", None, Some("o4"), 114.0, None),
            ("MR1", "CB1", Some("r1"), Some("c2"), 115.0, Some("MB1")),
            ("MG2", "CG2", None, None, 116.0, None),
        ] {
            tx.execute(
                "INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, \
                                     expected_old_sha, enqueued_at, updated_at, merged_at, \
                                     revert_of) \
                 VALUES (?, 'R1', ?, 'merged', ?, ?, ?, ?, ?, ?)",
                rusqlite::params![id, card, cand, old, at, at, at, rev_of],
            )?;
        }
        Ok(())
    })
    .unwrap();

    assert_eq!(v4::count_build_merges(&conn, "G1").unwrap(), 1);
    // Undo list still keeps both build and chore real merges (card kind is not restricted there).
    assert_eq!(
        v4::list_landed_merges_for_undo(&conn, "G1").unwrap(),
        vec!["MC1", "MB1"]
    );
    assert_eq!(v4::count_build_merges(&conn, "G2").unwrap(), 0);
    assert!(
        v4::list_landed_merges_for_undo(&conn, "G2")
            .unwrap()
            .is_empty()
    );

    // Same results after reopening the SQLite file.
    drop(conn);
    let conn = orch_store::open(dir.path().join("orch.db")).unwrap();
    assert_eq!(v4::count_build_merges(&conn, "G1").unwrap(), 1);
    assert_eq!(
        v4::list_landed_merges_for_undo(&conn, "G1").unwrap(),
        vec!["MC1", "MB1"]
    );
    assert_eq!(v4::count_build_merges(&conn, "G2").unwrap(), 0);
    assert!(
        v4::list_landed_merges_for_undo(&conn, "G2")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn package_requests_feedbacks_landings_briefings_and_skills() {
    let (_dir, mut conn) = open_v4();
    seed_repo(&mut conn, "R1", "/tmp/r1");
    orch_store::write(&mut conn, |tx| {
        v4::insert_goal_v4(
            tx,
            "G1",
            "R1",
            "g1",
            "active",
            "running",
            None,
            &[],
            &GoalV4Update::default(),
            100.0,
        )
    })
    .unwrap();
    seed_lineage_and_card(&mut conn, "R1", "G1", "L1", "C00001", "s1");
    seed_attempt(&mut conn, "A1", "C00001", "L1");
    orch_store::write(&mut conn, |tx| {
        tx.execute(
            "INSERT INTO merges (id, repo_id, card_id, status, enqueued_at, updated_at, merged_at) \
             VALUES ('M1', 'R1', 'C00001', 'merged', 100.0, 101.0, 101.0)",
            [],
        )?;
        Ok(())
    })
    .unwrap();

    // Package requests.
    orch_store::write(&mut conn, |tx| {
        v4::insert_package_request(
            tx,
            &PackageRequestRow {
                id: "D1".into(),
                goal_id: "G1".into(),
                card_id: "C00001".into(),
                attempt_id: "A1".into(),
                ecosystem: "cargo".into(),
                name: "serde".into(),
                version_spec: Some("1.0".into()),
                change: "add".into(),
                reason: "parse config".into(),
                state: "pending".into(),
                decided_by: None,
                created_at: 110.0,
                updated_at: 110.0,
            },
        )?;
        v4::decide_package_request(tx, "D1", "approved", "human", 115.0)?;
        Ok(())
    })
    .unwrap();
    let reqs = v4::list_package_requests(&conn, Some("approved"), Some("C00001")).unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].decided_by.as_deref(), Some("human"));

    // Feedbacks.
    orch_store::write(&mut conn, |tx| {
        v4::insert_feedback(
            tx,
            &FeedbackRow {
                id: "F1".into(),
                goal_id: "G1".into(),
                text: "keep flag".into(),
                state: "pending".into(),
                affected_cards: vec![],
                created_at: 120.0,
                applied_at: None,
            },
        )?;
        v4::apply_feedback(tx, "F1", "applied", &["C00001".into()], 125.0)?;
        Ok(())
    })
    .unwrap();
    let fbs = v4::list_feedbacks(&conn, "G1").unwrap();
    assert_eq!(fbs.len(), 1);
    assert_eq!(fbs[0].affected_cards, vec!["C00001"]);

    // Landings (proposal 13): original stays 'landed', undo adds a new row ending 'reverted'.
    orch_store::write(&mut conn, |tx| {
        let l1 = v4::insert_landing(
            tx,
            &NewLanding {
                goal_id: "G1",
                repo_id: "R1",
                target: "branch",
                branch: "orch/g1",
                remote: None,
                sha: Some("1111"),
                state: "landing",
                undo_of_merge_id: None,
                now: 130.0,
            },
        )?;
        v4::update_landing_state(tx, l1, "landed", None, 131.0)?;
        let l2 = v4::insert_landing(
            tx,
            &NewLanding {
                goal_id: "G1",
                repo_id: "R1",
                target: "branch",
                branch: "orch/g1",
                remote: None,
                sha: None,
                state: "landing",
                undo_of_merge_id: Some("M1"),
                now: 140.0,
            },
        )?;
        v4::update_landing_state(tx, l2, "reverted", Some("2222"), 141.0)?;
        Ok(())
    })
    .unwrap();
    let landings = v4::list_landings(&conn, "G1").unwrap();
    assert_eq!(landings.len(), 2);
    assert_eq!(
        (landings[0].landing_seq, landings[0].state.as_str()),
        (1, "landed")
    );
    assert_eq!(
        (landings[1].landing_seq, landings[1].state.as_str()),
        (2, "reverted")
    );
    assert_eq!(landings[1].undo_of_merge_id.as_deref(), Some("M1"));
    let landed_id = landings[0].id;
    assert!(matches!(
        orch_store::write(&mut conn, |tx| {
            v4::update_landing_state(tx, landed_id, "reverted", Some("9999"), 142.0)
        }),
        Err(StoreError::Invalid(_))
    ));
    let first = &v4::list_landings(&conn, "G1").unwrap()[0];
    assert_eq!(
        (first.state.as_str(), first.sha.as_deref(), first.updated_at),
        ("landed", Some("1111"), 131.0)
    );
    assert!(
        !orch_store::write(&mut conn, |tx| {
            v4::update_landing_state(tx, 999, "landed", None, 143.0)
        })
        .unwrap()
    );

    // Briefings + partial index unread query + newest-first listing + latest goal_done lookup.
    orch_store::write(&mut conn, |tx| {
        v4::insert_briefing(
            tx,
            &BriefingRow {
                id: "B1".into(),
                scope: "goal_done".into(),
                goal_id: Some("G1".into()),
                period_from: 100.0,
                period_to: 150.0,
                payload: json!({"summary": "done"}),
                read_at: None,
                created_at: 150.0,
            },
        )?;
        v4::insert_briefing(
            tx,
            &BriefingRow {
                id: "B2".into(),
                scope: "away".into(),
                goal_id: None,
                period_from: 100.0,
                period_to: 160.0,
                payload: json!({"items": []}),
                read_at: None,
                created_at: 160.0,
            },
        )?;
        // Same timestamp as B2: rowid tie-breaker puts B10 ahead of B2 (not lexicographical).
        v4::insert_briefing(
            tx,
            &BriefingRow {
                id: "B10".into(),
                scope: "goal_done".into(),
                goal_id: Some("G1".into()),
                period_from: 100.0,
                period_to: 160.0,
                payload: json!({"summary": "latest"}),
                read_at: None,
                created_at: 160.0,
            },
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(v4::count_unread_briefings(&conn).unwrap(), 3);
    assert_eq!(v4::list_unread_briefings(&conn).unwrap().len(), 3);
    assert!(v4::list_briefings(&conn, 0).unwrap().is_empty());
    let listed: Vec<String> = v4::list_briefings(&conn, 2)
        .unwrap()
        .into_iter()
        .map(|b| b.id)
        .collect();
    assert_eq!(listed, vec!["B10", "B2"]);
    let all_listed: Vec<String> = v4::list_briefings(&conn, 10)
        .unwrap()
        .into_iter()
        .map(|b| b.id)
        .collect();
    assert_eq!(all_listed, vec!["B10", "B2", "B1"]);
    assert_eq!(
        v4::latest_goal_briefing_id(&conn, "G1").unwrap().as_deref(),
        Some("B10")
    );
    orch_store::write(&mut conn, |tx| v4::mark_briefing_read(tx, "B1", 165.0)).unwrap();
    assert_eq!(v4::count_unread_briefings(&conn).unwrap(), 2);
    let unread: Vec<String> = v4::list_unread_briefings(&conn)
        .unwrap()
        .into_iter()
        .map(|b| b.id)
        .collect();
    assert_eq!(unread, vec!["B10", "B2"]);

    // Personal skills: unique path, rescanning with new sha256 invalidates confirmation.
    let mut skill = PersonalSkillRow {
        id: "K1".into(),
        name: "lint".into(),
        source_kind: "claude".into(),
        path: "/home/u/.claude/skills/lint/SKILL.md".into(),
        sha256: "aaa".into(),
        confirmed_sha256: None,
        state: "pending".into(),
        size_bytes: 120,
        host_only_hint: Some(json!({"host_only": false})),
        updated_at: 170.0,
    };
    orch_store::write(&mut conn, |tx| {
        v4::upsert_personal_skill(tx, &skill)?;
        v4::confirm_personal_skill(tx, "K1", "aaa", "confirmed", 171.0)?;
        Ok(())
    })
    .unwrap();
    assert_eq!(v4::list_confirmed_personal_skills(&conn).unwrap().len(), 1);
    // Disabling keeps the confirmed hash (a rescan preserves it) but stops the skill.
    skill.state = "disabled".into();
    skill.updated_at = 172.0;
    orch_store::write(&mut conn, |tx| v4::upsert_personal_skill(tx, &skill)).unwrap();
    assert_eq!(
        v4::list_personal_skills(&conn).unwrap()[0]
            .confirmed_sha256
            .as_deref(),
        Some("aaa")
    );
    assert!(
        v4::list_confirmed_personal_skills(&conn)
            .unwrap()
            .is_empty()
    );
    skill.state = "pending".into();
    skill.sha256 = "bbb".into();
    skill.updated_at = 175.0;
    orch_store::write(&mut conn, |tx| v4::upsert_personal_skill(tx, &skill)).unwrap();
    assert!(
        v4::list_confirmed_personal_skills(&conn)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn retention_policies_for_duration_stats_and_quota_observations() {
    let (_dir, mut conn) = open_v4();

    // duration_stats: keeps newest 50 rows per (stage, model_key, difficulty).
    orch_store::write(&mut conn, |tx| {
        for i in 0..60 {
            v4::record_duration_stat(
                tx,
                "build",
                Some("claude.opus"),
                Some("medium"),
                f64::from(i),
                1000.0 + f64::from(i),
            )?;
        }
        // Distinct NULL bucket stays untouched.
        v4::record_duration_stat(tx, "proof", None, None, 12.5, 1000.0)?;
        Ok(())
    })
    .unwrap();
    let kept =
        v4::list_duration_stats(&conn, "build", Some("claude.opus"), Some("medium")).unwrap();
    assert_eq!(kept.len(), v4::DURATION_STATS_CAP);
    assert_eq!(kept.first().unwrap().duration_s, 59.0);
    assert_eq!(kept.last().unwrap().duration_s, 10.0);
    assert_eq!(
        v4::list_duration_stats(&conn, "proof", None, None)
            .unwrap()
            .len(),
        1
    );

    // quota_observations: drops rows older than 14 days EXCEPT keeping newest per (account, window).
    let day = 86_400.0;
    orch_store::write(&mut conn, |tx| {
        // Account B has two old rows; only the newest of B must survive when A logs at day 20.
        v4::record_quota_observation(tx, "acct-b", "5h", 0.2, None, 1.0 * day, "api")?;
        v4::record_quota_observation(tx, "acct-b", "5h", 0.4, None, 2.0 * day, "api")?;
        // Account A has one old row and one fresh row at day 20.
        v4::record_quota_observation(tx, "acct-a", "5h", 0.1, None, 1.0 * day, "api")?;
        v4::record_quota_observation(tx, "acct-a", "5h", 0.5, Some(20.5 * day), 20.0 * day, "api")?;
        Ok(())
    })
    .unwrap();
    let a_rows = v4::list_quota_observations(&conn, "acct-a", "5h").unwrap();
    assert_eq!(a_rows.len(), 1);
    assert_eq!(a_rows[0].used_frac, 0.5);
    let b_rows = v4::list_quota_observations(&conn, "acct-b", "5h").unwrap();
    assert_eq!(
        b_rows.len(),
        1,
        "newest per (account, window) is kept even when >14d old"
    );
    assert_eq!(b_rows[0].used_frac, 0.4);
    assert_eq!(
        v4::latest_quota_observation(&conn, "acct-b", "5h")
            .unwrap()
            .unwrap()
            .used_frac,
        0.4
    );
}

#[test]
fn proof_bundles_immutability_atomicity_and_selection() {
    let (_dir, mut conn) = open_v4();
    seed_repo(&mut conn, "R1", "/tmp/r1");
    orch_store::write(&mut conn, |tx| {
        v4::insert_goal_v4(
            tx,
            "G1",
            "R1",
            "g1",
            "active",
            "running",
            Some("M1"),
            &[],
            &GoalV4Update {
                playbook: Some("feature"),
                ..GoalV4Update::default()
            },
            100.0,
        )
    })
    .unwrap();

    // Bundle P1: zero artifacts, one unexercised transition, playbook "feature".
    let b1 = NewProofBundle {
        id: "P1".into(),
        goal_id: "G1".into(),
        card_id: None,
        milestone: "M1".into(),
        sha: "sha1".into(),
        playbook: "feature".into(),
        unexercised: vec!["idle->done".into()],
        created_at: 200.0,
        artifacts: vec![],
    };
    orch_store::write(&mut conn, |tx| v4::insert_proof_bundle(tx, &b1)).unwrap();

    // Change goal's playbook to "bugfix", then write rerun bundle P2 with 2 artifacts.
    let b2 = NewProofBundle {
        id: "P2".into(),
        goal_id: "G1".into(),
        card_id: None,
        milestone: "M1".into(),
        sha: "sha2".into(),
        playbook: "bugfix".into(),
        unexercised: vec![],
        created_at: 200.0, // same timestamp; id DESC breaks ties ("P2" > "P1")
        artifacts: vec![
            NewProofArtifact {
                proof_id: Some("cli-1".into()),
                kind: "cli".into(),
                proof_path: None,
                title: json!({"text": "help"}),
                how: json!({"text": "run"}),
                command: Some(json!(["orch", "--help"])),
                required: true,
                status: "pass".into(),
                flaky: false,
                sha: "sha2".into(),
                file: Some("proof/cli-1.txt".into()),
                excerpt: Some("Usage".into()),
                metric: None,
                created_at: 200.0,
            },
            NewProofArtifact {
                proof_id: Some("cli-2".into()),
                kind: "cli".into(),
                proof_path: None,
                title: json!({"text": "version"}),
                how: json!({"text": "run"}),
                command: Some(json!(["orch", "--version"])),
                required: false,
                status: "pass".into(),
                flaky: false,
                sha: "sha2".into(),
                file: None,
                excerpt: None,
                metric: None,
                created_at: 200.0,
            },
        ],
    };
    orch_store::write(&mut conn, |tx| {
        v4::update_goal_v4_meta(
            tx,
            "G1",
            &GoalV4Update {
                playbook: Some("bugfix"),
                ..GoalV4Update::default()
            },
            200.0,
        )?;
        v4::insert_proof_bundle(tx, &b2)?;
        Ok(())
    })
    .unwrap();

    // Previous bundle P1 keeps its original playbook and unexercised transitions.
    let p1 = v4::get_proof_bundle(&conn, "P1").unwrap().unwrap();
    assert_eq!(p1.playbook, "feature");
    assert_eq!(p1.unexercised, vec!["idle->done"]);
    assert!(p1.artifacts.is_empty());

    // Current bundle picks greatest (created_at, id) and returns artifacts in id ASC order.
    let cur = v4::current_proof_bundle(&conn, "G1", "M1")
        .unwrap()
        .unwrap();
    assert_eq!(cur.id, "P2");
    assert_eq!(cur.artifacts.len(), 2);
    assert!(cur.artifacts[0].id < cur.artifacts[1].id);
    assert_eq!(cur.artifacts[0].proof_id.as_deref(), Some("cli-1"));
    assert_eq!(cur.artifacts[1].proof_id.as_deref(), Some("cli-2"));

    // Atomic rollback: if the second artifact fails validation, P3 and its first artifact both roll back.
    let mut bad = b2.clone();
    bad.id = "P3".into();
    bad.artifacts[1].kind = String::new();
    assert!(orch_store::write(&mut conn, |tx| v4::insert_proof_bundle(tx, &bad)).is_err());
    assert!(v4::get_proof_bundle(&conn, "P3").unwrap().is_none());

    // Retrying with the same id P3 after fixing the artifact succeeds.
    bad.artifacts[1].kind = "cli".into();
    bad.created_at = 210.0;
    orch_store::write(&mut conn, |tx| v4::insert_proof_bundle(tx, &bad)).unwrap();
    assert_eq!(
        v4::current_proof_bundle(&conn, "G1", "M1")
            .unwrap()
            .unwrap()
            .id,
        "P3"
    );
    assert_eq!(v4::list_proof_bundles(&conn, "G1", "M1").unwrap().len(), 3);
}

#[test]
fn kv_helpers_roundtrip_and_fk_enforcement() {
    let (_dir, mut conn) = open_v4();

    // KV helpers (proposal 10).
    orch_store::write(&mut conn, |tx| {
        v4::set_doctor_last_report(tx, &json!({"ok": true}), 300.0)?;
        v4::set_ux_last_seen_at(tx, 295.5, 300.0)?;
        v4::dismiss_todo(tx, "item-1", 4, 300.0)?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        v4::get_doctor_last_report(&conn).unwrap(),
        Some(json!({"ok": true}))
    );
    assert_eq!(v4::get_ux_last_seen_at(&conn).unwrap(), Some(295.5));
    assert_eq!(
        v4::todo_dismissed_version(&conn, "item-1").unwrap(),
        Some(4)
    );
    assert_eq!(v4::todo_dismissed_version(&conn, "missing").unwrap(), None);

    // Foreign keys reject orphan rows across V4 tables.
    assert!(
        orch_store::write(&mut conn, |tx| {
            v4::insert_proof_bundle(
                tx,
                &NewProofBundle {
                    id: "P-orphan".into(),
                    goal_id: "G-missing".into(),
                    card_id: None,
                    milestone: "M1".into(),
                    sha: "sha".into(),
                    playbook: "feature".into(),
                    unexercised: vec![],
                    created_at: 300.0,
                    artifacts: vec![],
                },
            )
        })
        .is_err()
    );

    // SQLite integrity & FK checks are clean.
    let fk_errors: i64 = conn
        .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(fk_errors, 0);
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
}
