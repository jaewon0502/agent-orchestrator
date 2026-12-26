//! A frozen copy of the per-goal snapshot path at main 95fc0079, kept only as the
//! byte-identity oracle for [`snapshot`]: the tests here build databases and check that the
//! bulk reads encode the same snapshot, and fail where the per-goal reads fail.
//!
//! Do not edit it to follow later snapshot changes. When the snapshot's contents change on
//! purpose, these tests are retired, not updated.

use super::*;

/// The old `load_snapshot_briefings`: every `goal_done` row decoded.
fn reference_snapshot_briefings(
    conn: &Connection,
) -> Result<crate::uxview::briefing::SnapshotBriefings, StoreError> {
    use crate::uxview::briefing::{SnapshotBriefings, UnreadBriefingEntry, decode_raw_briefing};
    if orch_store::user_version(conn)? < 4 {
        return Ok(SnapshotBriefings::default());
    }
    let mut unread = Vec::new();
    for raw in v4::list_raw_unread_briefings(conn)? {
        let created_at = raw.created_at;
        if let Some(briefing) = decode_raw_briefing(&raw) {
            unread.push(UnreadBriefingEntry {
                briefing,
                created_at,
            });
        }
    }
    let mut latest_goal_briefings = BTreeMap::new();
    for raw in v4::list_raw_goal_done_briefings(conn)? {
        if let Some(briefing) = decode_raw_briefing(&raw)
            && let Some(goal_id) = briefing.goal_id
        {
            latest_goal_briefings
                .entry(goal_id)
                .or_insert(briefing.briefing_id);
        }
    }
    Ok(SnapshotBriefings {
        unread,
        latest_goal_briefings,
    })
}

/// The old per-goal M1 preview check.
fn reference_passing_m1_proof(conn: &Connection, goal_id: &str) -> Result<bool, StoreError> {
    let mut latest = conn.prepare(
        "SELECT id FROM proof_bundles \
         WHERE goal_id = ?1 AND card_id IS NULL AND milestone = 'M1' \
         ORDER BY created_at DESC, rowid DESC \
         LIMIT 1",
    )?;
    let mut rows = latest.query([goal_id])?;
    let Some(row) = rows.next()? else {
        return Ok(false);
    };
    let bundle_id: String = row.get(0)?;
    let total: i64 = conn.query_row(
        "SELECT COUNT(*) FROM proof_artifacts WHERE bundle_id = ?1",
        [&bundle_id],
        |r| r.get(0),
    )?;
    if total <= 0 {
        return Ok(false);
    }
    let failed_required: i64 = conn.query_row(
        "SELECT COUNT(*) FROM proof_artifacts \
         WHERE bundle_id = ?1 AND required = 1 AND (status != 'pass' OR flaky != 0)",
        [&bundle_id],
        |r| r.get(0),
    )?;
    Ok(failed_required == 0)
}

/// The old per-goal verify share.
fn reference_verify_share_actual(
    conn: &Connection,
    goal_id: &str,
) -> Result<Option<f64>, StoreError> {
    let by_role = v4::ledger_tokens_by_role(conn, goal_id)?;
    let mut verify_tokens = 0i64;
    let mut build_tokens = 0i64;
    for (role, tokens) in by_role {
        if tokens <= 0 {
            continue;
        }
        match role.as_deref() {
            Some("verify" | "proof" | "sweep" | "premise" | "arena") => {
                verify_tokens = verify_tokens.saturating_add(tokens);
            }
            Some("build" | "test" | "chore" | "plan") => {
                build_tokens = build_tokens.saturating_add(tokens);
            }
            _ => {}
        }
    }
    let total = verify_tokens.saturating_add(build_tokens);
    if total <= 0 {
        return Ok(None);
    }
    #[allow(clippy::cast_precision_loss)]
    Ok(Some((verify_tokens as f64) / (total as f64)))
}

/// The old per-card schema 4 fields.
fn reference_load_card_v4_fields(
    conn: &Connection,
    card_id: &str,
    running_attempt_id: Option<&str>,
) -> Result<CardV4Fields, StoreError> {
    let (milestone_raw, playbook_raw): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT milestone, playbook FROM cards WHERE id = ?1",
            [card_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap_or((None, None));
    let attempt_mode = match running_attempt_id {
        Some(aid) => conn
            .query_row("SELECT mode FROM attempts WHERE id = ?1", [aid], |r| {
                r.get::<_, Option<String>>(0)
            })
            .ok()
            .flatten()
            .as_deref()
            .and_then(text_enum),
        None => None,
    };
    Ok(CardV4Fields {
        milestone: milestone_raw.as_deref().and_then(text_enum),
        playbook: playbook_raw.as_deref().and_then(text_enum),
        attempt_mode,
    })
}

/// The old `Card::done`.
fn reference_done(state: CardState) -> bool {
    matches!(state, CardState::Merged | CardState::Cancelled)
}

/// The old merged window, over whole card rows.
fn reference_recent_merged<'a>(cards: &[&Card<'a>]) -> BTreeSet<&'a str> {
    let mut merged: Vec<&Card<'a>> = cards
        .iter()
        .copied()
        .filter(|c| c.state == CardState::Merged)
        .collect();
    merged.reverse();
    merged.sort_by(|a, b| b.row.updated_at.total_cmp(&a.row.updated_at));
    merged
        .into_iter()
        .take(RECENT_MERGED)
        .map(|c| c.row.id.as_str())
        .collect()
}

