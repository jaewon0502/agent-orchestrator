//! Orchestration status view (`ux_query("orchestration")`, DESIGN.md §27.3).
//!
//! Derives live per-role running attempt counts, running worker counts by model,
//! and actual verification token share from the store without mutating state.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use orch_contract::{
    CommanderState, CommanderView, ModelCount, OrchestrationView, RoleRouteView, VerifyShare,
};
use orch_store::{Connection, read, v4};

use super::snapshot::SnapshotError;
use super::{DEFAULT_VERIFY_SHARE_TARGET, EngineFacts};

/// Build an [`OrchestrationView`] from the live store, engine facts, and configured role routes.
///
/// # Errors
/// Returns [`SnapshotError::Store`] if the store cannot be queried.
pub fn build_orchestration_view(
    conn: &Connection,
    facts: &EngineFacts,
    configured_roles: &[RoleRouteView],
) -> Result<OrchestrationView, SnapshotError> {
    let running = read::list_running_attempts(conn)?;
    let mut running_by_role: BTreeMap<String, i64> = BTreeMap::new();
    let mut running_by_model: BTreeMap<(String, String), i64> = BTreeMap::new();

    for attempt in &running {
        *running_by_role.entry(attempt.role.clone()).or_insert(0) += 1;
        let label = attempt
            .served_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&attempt.offering_id)
            .to_owned();
        let vendor = infer_vendor(&attempt.offering_id, &label);
        *running_by_model.entry((vendor, label)).or_insert(0) += 1;
    }

    let mut seen_roles = BTreeSet::new();
    let mut roles: Vec<RoleRouteView> = configured_roles
        .iter()
        .cloned()
        .map(|mut role| {
            role.running_attempts = running_by_role.get(&role.role).copied().unwrap_or(0);
            seen_roles.insert(role.role.clone());
            role
        })
        .collect();

    for (role, count) in running_by_role {
        if !seen_roles.contains(&role) {
            roles.push(RoleRouteView {
                role,
                order: Vec::new(),
                active: Vec::new(),
                models: Vec::new(),
                skipped: Vec::new(),
                running_attempts: count,
            });
        }
    }

    let workers_by_model = running_by_model
        .into_iter()
        .map(|((vendor, label), running)| ModelCount {
            label,
            vendor,
            running,
        })
        .collect();

    let target = if facts.verify_share_target.is_finite() {
        facts.verify_share_target.clamp(0.0, 1.0)
    } else {
        DEFAULT_VERIFY_SHARE_TARGET
    };
    let actual = compute_verify_share_actual(conn)?;

    Ok(OrchestrationView {
        engine_version: facts.engine_version.clone(),
        run_mode: facts.modes.run_mode,
        commander: CommanderView {
            state: CommanderState::NotYet,
            generation: None,
            route: None,
            model: None,
            context_pct: None,
            last_turn_at: None,
            actions_pending: 0,
        },
        roles,
        workers_by_model,
        verify_share: VerifyShare { target, actual },
    })
}

fn compute_verify_share_actual(conn: &Connection) -> Result<Option<f64>, SnapshotError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(None);
    }
    let goals = read::list_goals(conn, None, None)?;
    // Every goal's sums by role in one pass over the ledger, as one query per goal sums them.
    // Cards are read for their ids only: that query decoded nothing else of them.
    let goal_ids: HashSet<&str> = goals.iter().map(|g| g.id.as_str()).collect();
    let cards = read::list_card_goal_ids(conn)?;
    let card_goals: HashMap<&str, &str> = cards
        .iter()
        .filter(|(_, goal_id)| goal_ids.contains(goal_id.as_str()))
        .map(|(id, goal_id)| (id.as_str(), goal_id.as_str()))
        .collect();
    let by_goal = v4::ledger_tokens_by_group_and_role(conn, |card| card_goals.get(card).copied())?;
    let mut verify: i64 = 0;
    let mut build: i64 = 0;
    for by_role in by_goal.values() {
        for (role_tag, &tokens) in by_role {
            if tokens <= 0 {
                continue;
            }
            match role_tag.as_deref() {
                Some("verify" | "proof" | "sweep" | "premise" | "arena") => {
                    verify = verify.saturating_add(tokens);
                }
                Some("build" | "test" | "chore" | "plan") => {
                    build = build.saturating_add(tokens);
                }
                _ => {}
            }
        }
    }
    let total = verify.saturating_add(build);
    if total <= 0 {
        return Ok(None);
    }
    #[allow(clippy::cast_precision_loss)]
    Ok(Some(((verify as f64) / (total as f64)).clamp(0.0, 1.0)))
}