/// [`snapshot`] as it read the database before the bulk reads: every card row whole, and
/// for each goal its own queries. Rows are built by the same functions, so a difference
/// is one in what was read.
#[allow(clippy::too_many_lines)]
fn reference_snapshot(
    conn: &Connection,
    facts: &EngineFacts,
    now: f64,
    versions: &mut TodoVersions,
) -> Result<Snapshot, SnapshotError> {
    let stops = read::active_stops(conn)?;
    let pause_info = pause_info(conn, facts)?;
    let engine_health = engine(facts, &stops, None, pause_info);
    // Project RecoveryBanner and `goal.interrupted` when a foreground lease-loss pause has been
    // durably recorded in `kv` and is not overridden by a full stop or human pause.
    let lease_lost_recovery = pause_info.is_some_and(|p| p.lease_lost)
        && engine_health.state == EngineState::Paused
        && engine_health.paused_reason.as_deref() == Some("lease_lost");
    // A new manager goes on by itself with what the last one left (§26.6 U34); a stop or a
    // pause has its own rows.
    let resumed = engine_health.state == EngineState::Running;
    let has_v4 = orch_store::user_version(conn)? >= 4;
    let all = read::list_cards(conn, read::CardFilter::default())?;
    let cards: Vec<Card<'_>> = all.iter().filter_map(Card::of).collect();
    let goals = read::list_goals(conn, None, None)?;
    let running: HashMap<String, AttemptRow> = read::list_running_attempts(conn)?
        .into_iter()
        .map(|a| (a.card_id.clone(), a))
        .collect();
    let snap_briefings = reference_snapshot_briefings(conn)?;
    // Every goal this program can read: §27.1 bounds only the cards, and no event removes a goal
    // (§27.6), so a goal a snapshot has stays in every later one.
    let mut goal_rows = Vec::with_capacity(goals.len());
    for g in &goals {
        let Some(state) = GoalState::parse(&g.state) else {
            continue;
        };
        let meta = if has_v4 {
            v4::get_goal_v4_meta(conn, &g.id)?
        } else {
            None
        };
        let actual_verify_share = if has_v4 {
            reference_verify_share_actual(conn, &g.id)?
        } else {
            None
        };
        let preview_ready = if has_v4 {
            reference_passing_m1_proof(conn, &g.id)?
        } else {
            false
        };
        let mine = cards.iter().filter(|c| c.row.goal_id == g.id);
        let counts = GoalCardCounts {
            total: mine.clone().count(),
            merged: mine.filter(|c| c.state == CardState::Merged).count(),
        };
        goal_rows.push(goal_row(
            g,
            state,
            meta.as_ref(),
            actual_verify_share,
            preview_ready,
            lease_lost_recovery || (resumed && facts.restarted_goals.contains(&g.id)),
            counts,
            facts,
            snap_briefings.latest_goal_briefings.get(&g.id).cloned(),
        ));
    }
    if has_v4 {
        drop_undone_previews(conn, &mut goal_rows)?;
    }
    let goal_playbooks: HashMap<&str, PlaybookKind> = goal_rows
        .iter()
        .map(|g| (g.goal_id.as_str(), g.playbook))
        .collect();
    let listed: BTreeSet<&str> = goal_rows.iter().map(|g| g.goal_id.as_str()).collect();
    // Filter to readable goals before taking the RECENT_MERGED window so an unreadable goal's
    // merged card never displaces a visible one, then derive every count and row from those.
    let listed_cards: Vec<&Card<'_>> = cards
        .iter()
        .filter(|c| listed.contains(c.row.goal_id.as_str()))
        .collect();
    let merged = reference_recent_merged(&listed_cards);
    let shown: Vec<&Card<'_>> = listed_cards
        .iter()
        .copied()
        .filter(|c| !reference_done(c.state) || merged.contains(c.row.id.as_str()))
        .collect();
    let shown_ids: BTreeSet<&str> = shown.iter().map(|c| c.row.id.as_str()).collect();

    let mut lineages: HashMap<&str, Option<LineageRow>> = HashMap::new();
    for c in shown.iter().filter(|c| c.state == CardState::Held) {
        if !lineages.contains_key(c.row.lineage_id.as_str()) {
            lineages.insert(
                &c.row.lineage_id,
                read::get_lineage(conn, &c.row.lineage_id)?,
            );
        }
    }
    let holds = holds(conn, &shown, &lineages, has_v4)?;
    // Only a held card needs the log read.
    let held_since = if lineages.is_empty() {
        HashMap::new()
    } else {
        crate::events::held_since(conn)?
    };
    let mut card_rows = Vec::with_capacity(shown.len());
    for c in &shown {
        let lineage = lineages
            .get(c.row.lineage_id.as_str())
            .and_then(Option::as_ref);
        let attempt = running.get(&c.row.id);
        let goal_pb = goal_playbooks
            .get(c.row.goal_id.as_str())
            .copied()
            .unwrap_or(PlaybookKind::Feature);
        let v4_card = if has_v4 {
            reference_load_card_v4_fields(conn, &c.row.id, attempt.map(|a| a.id.as_str()))?
        } else {
            CardV4Fields::default()
        };
        let mut card = card_row(c, attempt, lineage, goal_pb, v4_card, now);
        if let Some(hold) = &mut card.hold {
            hold.since = *held_since.get(&c.row.id).unwrap_or(&hold.since);
        }
        card_rows.push(card);
    }

    let notices = notices::list(conn)?;
    let unread_goal_briefings: Vec<todo::UnreadBriefing<'_>> = snap_briefings
        .unread
        .iter()
        .filter_map(|entry| {
            if entry.briefing.scope != BriefingScope::GoalDone {
                return None;
            }
            let goal_id = entry.briefing.goal_id.as_deref()?;
            listed.contains(goal_id).then_some(todo::UnreadBriefing {
                briefing_id: &entry.briefing.briefing_id,
                goal_id,
                created_at: entry.created_at,
            })
        })
        .collect();
    let mut pending_landings: Vec<todo::PendingLanding<'_>> = Vec::new();
    let mut publishing = Vec::new();
    if has_v4 {
        for goal in &goal_rows {
            if matches!(goal.phase, GoalPhase::Briefing | GoalPhase::SeedOnly) {
                let landings = v4::list_landings(conn, &goal.goal_id)?;
                let under_way = landings.last().is_some_and(|row| row.state == "landing");
                let last_effective = landings
                    .into_iter()
                    .rev()
                    .find(|row| matches!(row.state.as_str(), "landed" | "reverted"));
                let currently_landed = last_effective
                    .as_ref()
                    .is_some_and(|row| row.state == "landed" && row.undo_of_merge_id.is_none());
                if !currently_landed && !under_way {
                    pending_landings.push(todo::PendingLanding::of(conn, goal)?);
                }
                if let Some(asked) = draft_pr::asked(conn, &goal.goal_id)? {
                    publishing.push((goal.goal_id.clone(), asked));
                }
            }
        }
    }
    let pending_skills = crate::skills::pending_summary(conn)?;
    let human_paused_since = pause_info.filter(|p| !p.lease_lost).map(|p| p.since);
    let phase0 = if has_v4 {
        match crate::phase0::session::list_active_sessions(conn, |goal_id| {
            crate::phase0::blueprint::load_blueprint(conn, goal_id, None)
                .ok()
                .flatten()
        }) {
            Ok(sessions) => sessions
                .into_iter()
                .filter(|s| listed.contains(s.goal_id.as_str()))
                .map(|mut s| {
                    // A draft has no mode of its own yet: it shows the one its goal row shows.
                    if let Some(goal) = goal_rows.iter().find(|g| g.goal_id == s.goal_id) {
                        s.approval_mode = goal.approval_mode;
                    }
                    s
                })
                .collect(),
            Err(crate::phase0::session::SessionError::Store(e)) => return Err(e.into()),
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let phase0_rows = todo::phase0_rows(conn, &phase0, &goal_rows)?;
    let todo = todo::board(&Inputs {
        stops: &stops,
        paused_since: human_paused_since,
        repository: None,
        holds,
        notices: &notices,
        cards: &shown_ids,
        pending_apply: facts.pending_apply.as_ref(),
        no_route_since: None,
        unread_briefings: unread_goal_briefings,
        pending_landings,
        publishing,
        pending_skills,
        phase0: phase0_rows,
        failed_proofs: todo::failed_proofs(conn, &goal_rows)?,
        previews: todo::m1_previews(conn, &goal_rows)?,
        trouble: todo::trouble::rows(conn, None, now)?,
        single_judge: BTreeMap::new(),
        packages: crate::manager::packages::shown(conn)?,
        one_way: Vec::new(),
    });
    let count = |states: &[CardState]| {
        i64::try_from(shown.iter().filter(|c| states.contains(&c.state)).count())
            .unwrap_or(i64::MAX)
    };
    let counters = Counters {
        merged_today: read::merged_since(conn, day_start(now))?,
        running: count(&[CardState::Running]),
        judging: count(&[CardState::Judging]),
        merge_queue: count(&[CardState::Queued, CardState::Merging]),
        held: count(&[CardState::Held]),
        waiting_human: i64::try_from(todo.decide_now.len()).unwrap_or(i64::MAX),
    };
    let recovery = if lease_lost_recovery || resumed {
        let interrupted_goals: Vec<String> = goal_rows
            .iter()
            .filter(|g| g.interrupted)
            .map(|g| g.goal_id.clone())
            .collect();
        if interrupted_goals.is_empty() {
            None
        } else {
            let interrupted_set: BTreeSet<&str> =
                interrupted_goals.iter().map(String::as_str).collect();
            let cards_left = i64::try_from(
                listed_cards
                    .iter()
                    .filter(|c| {
                        !reference_done(c.state) && interrupted_set.contains(c.row.goal_id.as_str())
                    })
                    .count(),
            )
            .unwrap_or(i64::MAX);
            Some(RecoveryBanner {
                goal_ids: interrupted_goals,
                cards_left,
                cause: if resumed { "restart" } else { "lease_lost" }.to_owned(),
            })
        }
    } else {
        None
    };
    let mut banners = crate::uxview::briefing::unread_banners(&snap_briefings.unread);
    banners.extend(crate::feedback::waiting_banners(conn)?);
    let snap = Snapshot {
        contract_version: CONTRACT_VERSION.to_owned(),
        run_id: facts.run_id.clone(),
        seq: facts.seq,
        at: now,
        modes: facts.modes.clone(),
        engine: engine_health,
        orchestration: orchestration(facts),
        counters,
        limits: crate::quota::derive_limit_rows(conn, &facts.quota_accounts, now)?,
        places: Vec::new(),
        goals: goal_rows,
        cards: card_rows,
        todo,
        phase0,
        recovery,
        banners,
        unread_briefings: crate::uxview::briefing::unread_count(&snap_briefings.unread),
    };
    finished(conn, snap, MAX_SNAPSHOT_BYTES, versions)
}

const T0: f64 = 1_765_400_000.0;

macro_rules! exec {
    ($conn:expr, $sql:expr, $params:expr $(,)?) => {
        $conn
            .execute($sql, $params)
            .unwrap_or_else(|e| panic!("{}: {e}", $sql))
    };
}

/// Goals, cards, attempts and merges of every kind schema 3 has.
#[allow(clippy::too_many_lines)]
fn schema3_rows(conn: &Connection) {
    exec!(
        conn,
        "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
         VALUES ('R1', '/src', '/can', 'main', 1.0)",
        [],
    );
    let goals = [
        ("G1", "active"),
        ("G2", "active"),
        ("G3", "done"),
        ("G4", "done"),
        ("G5", "done"),
        ("G6", "done"),
        ("G7", "cancelled"),
        ("G8", "needs_cards"),
        ("G9", "weird"),
        ("G10", "done"),
        ("G11", "done"),
    ];
    for (n, (id, state)) in goals.iter().enumerate() {
        #[allow(clippy::cast_precision_loss)]
        let at = 10.0 + n as f64;
        exec!(
            conn,
            "INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, \
             updated_at) VALUES (?1, 'R1', ?2, ?3, '[]', ?4, ?5)",
            (id, format!("Goal {id}\nsecond line"), state, at, at + 100.0),
        );
    }
    let lineage = |id: &str, strikes: i64, held: bool| {
        exec!(
            conn,
            "INSERT INTO lineages (id, repo_id, owns_paths, test_ids, strikes, held, \
             created_at, updated_at) VALUES (?1, 'R1', '[]', '[]', ?2, ?3, 1.0, 1.0)",
            (id, strikes, held),
        );
    };
    lineage("L_STRUCK", 3, true);
    lineage("L_HELD", 2, true);
    let card = |n: u32,
                goal: &str,
                lineage: &str,
                kind: &str,
                state: &str,
                hold: Option<&str>,
                updated_at: f64| {
        let id = format!("C{n:05}");
        let spec = if n.is_multiple_of(3) {
            serde_json::json!({"slug": format!("s{n}")})
        } else {
            serde_json::json!({"title": format!("Card {n}"), "instructions": "do it"})
        };
        exec!(
            conn,
            "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
             acceptance_hashes, hold_kind, hold_reason, created_at, updated_at) \
             VALUES (?1, ?2, 'R1', ?3, ?4, ?5, ?6, ?7, '[[\"t.py\",\"ab\"]]', ?8, ?9, 5.0, ?10)",
            (
                &id,
                goal,
                lineage,
                format!("s{n}"),
                kind,
                spec.to_string(),
                state,
                hold,
                hold.map(|_| "held"),
                updated_at,
            ),
        );
        id
    };
    let own = |n: u32| {
        let id = format!("L{n}");
        exec!(
            conn,
            "INSERT INTO lineages (id, repo_id, owns_paths, test_ids, strikes, held, \
             created_at, updated_at) VALUES (?1, 'R1', '[]', '[]', 0, 0, 1.0, 1.0)",
            [&id],
        );
        id
    };
    // Merged cards over listed goals and one unreadable goal, more than the window, with
    // tied update times and ids out of insertion order.
    let merged_goals = ["G1", "G2", "G3", "G4", "G5", "G6", "G10", "G7", "G9"];
    for i in 1..=40u32 {
        let n = (i * 17) % 41;
        let goal = merged_goals[(i as usize) % merged_goals.len()];
        let at = 1000.0 + f64::from(i % 13) * 10.0 + if goal == "G9" { 500.0 } else { 0.0 };
        let id = card(n, goal, &own(n), "build", "merged", None, at);
        exec!(
            conn,
            "INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, \
             expected_old_sha, enqueued_at, updated_at, merged_at) \
             VALUES (?1, 'R1', ?2, 'merged', 'c', 'o', ?3, ?3, ?3)",
            (format!("M{i}"), &id, T0 - f64::from(i) * 3_000.0),
        );
        exec!(
            conn,
            "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, \
             base_sha, start_tree, started_at, ended_at, outcome) \
             VALUES (?1, ?2, ?3, 'build', 'claude-opus', 'local', 'b', 't', 1.0, 2.0, \
             'succeeded')",
            (format!("A{i}"), &id, format!("L{n}")),
        );
    }
    // Live cards of every state, and some this program cannot read.
    let live = [
        (101, "G1", "ready"),
        (102, "G1", "waiting"),
        (103, "G1", "running"),
        (104, "G2", "running"),
        (105, "G1", "judging"),
        (106, "G2", "queued"),
        (107, "G2", "merging"),
        (108, "G1", "checking"),
        (109, "G1", "red_check"),
        (110, "G2", "pinned"),
        (111, "G2", "stopped"),
        (112, "G1", "waiting_env"),
        (113, "G1", "cancelled"),
        (114, "G2", "zombie"),
        (115, "G9", "ready"),
        (116, "G8", "ready"),
    ];
    for (n, goal, state) in live {
        card(
            n,
            goal,
            &own(n),
            "build",
            state,
            None,
            2000.0 + f64::from(n),
        );
    }
    card(117, "G1", &own(117), "weird_kind", "ready", None, 2117.0);
    // Holds: two cards of a struck lineage, the second the third failure; a held lineage
    // with no strike rows; a blocked card; a held card with no kind.
    let s1 = card(
        120,
        "G1",
        "L_STRUCK",
        "build",
        "held",
        Some("strikes"),
        2120.0,
    );
    let s2 = card(
        121,
        "G1",
        "L_STRUCK",
        "build",
        "held",
        Some("strikes"),
        2121.0,
    );
    card(122, "G2", "L_HELD", "build", "held", None, 2122.0);
    card(
        123,
        "G2",
        &own(123),
        "build",
        "held",
        Some("blocked"),
        2123.0,
    );
    card(124, "G1", &own(124), "build", "held", None, 2124.0);
    for (k, c) in [&s1, &s2, &s2].into_iter().enumerate() {
        exec!(
            conn,
            "INSERT INTO lineage_strikes (lineage_id, card_id, test_ids, reason, created_at) \
             VALUES ('L_STRUCK', ?1, '[]', 'failed', ?2)",
            (c, 3000.0 + f64::from(u32::try_from(k).unwrap())),
        );
    }
    // Running attempts, one card with two.
    for (id, card, lineage, started) in [
        ("A201", "C00103", "L103", T0 - 300.0),
        ("A202", "C00104", "L104", T0 - 200.0),
        ("A203", "C00103", "L103", T0 - 100.0),
    ] {
        exec!(
            conn,
            "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, \
             base_sha, start_tree, started_at) \
             VALUES (?1, ?2, ?3, 'build', 'claude-opus', 'local', 'b', 't', ?4)",
            (id, card, lineage, started),
        );
    }
    // Ended attempts of live and unreadable cards, for the ledger.
    for (id, card, lineage) in [
        ("A301", "C00101", "L101"),
        ("A302", "C00106", "L106"),
        ("A303", "C00115", "L115"),
    ] {
        exec!(
            conn,
            "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, \
             base_sha, start_tree, started_at, ended_at, outcome) \
             VALUES (?1, ?2, ?3, 'build', 'claude-opus', 'local', 'b', 't', 1.0, 2.0, \
             'failed')",
            (id, card, lineage),
        );
    }
}

/// The schema 4 columns and tables: goal choices, card plan fields, attempt modes, ledger
/// roles, proof bundles, landings and briefings.
#[allow(clippy::too_many_lines)]
fn schema4_rows(conn: &mut Connection) {
    for (id, phase, approval, metric, landing, form, playbook) in [
        (
            "G1",
            "running",
            Some("auto"),
            None,
            Some("main"),
            Some("cli"),
            Some("prototype"),
        ),
        (
            "G2",
            "launching",
            Some("bogus"),
            Some("bogus"),
            None,
            None,
            None,
        ),
        (
            "G3",
            "briefing",
            None,
            None,
            None,
            Some("web_app"),
            Some("feature"),
        ),
        ("G4", "seed_only", None, None, Some("draft_pr"), None, None),
        (
            "G5",
            "briefing",
            Some("review_important"),
            None,
            None,
            None,
            None,
        ),
        ("G6", "briefing", None, None, None, None, Some("bogus")),
        ("G8", "intake", None, None, None, None, None),
        ("G10", "landed", None, None, None, None, None),
        ("G11", "done", None, None, None, None, None),
    ] {
        exec!(
            conn,
            "UPDATE goals SET phase = ?2, approval_mode = ?3, metric_scoring = ?4, \
             landing_target = ?5, form = ?6, playbook = ?7 WHERE id = ?1",
            (id, phase, approval, metric, landing, form, playbook),
        );
    }
    exec!(
        conn,
        "UPDATE goals SET model_override_json = '{\"build\": \"x\"}' WHERE id = 'G2'",
        []
    );
    exec!(
        conn,
        "UPDATE cards SET milestone = 'M1', playbook = 'bugfix' WHERE id = 'C00101'",
        []
    );
    exec!(
        conn,
        "UPDATE cards SET milestone = 'M9', playbook = 'bogus' WHERE id = 'C00102'",
        []
    );
    exec!(
        conn,
        "UPDATE cards SET milestone = 'M2' WHERE id = 'C00105'",
        []
    );
    exec!(
        conn,
        "UPDATE attempts SET mode = 'arena' WHERE id = 'A203'",
        []
    );
    exec!(
        conn,
        "UPDATE attempts SET mode = 'bogus' WHERE id = 'A202'",
        []
    );
    // Ledger: a different verify share per goal, a role nothing counts, a negative sum,
    // rows naming no attempt, and a sum no integer read takes on the unreadable goal.
    for (attempt, tokens_in, tokens_out, role) in [
        (Some("A1"), 400, 300, Some("verify")),
        (Some("A10"), 200, 100, Some("build")),
        (Some("A2"), 50, 50, Some("proof")),
        (Some("A11"), 300, 100, Some("plan")),
        (Some("A20"), 40, 10, Some("sweep")),
        (Some("A2"), 900, 100, None),
        (Some("A11"), 990, 9, Some("other")),
        (Some("A302"), 25, 25, Some("verify")),
        (Some("A3"), 400, 100, Some("build")),
        (Some("A4"), -50, -50, Some("verify")),
        (Some("A13"), 0, 0, Some("build")),
        (Some("A5"), 5, 5, Some("premise")),
        (Some("A14"), 20, 10, Some("arena")),
        (Some("A23"), 40, 20, Some("build")),
        (Some("A11"), 20, 10, Some("test")),
        (Some("A11"), 10, 10, Some("chore")),
        (None, 1000, 1000, Some("verify")),
        (Some("A999"), 1000, 1000, Some("build")),
        (Some("A201"), 70, 0, Some("verify")),
    ] {
        exec!(
            conn,
            "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, role_tag) \
             VALUES (1.0, ?1, 'claude-opus', ?2, ?3, ?4)",
            (attempt, tokens_in, tokens_out, role),
        );
    }
    // Planning calls name their goal themselves; the unreadable goal's count nowhere.
    for (goal, tokens) in [("G2", 150), ("G9", 1000)] {
        exec!(
            conn,
            "INSERT INTO ledger (ts, goal_id, offering_id, tokens_in, tokens_out, role_tag) \
             VALUES (1.0, ?1, 'claude-opus', ?2, 0, 'plan')",
            (goal, tokens),
        );
    }
    // Proof bundles: latest by time, then by insertion; card-level and other milestones
    // never count; empty, flaky and optional-failure bundles.
    let bundle = |id: &str,
                  goal: &str,
                  card: Option<&str>,
                  milestone: &str,
                  at: f64,
                  artifacts: &[(bool, &str, bool)]| {
        exec!(
            conn,
            "INSERT INTO proof_bundles (id, goal_id, card_id, milestone, sha, playbook, \
             unexercised_json, created_at) VALUES (?1, ?2, ?3, ?4, 's', 'feature', '[]', ?5)",
            (id, goal, card, milestone, at),
        );
        for (k, (required, status, flaky)) in artifacts.iter().enumerate() {
            exec!(
                conn,
                "INSERT INTO proof_artifacts (bundle_id, proof_id, kind, title_json, how_json, \
                 required, status, flaky, sha, created_at) \
                 VALUES (?1, ?2, 'cli_transcript', '{}', '{}', ?3, ?4, ?5, 's', ?6)",
                (id, format!("p{k}"), required, status, flaky, at),
            );
        }
    };
    let pass: &[(bool, &str, bool)] = &[(true, "pass", false)];
    let fail: &[(bool, &str, bool)] = &[(true, "fail", false)];
    bundle("PB1", "G1", None, "M1", 100.0, pass);
    bundle("PB2", "G1", None, "M1", 200.0, fail);
    bundle("PB3", "G1", Some("C00101"), "M1", 300.0, pass);
    bundle("PB4", "G1", None, "M2", 400.0, pass);
    bundle("PB5", "G2", None, "M1", 500.0, pass);
    bundle("PB6", "G2", None, "M1", 500.0, fail);
    bundle("PB7", "G3", None, "M1", 100.0, &[]);
    bundle("PB8", "G4", None, "M1", 100.0, &[(true, "pass", true)]);
    bundle(
        "PB9",
        "G5",
        None,
        "M1",
        100.0,
        &[(true, "pass", false), (false, "fail", false)],
    );
    bundle("PB10", "G9", None, "M1", 100.0, pass);
    bundle("PB11", "G10", None, "M1", 50.0, fail);
    bundle("PB12", "G10", None, "M1", 60.0, pass);
    // Landings, their ids interleaved across goals.
    for (goal, state, undo) in [
        ("G4", "landed", None),
        ("G5", "reverted", None),
        ("G6", "landed", Some("M3")),
        ("G4", "reverted", None),
        ("G5", "landed", None),
        ("G10", "landed", None),
        ("G5", "failed", None),
        ("G9", "landed", None),
    ] {
        exec!(
            conn,
            "INSERT INTO landings (goal_id, repo_id, target, branch, sha, state, \
             undo_of_merge_id, created_at, updated_at) \
             VALUES (?1, 'R1', 'branch', 'orch/x', 's', ?2, ?3, 1.0, 1.0)",
            (goal, state, undo),
        );
    }
    // Briefings: goal_done ones generated from the rows, an older valid one behind a
    // corrupt newest one, a goal whose only ones are corrupt, ties on time, an away one.
    for (goal, at) in [
        ("G3", 5000.0),
        ("G5", 5001.0),
        ("G5", 5002.0),
        ("G6", 5003.0),
        ("G10", 5004.0),
        ("G10", 5004.0),
        ("G10", 5010.0),
    ] {
        assert!(
            crate::uxview::briefing::generate_goal_done_briefing(conn, None, goal, 0.7, at)
                .unwrap()
                .is_some(),
            "goal_done briefing of {goal}"
        );
    }
    exec!(
        conn,
        "UPDATE briefings SET payload_json = '{bad' WHERE rowid IN \
         (SELECT rowid FROM briefings WHERE goal_id IN ('G5', 'G6') \
          ORDER BY created_at DESC LIMIT 2)",
        [],
    );
    exec!(
        conn,
        "UPDATE briefings SET payload_json = '{\"briefing_id\": 1}' WHERE rowid = \
         (SELECT MAX(rowid) FROM briefings WHERE goal_id = 'G10')",
        [],
    );
    assert!(
        crate::uxview::briefing::generate_away_briefing(conn, 0.0, 0.7, T0 - 10.0)
            .unwrap()
            .is_some()
    );
    exec!(
        conn,
        "UPDATE briefings SET read_at = 6000.0 WHERE goal_id = 'G3'",
        []
    );
    // Last, as briefings sum the whole ledger: a token sum no integer read takes, on the
    // unreadable goal only, which no snapshot read may reach.
    exec!(
        conn,
        "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, role_tag) \
         VALUES (1.0, 'A303', 'claude-opus', 1.5, 1, 'verify')",
        [],
    );
}

fn assert_same_bytes(conn: &Connection, facts: &EngineFacts, now: f64) -> Snapshot {
    let new = snapshot(conn, facts, now, &mut TodoVersions::new()).expect("snapshot");
    let old = reference_snapshot(conn, facts, now, &mut TodoVersions::new()).expect("reference");
    let (new_bytes, old_bytes) = (
        serde_json::to_vec(&new).unwrap(),
        serde_json::to_vec(&old).unwrap(),
    );
    assert!(
        new_bytes == old_bytes,
        "snapshot differs from the per-goal reads at {now}:\nnew {}\nold {}",
        String::from_utf8_lossy(&new_bytes),
        String::from_utf8_lossy(&old_bytes)
    );
    new
}

#[test]
fn bulk_reads_encode_the_same_snapshot_as_per_goal_reads() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
    orch_store::migrate_to(&mut conn, 3).unwrap();
    schema3_rows(&conn);
    let facts = EngineFacts::new("run-same", T0 - 50.0);
    let v3 = assert_same_bytes(&conn, &facts, T0);
    assert!(v3.goals.iter().all(|g| g.verify_share.actual.is_none()));

    orch_store::migrate(&mut conn).unwrap();
    schema4_rows(&mut conn);
    for now in [T0, T0 + 86_400.0] {
        let snap = assert_same_bytes(&conn, &facts, now);
        // The database has what each bulk read must get right.
        let goal = |id: &str| snap.goals.iter().find(|g| g.goal_id == id).unwrap();
        assert!(snap.goals.iter().all(|g| g.goal_id != "G9"));
        assert!(snap.cards.iter().all(|c| c.state != CardState::Cancelled));
        assert_eq!(
            snap.cards
                .iter()
                .filter(|c| c.state == CardState::Merged)
                .count(),
            RECENT_MERGED
        );
        // Ledger rows reach a goal through its live and merged cards' attempts; G5 sums
        // to nothing positive and G9's rows are never read.
        let share = |id: &str| goal(id).verify_share.actual;
        assert_eq!(share("G1"), Some(1.0));
        assert!((share("G2").unwrap() - 750.0 / 1200.0).abs() < 1e-12);
        assert!((share("G3").unwrap() - 150.0 / 600.0).abs() < 1e-12);
        assert_eq!(share("G4"), Some(0.0));
        assert_eq!(share("G5"), None);
        assert!((share("G6").unwrap() - 0.4).abs() < 1e-12);
        let ready: Vec<&str> = snap
            .goals
            .iter()
            .filter(|g| g.preview_ready)
            .map(|g| g.goal_id.as_str())
            .collect();
        assert_eq!(ready, ["G5", "G10"]);
        assert!(goal("G5").briefing_id.is_some());
        assert!(goal("G6").briefing_id.is_none());
        assert!(goal("G10").briefing_id.is_some());
        let landing: Vec<&str> = snap
            .todo
            .decide_now
            .iter()
            .chain(&snap.todo.fyi)
            .filter(|t| t.kind == orch_contract::TodoKind::LandingPending)
            .map(|t| t.item_id.as_str())
            .collect();
        assert_eq!(landing.len(), 3, "{landing:?}");
    }
    // A lease-lost pause: interrupted goals and the cards they have left.
    orch_store::write(&mut conn, |tx| {
        orch_store::write::kv_set(
            tx,
            PAUSE_KV_KEY,
            &serde_json::json!({"paused": true, "since": T0 - 5.0, "reason": "lease_lost"}),
            T0 - 5.0,
        )
    })
    .unwrap();
    let mut held = facts.clone();
    held.lease = LeaseState::Held;
    let snap = assert_same_bytes(&conn, &held, T0);
    assert!(snap.recovery.is_some_and(|r| r.cards_left > 0));
}

/// The schema 4 database of [`bulk_reads_encode_the_same_snapshot_as_per_goal_reads`], with
/// foreign keys off so a test can give a row a value of another type.
fn varied_db() -> (tempfile::TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
    orch_store::migrate_to(&mut conn, 3).unwrap();
    schema3_rows(&conn);
    orch_store::migrate(&mut conn).unwrap();
    schema4_rows(&mut conn);
    conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
    (dir, conn)
}

type Outcome = Result<Vec<u8>, String>;

/// The snapshot and the per-goal one, each as encoded bytes or its error, after `sql`, which
/// is then rolled back.
fn both_after(conn: &Connection, sql: &str) -> (Outcome, Outcome) {
    let facts = EngineFacts::new("run-same", T0 - 50.0);
    let outcome = |snap: Result<Snapshot, SnapshotError>| {
        snap.map(|s| serde_json::to_vec(&s).unwrap())
            .map_err(|e| format!("{e:?}"))
    };
    conn.execute_batch("SAVEPOINT change").unwrap();
    conn.execute_batch(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    let new = outcome(snapshot(conn, &facts, T0, &mut TodoVersions::new()));
    let old = outcome(reference_snapshot(
        conn,
        &facts,
        T0,
        &mut TodoVersions::new(),
    ));
    conn.execute_batch("ROLLBACK TO change; RELEASE change")
        .unwrap();
    (new, old)
}

#[test]
fn bulk_reads_never_fail_on_rows_the_per_goal_reads_never_decode() {
    let (_dir, conn) = varied_db();
    for (what, sql) in [
        (
            "a goal whose state does not parse",
            "UPDATE goals SET model_override_json = '{bad', phase = x'00' WHERE id = 'G9'",
        ),
        (
            "an M1 bundle older than its goal's latest",
            "UPDATE proof_bundles SET id = x'5031' WHERE id = 'PB1'",
        ),
        (
            "the M1 bundle of a goal whose state does not parse",
            "UPDATE proof_bundles SET id = x'5032' WHERE id = 'PB10'",
        ),
        (
            "an M1 bundle naming its goal by a blob",
            "UPDATE proof_bundles SET goal_id = x'4731', id = x'5033' WHERE id = 'PB2'",
        ),
        (
            "landings of goals past landing or unreadable",
            "UPDATE landings SET created_at = 'x', repo_id = x'00' \
             WHERE goal_id IN ('G10', 'G9')",
        ),
        (
            "a landing naming its goal by a blob",
            "UPDATE landings SET goal_id = x'4734', created_at = 'x' \
             WHERE goal_id = 'G4' AND state = 'reverted'",
        ),
        (
            "ledger rows of no listed goal's card",
            "UPDATE ledger SET role_tag = x'00' \
             WHERE attempt_id IN ('A303', 'A999') \
             OR (attempt_id IS NULL AND goal_id IS NOT 'G2'); \
             INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, role_tag) \
             VALUES (1.0, 'A8', 'o', 1.5, 0, x'00')",
        ),
        (
            "an attempt naming its card by a blob",
            "UPDATE attempts SET card_id = CAST(card_id AS BLOB) WHERE id = 'A1'",
        ),
        (
            "an attempt and its ledger rows both by a blob, and a ledger row by a blob only",
            "UPDATE attempts SET id = CAST(id AS BLOB) WHERE id = 'A10'; \
             UPDATE ledger SET attempt_id = CAST(attempt_id AS BLOB) \
             WHERE attempt_id IN ('A10', 'A3')",
        ),
    ] {
        let (new, old) = both_after(&conn, sql);
        assert!(old.is_ok(), "{what}: the per-goal path fails: {old:?}");
        assert!(new == old, "{what}: {:?}", new.map(String::from_utf8));
    }
}

#[test]
fn bulk_reads_fail_as_the_per_goal_reads_fail_on_rows_they_decode() {
    let (_dir, conn) = varied_db();
    for (what, sql) in [
        (
            "a listed goal's model override",
            "UPDATE goals SET model_override_json = '{bad' WHERE id = 'G2'",
        ),
        (
            "a listed goal's phase",
            "UPDATE goals SET phase = x'00' WHERE id = 'G1'",
        ),
        (
            "the id of a listed goal's latest M1 bundle",
            "UPDATE proof_bundles SET id = x'5031' WHERE id = 'PB12'",
        ),
        (
            "a landing of a goal in landing",
            "UPDATE landings SET created_at = 'x' WHERE goal_id = 'G5' AND state = 'failed'",
        ),
        (
            "a ledger sum that is not an integer",
            "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, role_tag) \
             VALUES (1.0, 'A1', 'o', 1.5, 0, 'verify')",
        ),
        (
            "a ledger role that is not text",
            "UPDATE ledger SET role_tag = x'00' WHERE attempt_id = 'A10'",
        ),
        (
            "a ledger sum past i64",
            "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, role_tag) \
             VALUES (1.0, 'A1', 'o', 9223372036854775807, 0, 'verify')",
        ),
        (
            "a shown card's update time",
            "UPDATE cards SET updated_at = 'x' WHERE id = 'C00101'",
        ),
        (
            "the state of a card not shown",
            "UPDATE cards SET state = x'00' WHERE id = 'C00017'",
        ),
        (
            "a shown card's spec",
            "UPDATE cards SET spec = '{bad' WHERE id = 'C00101'",
        ),
    ] {
        let (new, old) = both_after(&conn, sql);
        assert!(old.is_err(), "{what}: the per-goal path does not fail");
        assert_eq!(new, old, "{what}");
    }
}

/// The one way the bulk reads fail less: a card not shown is read for its head only, so
/// its spec and the rest of its row are never decoded.
#[test]
fn a_card_not_shown_is_not_decoded_past_its_head() {
    let (_dir, conn) = varied_db();
    let hidden: String = conn
        .query_row(
            "SELECT id FROM cards WHERE state = 'merged' AND goal_id != 'G9' \
             ORDER BY updated_at, rowid LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let (new, _) = both_after(&conn, "SELECT 1");
    let shown = serde_json::from_slice::<serde_json::Value>(&new.unwrap()).unwrap();
    assert!(
        shown["cards"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["card_id"] != hidden.as_str())
    );
    let (new, old) = both_after(
        &conn,
        &format!("UPDATE cards SET spec = '{{bad', lineage_id = x'00' WHERE id = '{hidden}'"),
    );
    assert!(old.unwrap_err().contains("BadJson"));
    assert_eq!(new, both_after(&conn, "SELECT 1").0);
}