fn infer_vendor(offering_id: &str, label: &str) -> String {
    let offering_lower = offering_id.to_ascii_lowercase();
    let label_lower = label.to_ascii_lowercase();
    for candidate in [offering_lower.as_str(), label_lower.as_str()] {
        if candidate.contains("claude") || candidate.contains("anthropic") {
            return "anthropic".to_owned();
        }
        if candidate.contains("codex")
            || candidate.contains("openai")
            || candidate.starts_with("gpt-")
            || candidate.starts_with("o1")
            || candidate.starts_with("o3")
            || candidate.starts_with("o4")
        {
            return "openai".to_owned();
        }
        if candidate.contains("gemini")
            || candidate.contains("google")
            || candidate.starts_with("agy")
        {
            return "google".to_owned();
        }
    }
    offering_id
        .split([':', '/'])
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_memory() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        orch_store::migrate(&mut conn).unwrap();
        conn
    }

    fn seed_attempt(
        conn: &mut Connection,
        card_id: &str,
        attempt_id: &str,
        role: &str,
        offering_id: &str,
        served_model: Option<&str>,
    ) {
        conn.execute(
            "INSERT OR IGNORE INTO repos (id, source_path, canonical_path, default_branch, \
             created_at) VALUES ('R1', '/tmp/src', '/tmp/can', 'main', 1.0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO goals (id, repo_id, prompt, state, allowed_effects, \
             created_at, updated_at) VALUES ('G1', 'R1', 'goal', 'active', '[]', 1.0, 1.0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO lineages (id, repo_id, owns_paths, test_ids, created_at, \
             updated_at) VALUES ('L1', 'R1', '[]', '[]', 1.0, 1.0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
             created_at, updated_at) VALUES (?, 'G1', 'R1', 'L1', ?, 'code', '{}', 'running', \
             1.0, 1.0)",
            (card_id, card_id),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, \
             base_sha, start_tree, started_at, outcome, served_model) \
             VALUES (?, ?, 'L1', ?, ?, 'local', 'abc', 'def', 10.0, NULL, ?)",
            (attempt_id, card_id, role, offering_id, served_model),
        )
        .unwrap();
    }

    #[test]
    fn builds_live_roles_models_and_verify_share() {
        let mut conn = open_memory();
        seed_attempt(
            &mut conn,
            "C1",
            "A1",
            "build_fast",
            "claude:fast",
            Some("claude-sonnet-4-6"),
        );
        seed_attempt(
            &mut conn,
            "C2",
            "A2",
            "verify",
            "codex:verify",
            Some("gpt-5.4"),
        );
        for role in ["build", "test", "chore"] {
            conn.execute(
                "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, \
                 role_tag) VALUES (20.0, 'A1', 'claude:fast', 6, 4, ?1)",
                [role],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, \
             role_tag) VALUES (21.0, 'A2', 'codex:verify', 50, 20, 'sweep')",
            [],
        )
        .unwrap();
        // Excluded role tags must NOT enter numerator or denominator.
        conn.execute(
            "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, \
             role_tag) VALUES (22.0, 'A1', 'claude:fast', 500, 0, 'other_misc')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, \
             role_tag) VALUES (23.0, 'A1', 'claude:fast', 300, 0, NULL)",
            [],
        )
        .unwrap();

        let configured = vec![RoleRouteView {
            role: "build_fast".into(),
            order: vec!["claude:fast".into()],
            active: vec!["claude:fast".into()],
            models: Vec::new(),
            skipped: Vec::new(),
            running_attempts: 0,
        }];
        let facts = EngineFacts::new("run-1", 30.0);
        let view = build_orchestration_view(&conn, &facts, &configured).unwrap();
        assert_eq!(view.roles.len(), 2);
        assert_eq!(view.roles[0].role, "build_fast");
        assert_eq!(view.roles[0].running_attempts, 1);
        assert_eq!(view.roles[1].role, "verify");
        assert_eq!(view.roles[1].running_attempts, 1);
        assert_eq!(view.workers_by_model.len(), 2);
        assert_eq!(view.workers_by_model[0].vendor, "anthropic");
        assert_eq!(view.workers_by_model[0].label, "claude-sonnet-4-6");
        assert_eq!(view.workers_by_model[1].vendor, "openai");
        assert_eq!(view.workers_by_model[1].label, "gpt-5.4");
        assert!((view.verify_share.actual.unwrap() - 0.7).abs() < 1e-9);
    }

    #[test]
    fn verify_share_is_none_when_only_excluded_tags_exist() {
        let mut conn = open_memory();
        seed_attempt(
            &mut conn,
            "C1",
            "A1",
            "build_fast",
            "claude:fast",
            Some("claude-sonnet-4-6"),
        );
        conn.execute(
            "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, \
             role_tag) VALUES (20.0, 'A1', 'claude:fast', 900, 100, 'misc_tag')",
            [],
        )
        .unwrap();
        let facts = EngineFacts::new("run-2", 30.0);
        let view = build_orchestration_view(&conn, &facts, &[]).unwrap();
        assert_eq!(view.verify_share.actual, None);
    }

    #[test]
    fn verify_share_sums_each_goal_before_dropping_non_positive_sums() {
        let mut conn = open_memory();
        seed_attempt(&mut conn, "C1", "A1", "verify", "codex:verify", None);
        seed_attempt(&mut conn, "C2", "A2", "verify", "codex:verify", None);
        conn.execute(
            "INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, \
             updated_at) VALUES ('G2', 'R1', 'goal', 'done', '[]', 1.0, 1.0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
             created_at, updated_at) VALUES ('C3', 'G2', 'R1', 'L1', 'C3', 'code', '{}', \
             'merged', 1.0, 1.0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, \
             base_sha, start_tree, started_at) \
             VALUES ('A3', 'C3', 'L1', 'build_fast', 'claude:fast', 'local', 'abc', 'def', 10.0)",
            [],
        )
        .unwrap();
        // A card whose goal row is gone, as a database written without foreign keys can
        // hold, counts nowhere.
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        conn.execute(
            "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
             created_at, updated_at) VALUES ('C4', 'G404', 'R1', 'L1', 'C4', 'code', '{}', \
             'merged', 1.0, 1.0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, \
             base_sha, start_tree, started_at) \
             VALUES ('A4', 'C4', 'L1', 'verify', 'codex:verify', 'local', 'abc', 'def', 10.0)",
            [],
        )
        .unwrap();
        for (attempt, tokens, role) in [
            ("A1", 200, "verify"),
            ("A2", -150, "verify"),
            ("A3", 100, "build"),
            ("A3", -400, "verify"),
            ("A4", 1000, "verify"),
        ] {
            conn.execute(
                "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, \
                 role_tag) VALUES (20.0, ?1, 'o', ?2, 0, ?3)",
                (attempt, tokens, role),
            )
            .unwrap();
        }
        // G1's verify rows sum to 50 across its two cards, G2's to below zero, which counts
        // nothing: 50 of 150, where summing card by card would give 200 of 300.
        let view = build_orchestration_view(&conn, &EngineFacts::new("run-3", 30.0), &[]).unwrap();
        assert!((view.verify_share.actual.unwrap() - 50.0 / 150.0).abs() < 1e-12);
    }

    #[test]
    fn verify_share_reads_no_more_of_a_card_than_its_ids_and_fails_as_each_goal_read() {
        let mut conn = open_memory();
        seed_attempt(&mut conn, "C1", "A1", "verify", "codex:verify", None);
        conn.execute(
            "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, \
             role_tag) VALUES (20.0, 'A1', 'o', 30, 0, 'verify')",
            [],
        )
        .unwrap();
        // The per-goal query decoded nothing of a card but its ids.
        conn.execute(
            "UPDATE cards SET updated_at = 'x', kind = x'00', state = x'00' WHERE id = 'C1'",
            [],
        )
        .unwrap();
        let facts = EngineFacts::new("run-4", 30.0);
        let view = build_orchestration_view(&conn, &facts, &[]).unwrap();
        assert_eq!(view.verify_share.actual, Some(1.0));
        // A ledger row of a goal's card fails it with that goal's query's own error.
        conn.execute(
            "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, \
             role_tag) VALUES (21.0, 'A1', 'o', 1.5, 0, 'verify')",
            [],
        )
        .unwrap();
        let per_goal = SnapshotError::from(v4::ledger_tokens_by_role(&conn, "G1").unwrap_err());
        let err = build_orchestration_view(&conn, &facts, &[]).unwrap_err();
        assert_eq!(format!("{err:?}"), format!("{per_goal:?}"));
    }
}
