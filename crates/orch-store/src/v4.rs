//! DB schema 4 read and write queries (S5b 2-alpha α07, DESIGN.md §32.1).
//!
//! Covers all 20 columns added to existing tables (`goals`, `attempts`, `cards`, `ledger`,
//! `merges`), all 13 new tables (`v3_card_file_goals`, `repo_profiles`, `phase0_sessions`,
//! `blueprints`, `package_requests`, `feedbacks`, `landings`, `briefings`, `duration_stats`,
//! `personal_skills`, `quota_observations`, `proof_bundles`, `proof_artifacts`), and the
//! `kv` keys documented in `crates/orch-contract/changes/20261216-db-v4.md`.
//!
//! All write functions take a caller-owned `BEGIN IMMEDIATE` [`Transaction`] so state changes
//! and their events commit atomically. Rows are returned as plain store structs so
//! `orch-store` keeps no dependency on `orch-contract`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::Hash;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, ToSql, Transaction, params, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::StoreError;

/// Default playbook when `goals.playbook` is NULL on an upgraded schema 3 row.
pub const DEFAULT_PLAYBOOK: &str = "feature";
/// Retention window for `quota_observations` (14 days, in seconds).
pub const QUOTA_RETENTION_SECS: f64 = 14.0 * 86_400.0;
/// Maximum retained rows per `(stage, model_key, difficulty)` in `duration_stats`.
pub const DURATION_STATS_CAP: usize = 50;

/// `kv` key for the last `DoctorReport` (proposal 10).
pub const KV_DOCTOR_LAST_REPORT: &str = "doctor:last_report";
/// `kv` key for the last-seen timestamp for away/morning briefings (proposal 10).
pub const KV_UX_LAST_SEEN_AT: &str = "ux:last_seen_at";
/// `kv` key prefix for dismissed todo items (`todo:dismissed:<item_id>`, proposal 10).
pub const KV_TODO_DISMISSED_PREFIX: &str = "todo:dismissed:";

fn non_empty(value: &str, msg: &'static str) -> Result<(), StoreError> {
    if value.trim().is_empty() {
        return Err(StoreError::Invalid(msg));
    }
    Ok(())
}

fn to_json_text<T: Serialize>(value: &T) -> Result<String, StoreError> {
    serde_json::to_string(value).map_err(|_| StoreError::Invalid("value cannot serialize to JSON"))
}

fn from_json<T: serde::de::DeserializeOwned>(
    text: &str,
    table: &'static str,
    column: &'static str,
    id: &str,
) -> Result<T, StoreError> {
    serde_json::from_str(text).map_err(|_| StoreError::BadJson {
        table,
        column,
        id: id.to_string(),
    })
}

fn from_opt_json<T: serde::de::DeserializeOwned>(
    text: Option<String>,
    table: &'static str,
    column: &'static str,
    id: &str,
) -> Result<Option<T>, StoreError> {
    text.map(|t| from_json(&t, table, column, id)).transpose()
}

fn query_all<T>(
    conn: &Connection,
    sql: &str,
    args: &[&dyn ToSql],
    f: impl Fn(&Row<'_>) -> Result<T, StoreError>,
) -> Result<Vec<T>, StoreError> {
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query(params_from_iter(args.iter()))?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(f(row)?);
    }
    Ok(out)
}

fn query_one<T>(
    conn: &Connection,
    sql: &str,
    args: &[&dyn ToSql],
    f: impl Fn(&Row<'_>) -> Result<T, StoreError>,
) -> Result<Option<T>, StoreError> {
    Ok(query_all(conn, sql, args, f)?.into_iter().next())
}

// --------------------------------------------------------------------------- goals & v3_card_file

/// V4 columns added to `goals`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GoalV4Meta {
    pub goal_id: String,
    pub phase: String,
    pub approval_mode: Option<String>,
    pub metric_scoring: Option<String>,
    pub landing_target: Option<String>,
    pub form: Option<String>,
    pub model_override: Option<Value>,
    pub playbook: Option<String>,
}

impl GoalV4Meta {
    /// Effective playbook, treating NULL on upgraded rows as [`DEFAULT_PLAYBOOK`].
    #[must_use]
    pub fn effective_playbook(&self) -> &str {
        self.playbook.as_deref().unwrap_or(DEFAULT_PLAYBOOK)
    }
}

/// Insert a new goal on schema 4 with an explicit `phase` (proposal 14).
///
/// For an empty folder goal, insert its `repos` row first in the same transaction (proposal 7).
#[allow(clippy::too_many_arguments)]
pub fn insert_goal_v4(
    tx: &Transaction<'_>,
    id: &str,
    repo_id: &str,
    prompt: &str,
    state: &str,
    phase: &str,
    milestone: Option<&str>,
    allowed_effects: &[String],
    meta: &GoalV4Update<'_>,
    now: f64,
) -> Result<(), StoreError> {
    non_empty(id, "goal id must not be empty")?;
    non_empty(repo_id, "repo id must not be empty")?;
    non_empty(state, "goal state must not be empty")?;
    non_empty(phase, "goal phase must not be empty")?;
    let effects_json = to_json_text(&allowed_effects)?;
    let override_json = meta.model_override.map(to_json_text).transpose()?;
    tx.execute(
        "INSERT INTO goals ( \
            id, repo_id, prompt, state, milestone, allowed_effects, created_at, updated_at, \
            phase, approval_mode, metric_scoring, landing_target, form, model_override_json, \
            playbook \
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            id,
            repo_id,
            prompt,
            state,
            milestone,
            effects_json,
            now,
            now,
            phase,
            meta.approval_mode,
            meta.metric_scoring,
            meta.landing_target,
            meta.form,
            override_json,
            meta.playbook,
        ],
    )?;
    Ok(())
}

/// Optional V4 fields written onto a `goals` row.
#[derive(Clone, Debug, Default)]
pub struct GoalV4Update<'a> {
    pub approval_mode: Option<&'a str>,
    pub metric_scoring: Option<&'a str>,
    pub landing_target: Option<&'a str>,
    pub form: Option<&'a str>,
    pub model_override: Option<&'a Value>,
    pub playbook: Option<&'a str>,
}

/// Update `goals.phase` and `updated_at`.
pub fn set_goal_phase(
    tx: &Transaction<'_>,
    goal_id: &str,
    phase: &str,
    now: f64,
) -> Result<bool, StoreError> {
    non_empty(phase, "goal phase must not be empty")?;
    let n = tx.execute(
        "UPDATE goals SET phase = ?, updated_at = ? WHERE id = ?",
        params![phase, now, goal_id],
    )?;
    Ok(n > 0)
}

/// The models a person chose for the goal (`goal_set_models`), as they were stored.
pub fn goal_models(conn: &Connection, goal_id: &str) -> Result<Option<Value>, StoreError> {
    let sql = "SELECT model_override_json FROM goals WHERE id = ?";
    let stored: Option<Option<String>> = conn.query_row(sql, [goal_id], |r| r.get(0)).optional()?;
    from_opt_json(stored.flatten(), "goals", "model_override_json", goal_id)
}

/// Keep the models a person chose for the goal, instead of the ones chosen before.
pub fn set_goal_models(
    tx: &Transaction<'_>,
    goal_id: &str,
    models: &Value,
    now: f64,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE goals SET model_override_json = ?, updated_at = ? WHERE id = ?",
        params![to_json_text(models)?, now, goal_id],
    )?;
    Ok(())
}

/// The goals that a person lets one model write and judge (DESIGN.md §23.1): when and who.
/// Empty before schema 5.
pub fn single_judges(conn: &Connection) -> Result<HashMap<String, (f64, String)>, StoreError> {
    if crate::user_version(conn)? < 5 {
        return Ok(HashMap::new());
    }
    let mut stmt = conn.prepare(
        "SELECT id, single_judge_at, single_judge_by FROM goals WHERE single_judge_at IS NOT NULL",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Record that a person lets one model write and judge the goal. The first word stands.
pub fn accept_single_judge(
    tx: &Transaction<'_>,
    goal_id: &str,
    by: &str,
    now: f64,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE goals SET single_judge_at = ?2, single_judge_by = ?3, updated_at = ?2 \
         WHERE id = ?1 AND single_judge_at IS NULL",
        params![goal_id, now, by],
    )?;
    Ok(())
}

/// Let a finished goal go on (DESIGN.md §25.0): `active` and `running` again, without the unread
/// completion briefings of what it had made. The next one comes when it is done again. Any
/// other goal stays as it is.
pub fn reopen_goal(tx: &Transaction<'_>, goal_id: &str, now: f64) -> Result<(), StoreError> {
    let n = tx.execute(
        "UPDATE goals SET state = 'active', phase = 'running', updated_at = ? \
         WHERE id = ? AND (state = 'done' OR phase IN ('briefing', 'landed'))",
        params![now, goal_id],
    )?;
    if n > 0 {
        tx.execute(
            "UPDATE briefings SET read_at = ? \
             WHERE goal_id = ? AND scope = 'goal_done' AND read_at IS NULL",
            params![now, goal_id],
        )?;
    }
    Ok(())
}

/// Update the V4 choice columns on a `goals` row.
pub fn update_goal_v4_meta(
    tx: &Transaction<'_>,
    goal_id: &str,
    meta: &GoalV4Update<'_>,
    now: f64,
) -> Result<bool, StoreError> {
    let override_json = meta.model_override.map(to_json_text).transpose()?;
    let n = tx.execute(
        "UPDATE goals SET \
            approval_mode = ?, metric_scoring = ?, landing_target = ?, form = ?, \
            model_override_json = ?, playbook = ?, updated_at = ? \
         WHERE id = ?",
        params![
            meta.approval_mode,
            meta.metric_scoring,
            meta.landing_target,
            meta.form,
            override_json,
            meta.playbook,
            now,
            goal_id,
        ],
    )?;
    Ok(n > 0)
}

fn goal_v4_meta(row: &Row<'_>) -> Result<GoalV4Meta, StoreError> {
    let id: String = row.get("id")?;
    let override_raw: Option<String> = row.get("model_override_json")?;
    Ok(GoalV4Meta {
        model_override: from_opt_json(override_raw, "goals", "model_override_json", &id)?,
        phase: row.get("phase")?,
        approval_mode: row.get("approval_mode")?,
        metric_scoring: row.get("metric_scoring")?,
        landing_target: row.get("landing_target")?,
        form: row.get("form")?,
        playbook: row.get("playbook")?,
        goal_id: id,
    })
}

/// Read the V4 columns of one `goals` row.
pub fn get_goal_v4_meta(
    conn: &Connection,
    goal_id: &str,
) -> Result<Option<GoalV4Meta>, StoreError> {
    query_one(
        conn,
        "SELECT id, phase, approval_mode, metric_scoring, landing_target, form, \
                model_override_json, playbook \
         FROM goals WHERE id = ?",
        &[&goal_id],
        goal_v4_meta,
    )
}

/// [`get_goal_v4_meta`] of every goal `wanted` takes, in insertion order, in one query. The
/// row of a goal it does not take is not decoded, so it cannot fail the read; the row of one
/// it takes fails as [`get_goal_v4_meta`] fails.
pub fn list_goal_v4_meta(
    conn: &Connection,
    wanted: impl Fn(&str) -> bool,
) -> Result<Vec<GoalV4Meta>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT id, phase, approval_mode, metric_scoring, landing_target, form, \
                model_override_json, playbook \
         FROM goals ORDER BY rowid",
    )?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        // `WHERE id = ?` with a text id matches only a text id.
        if text_str(row.get_ref(0)?).is_some_and(&wanted) {
            out.push(goal_v4_meta(row)?);
        }
    }
    Ok(out)
}

/// A value read as SQL compares it with a text argument: text that is valid UTF-8, or no
/// match.
fn text_str(value: ValueRef<'_>) -> Option<&str> {
    match value {
        ValueRef::Text(t) => std::str::from_utf8(t).ok(),
        _ => None,
    }
}

/// Whether `goal_id` is a legacy schema 3 `needs_cards` goal waiting on a card file.
pub fn is_v3_card_file_goal(conn: &Connection, goal_id: &str) -> Result<bool, StoreError> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM v3_card_file_goals WHERE goal_id = ?",
            [goal_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(exists.is_some())
}

/// List all goal ids in `v3_card_file_goals` in deterministic order.
pub fn list_v3_card_file_goals(conn: &Connection) -> Result<Vec<String>, StoreError> {
    query_all(
        conn,
        "SELECT goal_id FROM v3_card_file_goals ORDER BY goal_id",
        &[],
        |r| Ok(r.get("goal_id")?),
    )
}

/// Accept cards for a legacy schema 3 card-file goal: update `goals.state` and `goals.phase`
/// and delete its `v3_card_file_goals` row in one transaction (proposal 15).
pub fn accept_v3_card_file_goal(
    tx: &Transaction<'_>,
    goal_id: &str,
    new_state: &str,
    new_phase: &str,
    now: f64,
) -> Result<(), StoreError> {
    non_empty(new_state, "goal state must not be empty")?;
    non_empty(new_phase, "goal phase must not be empty")?;
    let removed = tx.execute(
        "DELETE FROM v3_card_file_goals WHERE goal_id = ?",
        [goal_id],
    )?;
    if removed == 0 {
        return Err(StoreError::Invalid("goal is not in v3_card_file_goals"));
    }
    tx.execute(
        "UPDATE goals SET state = ?, phase = ?, updated_at = ? WHERE id = ?",
        params![new_state, new_phase, now, goal_id],
    )?;
    Ok(())
}

/// Check the schema 4 invariant (proposal 15): a goal in phase `'intake'` must have either a
/// `phase0_sessions` row or a `v3_card_file_goals` row.
pub fn validate_intake_goal(conn: &Connection, goal_id: &str) -> Result<(), StoreError> {
    let phase: Option<String> = conn
        .query_row("SELECT phase FROM goals WHERE id = ?", [goal_id], |r| {
            r.get(0)
        })
        .optional()?;
    if phase.as_deref() != Some("intake") {
        return Ok(());
    }
    let has_session: bool = conn
        .query_row(
            "SELECT 1 FROM phase0_sessions WHERE goal_id = ?",
            [goal_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if has_session || is_v3_card_file_goal(conn, goal_id)? {
        return Ok(());
    }
    Err(StoreError::Invalid(
        "intake goal has neither a phase0_sessions row nor a v3_card_file_goals row",
    ))
}

// ------------------------------------------------------------------------- attempts, cards, ledger

/// V4 columns added to `attempts`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AttemptV4Fields {
    pub attempt_id: String,
    pub reported_model: Option<String>,
    pub skills_used: Vec<String>,
    pub mode: String,
    pub one_way: Option<Value>,
    pub premise: Option<Value>,
}

/// Update the V4 columns of an `attempts` row.
pub fn set_attempt_v4_fields(
    tx: &Transaction<'_>,
    attempt_id: &str,
    reported_model: Option<&str>,
    skills_used: &[String],
    mode: &str,
    one_way: Option<&Value>,
    premise: Option<&Value>,
) -> Result<bool, StoreError> {
    non_empty(mode, "attempt mode must not be empty")?;
    let skills_json = to_json_text(&skills_used)?;
    let one_way_json = one_way.map(to_json_text).transpose()?;
    let premise_json = premise.map(to_json_text).transpose()?;
    let n = tx.execute(
        "UPDATE attempts SET \
            reported_model = ?, skills_used = ?, mode = ?, one_way_json = ?, premise_json = ? \
         WHERE id = ?",
        params![
            reported_model,
            skills_json,
            mode,
            one_way_json,
            premise_json,
            attempt_id,
        ],
    )?;
    Ok(n > 0)
}

/// What the attempt is there for: `normal`, `premise_review` or `arena`.
pub fn set_attempt_mode(
    tx: &Transaction<'_>,
    attempt_id: &str,
    mode: &str,
) -> Result<bool, StoreError> {
    non_empty(mode, "attempt mode must not be empty")?;
    let n = tx.execute(
        "UPDATE attempts SET mode = ? WHERE id = ?",
        params![mode, attempt_id],
    )?;
    Ok(n > 0)
}

/// Record the report of a premise review (DESIGN.md §27.4 `PremiseReport`).
pub fn set_attempt_premise(
    tx: &Transaction<'_>,
    attempt_id: &str,
    premise: &Value,
) -> Result<bool, StoreError> {
    let n = tx.execute(
        "UPDATE attempts SET premise_json = ? WHERE id = ?",
        params![to_json_text(premise)?, attempt_id],
    )?;
    Ok(n > 0)
}

/// Record `attempts.reported_model` when the CLI reports its model id at start (proposal 14).
pub fn set_attempt_reported_model(
    tx: &Transaction<'_>,
    attempt_id: &str,
    reported_model: &str,
) -> Result<bool, StoreError> {
    non_empty(reported_model, "reported_model must not be empty")?;
    let n = tx.execute(
        "UPDATE attempts SET reported_model = ? WHERE id = ?",
        params![reported_model, attempt_id],
    )?;
    Ok(n > 0)
}

/// Record the personal skills an attempt was started with, each as its name and sha256 (§24.4).
///
/// # Errors
/// A database failure.
pub fn set_attempt_skills(
    tx: &Transaction<'_>,
    attempt_id: &str,
    skills: &[String],
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE attempts SET skills_used = ? WHERE id = ?",
        params![to_json_text(&skills)?, attempt_id],
    )?;
    Ok(())
}

/// Record what of an attempt's change is hard to undo: a list of `OneWayFlag` (§25.5).
///
/// # Errors
/// A database failure.
pub fn set_attempt_one_way(
    tx: &Transaction<'_>,
    attempt_id: &str,
    one_way: &Value,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE attempts SET one_way_json = ? WHERE id = ?",
        params![to_json_text(one_way)?, attempt_id],
    )?;
    Ok(())
}

/// The last attempt of a card that has a result, with its `one_way_json`: the change the card
/// has now.
///
/// # Errors
/// A database failure or a column that is not JSON.
pub fn last_one_way(
    conn: &Connection,
    card_id: &str,
) -> Result<Option<(String, Option<Value>)>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, one_way_json FROM attempts \
         WHERE card_id = ? AND outcome = 'succeeded' AND result_tree != '' \
         ORDER BY started_at DESC, rowid DESC LIMIT 1",
    )?;
    let mut rows = stmt.query([card_id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let id: String = row.get(0)?;
    let flags = from_opt_json(row.get(1)?, "attempts", "one_way_json", &id)?;
    Ok(Some((id, flags)))
}

/// Read the V4 columns of an `attempts` row.
pub fn get_attempt_v4_fields(
    conn: &Connection,
    attempt_id: &str,
) -> Result<Option<AttemptV4Fields>, StoreError> {
    query_one(
        conn,
        "SELECT id, reported_model, skills_used, mode, one_way_json, premise_json \
         FROM attempts WHERE id = ?",
        &[&attempt_id],
        |row| {
            let id: String = row.get("id")?;
            let skills_raw: String = row.get("skills_used")?;
            let one_way_raw: Option<String> = row.get("one_way_json")?;
            let premise_raw: Option<String> = row.get("premise_json")?;
            Ok(AttemptV4Fields {
                skills_used: from_json(&skills_raw, "attempts", "skills_used", &id)?,
                one_way: from_opt_json(one_way_raw, "attempts", "one_way_json", &id)?,
                premise: from_opt_json(premise_raw, "attempts", "premise_json", &id)?,
                reported_model: row.get("reported_model")?,
                mode: row.get("mode")?,
                attempt_id: id,
            })
        },
    )
}

/// V4 columns added to `cards`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardV4Fields {
    pub card_id: String,
    pub difficulty: Option<String>,
    pub milestone: Option<String>,
    pub zone_id: Option<String>,
    pub playbook: Option<String>,
    pub arena: bool,
    pub pinned_offering: Option<String>,
}

/// Update V4 planning fields on a `cards` row.
#[allow(clippy::too_many_arguments)]
pub fn set_card_v4_fields(
    tx: &Transaction<'_>,
    card_id: &str,
    difficulty: Option<&str>,
    milestone: Option<&str>,
    zone_id: Option<&str>,
    playbook: Option<&str>,
    arena: bool,
    pinned_offering: Option<&str>,
    now: f64,
) -> Result<bool, StoreError> {
    let n = tx.execute(
        "UPDATE cards SET \
            difficulty = ?, milestone = ?, zone_id = ?, playbook = ?, arena = ?, \
            pinned_offering = ?, updated_at = ? \
         WHERE id = ?",
        params![
            difficulty,
            milestone,
            zone_id,
            playbook,
            i64::from(arena),
            pinned_offering,
            now,
            card_id,
        ],
    )?;
    Ok(n > 0)
}

/// Set or clear `cards.pinned_offering` (`card_set_model`, proposal 3).
pub fn set_card_pinned_offering(
    tx: &Transaction<'_>,
    card_id: &str,
    offering_id: Option<&str>,
    now: f64,
) -> Result<bool, StoreError> {
    if let Some(o) = offering_id {
        non_empty(o, "pinned_offering must not be empty")?;
    }
    let n = tx.execute(
        "UPDATE cards SET pinned_offering = ?, updated_at = ? WHERE id = ?",
        params![offering_id, now, card_id],
    )?;
    Ok(n > 0)
}

/// Read the V4 columns of a `cards` row.
pub fn get_card_v4_fields(
    conn: &Connection,
    card_id: &str,
) -> Result<Option<CardV4Fields>, StoreError> {
    query_one(
        conn,
        "SELECT id, difficulty, milestone, zone_id, playbook, arena, pinned_offering \
         FROM cards WHERE id = ?",
        &[&card_id],
        |row| {
            let arena: i64 = row.get("arena")?;
            Ok(CardV4Fields {
                card_id: row.get("id")?,
                difficulty: row.get("difficulty")?,
                milestone: row.get("milestone")?,
                zone_id: row.get("zone_id")?,
                playbook: row.get("playbook")?,
                arena: arena != 0,
                pinned_offering: row.get("pinned_offering")?,
            })
        },
    )
}

/// Tag a `ledger` row with its `role_tag` (used for `VerifyShare`).
pub fn set_ledger_role_tag(
    tx: &Transaction<'_>,
    ledger_id: i64,
    role_tag: Option<&str>,
) -> Result<bool, StoreError> {
    if let Some(tag) = role_tag {
        non_empty(tag, "role_tag must not be empty")?;
    }
    let n = tx.execute(
        "UPDATE ledger SET role_tag = ? WHERE id = ?",
        params![role_tag, ledger_id],
    )?;
    Ok(n > 0)
}

/// Set the goal of a ledger row that has no attempt, such as a planning call. Returns `false`
/// if the row does not exist.
pub fn set_ledger_goal(
    tx: &Transaction<'_>,
    ledger_id: i64,
    goal_id: &str,
) -> Result<bool, StoreError> {
    let n = tx.execute(
        "UPDATE ledger SET goal_id = ? WHERE id = ?",
        params![goal_id, ledger_id],
    )?;
    Ok(n > 0)
}

/// Sum `(tokens_in + tokens_out)` grouped by `ledger.role_tag` for a goal: its attempts, and
/// the calls without an attempt that name it ([`set_ledger_goal`]).
pub fn ledger_tokens_by_role(
    conn: &Connection,
    goal_id: &str,
) -> Result<BTreeMap<Option<String>, i64>, StoreError> {
    let own = if crate::user_version(conn)? < 5 {
        ""
    } else {
        "UNION ALL \
         SELECT role_tag, tokens_in + tokens_out FROM ledger \
         WHERE goal_id = ?1 AND attempt_id IS NULL"
    };
    let rows = query_all(
        conn,
        &format!(
            "SELECT role_tag, SUM(tokens) AS total FROM ( \
                 SELECT l.role_tag, l.tokens_in + l.tokens_out AS tokens \
                 FROM ledger l \
                 JOIN attempts a ON a.id = l.attempt_id \
                 JOIN cards c ON c.id = a.card_id \
                 WHERE c.goal_id = ?1 {own}) \
             GROUP BY role_tag"
        ),
        &[&goal_id],
        |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?)),
    )?;
    Ok(rows.into_iter().collect())
}

/// [`ledger_tokens_by_role`] for many groups at once: `(tokens_in + tokens_out)` summed by
/// `ledger.role_tag` over the attempts of the cards `group_of_card` puts in each group and the
/// calls without an attempt of the goals `group_of_goal` puts there. A card or goal in no
/// group, and an attempt or ledger row that names nothing known, counts nowhere; a group with
/// no ledger row is left out.
///
/// Two table scans and a lookup in memory per row, in place of the per-goal join, which
/// looks up an attempt and a card for every ledger row of every goal. Only the ledger rows
/// of a group are decoded, and one fails as it fails [`ledger_tokens_by_role`] of
/// that group: a `role_tag` that is not text, a sum that is not an integer, or one past
/// `i64`, with that query's own error.
///
/// # Errors
/// A database failure, or a ledger row of a group as above.
pub fn ledger_tokens_by_group_and_role<K: Clone + Eq + Hash>(
    conn: &Connection,
    group_of_card: impl Fn(&str) -> Option<K>,
    group_of_goal: impl Fn(&str) -> Option<K>,
) -> Result<HashMap<K, BTreeMap<Option<String>, i64>>, StoreError> {
    // A group's roles are few: a list searched in order, made a map once all rows are in.
    type RoleSums = Vec<(Option<String>, i64)>;
    // Each attempt points at its group's slot, so a ledger row costs one lookup.
    let mut slots: Vec<(K, RoleSums)> = Vec::new();
    let mut slot_of_group: HashMap<K, usize> = HashMap::new();
    let mut slot_of = |slots: &mut Vec<(K, RoleSums)>, group: K| {
        *slot_of_group.entry(group).or_insert_with_key(|group| {
            slots.push((group.clone(), Vec::new()));
            slots.len() - 1
        })
    };
    // `l.attempt_id = a.id` compares two text columns as stored: text matches text with the
    // same bytes, and a blob a blob.
    let mut text_attempts: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut blob_attempts: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut stmt = conn.prepare("SELECT id, card_id FROM attempts")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        // Card ids are text: `c.id = a.card_id` matches only text with the same bytes.
        let Some(group) = text_str(row.get_ref(1)?).and_then(&group_of_card) else {
            continue;
        };
        let attempts = match row.get_ref(0)? {
            ValueRef::Text(_) => &mut text_attempts,
            ValueRef::Blob(_) => &mut blob_attempts,
            _ => continue,
        };
        let slot = slot_of(&mut slots, group);
        if let ValueRef::Text(id) | ValueRef::Blob(id) = row.get_ref(0)? {
            attempts.insert(id.to_vec(), slot);
        }
    }
    // Column names and order as the per-goal query's, so a row fails with its error.
    let goal = if crate::user_version(conn)? < 5 {
        "NULL"
    } else {
        "goal_id"
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT role_tag, tokens_in + tokens_out AS total, attempt_id, {goal} FROM ledger"
    ))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let slot = match row.get_ref(2)? {
            ValueRef::Text(a) => text_attempts.get(a).copied(),
            ValueRef::Blob(a) => blob_attempts.get(a).copied(),
            ValueRef::Null => text_str(row.get_ref(3)?)
                .and_then(&group_of_goal)
                .map(|group| slot_of(&mut slots, group)),
            _ => None,
        };
        let Some(slot) = slot else {
            continue;
        };
        // That query reads its group's `role_tag` as text or NULL; a value that read refuses
        // is read again by it, for its error.
        let owned: Option<String>;
        let role = match row.get_ref(0)?.as_str_or_null() {
            Ok(role) => role,
            Err(_) => {
                owned = row.get(0)?;
                owned.as_deref()
            }
        };
        // Its integer read of `SUM`: a REAL row makes the sum REAL, which that read refuses
        // with this same error. Both token columns are NOT NULL.
        let tokens: i64 = match row.get_ref(1)? {
            ValueRef::Integer(n) => n,
            _ => row.get(1)?,
        };
        let roles = &mut slots[slot].1;
        let sum = match roles.iter_mut().find(|(r, _)| r.as_deref() == role) {
            Some((_, sum)) => sum,
            None => {
                roles.push((role.map(str::to_owned), 0));
                &mut roles.last_mut().expect("just pushed").1
            }
        };
        // `SUM` past `i64` is SQLite's own error.
        *sum = sum.checked_add(tokens).ok_or_else(|| {
            StoreError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
                Some("integer overflow".to_owned()),
            ))
        })?;
    }
    Ok(slots
        .into_iter()
        .filter(|(_, roles)| !roles.is_empty())
        .map(|(group, roles)| (group, roles.into_iter().collect()))
        .collect())
}

// ------------------------------------------------------------------------------- merges.revert_of

/// SQL for a `merges` row (alias `m`) that lacks a complete landed-commit SHA pair: a DN-35
/// `close_in_main` row settles as `merged` without passing `committing` (both SHAs `NULL`),
/// and synthetic/partial rows missing either SHA likewise cannot be safely undone. Undo listing
/// and revert insertion both require both `candidate_sha` and `expected_old_sha` to be present.
const CLOSED_WITHOUT_COMMIT: &str = "(m.candidate_sha IS NULL OR m.expected_old_sha IS NULL)";

/// A revert merge row to insert into `merges`.
#[derive(Clone, Debug)]
pub struct NewRevertMerge<'a> {
    pub id: &'a str,
    pub repo_id: &'a str,
    pub goal_id: &'a str,
    pub card_id: &'a str,
    pub revert_of: &'a str,
    pub status: &'a str,
    pub now: f64,
}

/// Insert a revert merge row into `merges` with proposal 16 checks:
/// - `revert_of` must exist and have `status = 'merged'`
/// - `repo_id`, `goal_id`, and `card_id` must match the undone merge
/// - `revert_of` must have landed a commit of its own (not a DN-35 close, see
///   [`CLOSED_WITHOUT_COMMIT`])
/// - no other revert of `revert_of` may still be open (`status IN ('queued', 'committing')`).
pub fn insert_revert_merge(
    tx: &Transaction<'_>,
    revert: &NewRevertMerge<'_>,
) -> Result<(), StoreError> {
    non_empty(revert.id, "merge id must not be empty")?;
    non_empty(revert.revert_of, "revert_of must not be empty")?;
    non_empty(revert.status, "merge status must not be empty")?;

    let target: Option<(String, String, String, String, bool)> = tx
        .query_row(
            &format!(
                "SELECT m.repo_id, c.goal_id, m.card_id, m.status, {CLOSED_WITHOUT_COMMIT} \
                 FROM merges m \
                 JOIN cards c ON c.id = m.card_id \
                 WHERE m.id = ?"
            ),
            [revert.revert_of],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((t_repo, t_goal, t_card, t_status, t_no_commit)) = target else {
        return Err(StoreError::Invalid("revert_of names no existing merge"));
    };
    if t_status != "merged" {
        return Err(StoreError::Invalid("revert_of merge has not landed"));
    }
    if t_no_commit {
        return Err(StoreError::Invalid(
            "revert_of merge closed without a commit of its own",
        ));
    }
    if t_repo != revert.repo_id || t_goal != revert.goal_id || t_card != revert.card_id {
        return Err(StoreError::Invalid(
            "revert merge must share repo, goal and card with revert_of",
        ));
    }
    let open_other: Option<String> = tx
        .query_row(
            "SELECT id FROM merges \
             WHERE revert_of = ? AND status IN ('queued', 'committing') \
             LIMIT 1",
            [revert.revert_of],
            |r| r.get(0),
        )
        .optional()?;
    if open_other.is_some() {
        return Err(StoreError::Invalid(
            "another revert of this merge is still open",
        ));
    }

    tx.execute(
        "INSERT INTO merges ( \
            id, repo_id, card_id, status, enqueued_at, updated_at, revert_of \
         ) VALUES (?, ?, ?, ?, ?, ?, ?)",
        params![
            revert.id,
            revert.repo_id,
            revert.card_id,
            revert.status,
            revert.now,
            revert.now,
            revert.revert_of,
        ],
    )?;
    Ok(())
}

/// Count landed `build` merges for a goal, leaving revert rows (`revert_of IS NOT NULL`),
/// non-`build` cards, and rows closed without a commit of their own ([`CLOSED_WITHOUT_COMMIT`])
/// out (proposal 16).
pub fn count_build_merges(conn: &Connection, goal_id: &str) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        &format!(
            "SELECT COUNT(*) \
             FROM merges m \
             JOIN cards c ON c.id = m.card_id \
             WHERE c.goal_id = ? AND c.kind = 'build' \
               AND m.status = 'merged' AND m.revert_of IS NULL \
               AND NOT {CLOSED_WITHOUT_COMMIT}"
        ),
        [goal_id],
        |r| r.get(0),
    )?)
}

/// Landed ordinary merge ids of a goal from the last merge backwards, for deterministic undo
/// order across restarts (proposal 16). Order is by `merged_at`, the time each merge landed,
/// not by when it was queued; rows that landed at the same time keep the later-inserted row
/// first. Rows closed without a commit of their own ([`CLOSED_WITHOUT_COMMIT`]) are left out.
pub fn list_landed_merges_for_undo(
    conn: &Connection,
    goal_id: &str,
) -> Result<Vec<String>, StoreError> {
    query_all(
        conn,
        &format!(
            "SELECT m.id \
             FROM merges m \
             JOIN cards c ON c.id = m.card_id \
             WHERE c.goal_id = ? AND m.status = 'merged' AND m.revert_of IS NULL \
               AND NOT {CLOSED_WITHOUT_COMMIT} \
             ORDER BY m.merged_at DESC, m.rowid DESC"
        ),
        &[&goal_id],
        |r| Ok(r.get("id")?),
    )
}

// --------------------------------------------------------------------------------- repo_profiles

/// One confirmed `repo_profiles` row (§27.10).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RepoProfileRow {
    pub repo_id: String,
    pub profile_version: i64,
    pub source_kind: String,
    pub default_branch: String,
    pub remote: Option<Value>,
    pub form: String,
    pub languages: Vec<String>,
    pub manifests: Vec<String>,
    pub verification: Value,
    pub env: Value,
    pub guardrail_tools: Vec<Value>,
    pub guardrail_gaps: Vec<Value>,
    pub protected_extra: Vec<String>,
    pub landing_default: String,
    pub hash: String,
    pub confirmed_at: f64,
}

/// Insert or replace the confirmed `repo_profiles` row for a repository.
pub fn upsert_repo_profile(tx: &Transaction<'_>, row: &RepoProfileRow) -> Result<(), StoreError> {
    non_empty(&row.repo_id, "repo_id must not be empty")?;
    non_empty(&row.source_kind, "source_kind must not be empty")?;
    non_empty(&row.default_branch, "default_branch must not be empty")?;
    non_empty(&row.form, "form must not be empty")?;
    non_empty(&row.landing_default, "landing_default must not be empty")?;
    non_empty(&row.hash, "hash must not be empty")?;
    let remote_json = row.remote.as_ref().map(to_json_text).transpose()?;
    tx.execute(
        "INSERT INTO repo_profiles ( \
            repo_id, profile_version, source_kind, default_branch, remote_json, form, \
            languages_json, manifests_json, verification_json, env_json, \
            guardrail_tools_json, guardrail_gaps_json, protected_extra, landing_default, \
            hash, confirmed_at \
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(repo_id) DO UPDATE SET \
            profile_version = excluded.profile_version, \
            source_kind = excluded.source_kind, \
            default_branch = excluded.default_branch, \
            remote_json = excluded.remote_json, \
            form = excluded.form, \
            languages_json = excluded.languages_json, \
            manifests_json = excluded.manifests_json, \
            verification_json = excluded.verification_json, \
            env_json = excluded.env_json, \
            guardrail_tools_json = excluded.guardrail_tools_json, \
            guardrail_gaps_json = excluded.guardrail_gaps_json, \
            protected_extra = excluded.protected_extra, \
            landing_default = excluded.landing_default, \
            hash = excluded.hash, \
            confirmed_at = excluded.confirmed_at",
        params![
            row.repo_id,
            row.profile_version,
            row.source_kind,
            row.default_branch,
            remote_json,
            row.form,
            to_json_text(&row.languages)?,
            to_json_text(&row.manifests)?,
            to_json_text(&row.verification)?,
            to_json_text(&row.env)?,
            to_json_text(&row.guardrail_tools)?,
            to_json_text(&row.guardrail_gaps)?,
            to_json_text(&row.protected_extra)?,
            row.landing_default,
            row.hash,
            row.confirmed_at,
        ],
    )?;
    Ok(())
}

/// Read the `repo_profiles` row of `repo_id`.
pub fn get_repo_profile(
    conn: &Connection,
    repo_id: &str,
) -> Result<Option<RepoProfileRow>, StoreError> {
    query_one(
        conn,
        "SELECT * FROM repo_profiles WHERE repo_id = ?",
        &[&repo_id],
        |row| {
            let id: String = row.get("repo_id")?;
            let remote_raw: Option<String> = row.get("remote_json")?;
            let languages_raw: String = row.get("languages_json")?;
            let manifests_raw: String = row.get("manifests_json")?;
            let verification_raw: String = row.get("verification_json")?;
            let env_raw: String = row.get("env_json")?;
            let tools_raw: String = row.get("guardrail_tools_json")?;
            let gaps_raw: String = row.get("guardrail_gaps_json")?;
            let extra_raw: String = row.get("protected_extra")?;
            Ok(RepoProfileRow {
                profile_version: row.get("profile_version")?,
                source_kind: row.get("source_kind")?,
                default_branch: row.get("default_branch")?,
                remote: from_opt_json(remote_raw, "repo_profiles", "remote_json", &id)?,
                form: row.get("form")?,
                languages: from_json(&languages_raw, "repo_profiles", "languages_json", &id)?,
                manifests: from_json(&manifests_raw, "repo_profiles", "manifests_json", &id)?,
                verification: from_json(
                    &verification_raw,
                    "repo_profiles",
                    "verification_json",
                    &id,
                )?,
                env: from_json(&env_raw, "repo_profiles", "env_json", &id)?,
                guardrail_tools: from_json(
                    &tools_raw,
                    "repo_profiles",
                    "guardrail_tools_json",
                    &id,
                )?,
                guardrail_gaps: from_json(&gaps_raw, "repo_profiles", "guardrail_gaps_json", &id)?,
                protected_extra: from_json(&extra_raw, "repo_profiles", "protected_extra", &id)?,
                landing_default: row.get("landing_default")?,
                hash: row.get("hash")?,
                confirmed_at: row.get("confirmed_at")?,
                repo_id: id,
            })
        },
    )
}

// ------------------------------------------------------------------------------- phase0_sessions

/// One `phase0_sessions` row (§27.7).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Phase0SessionRow {
    pub goal_id: String,
    pub questions: Vec<Value>,
    pub attachments: Vec<Value>,
    pub folder: Value,
    pub prepare: Option<Value>,
    pub plan: Option<Value>,
    /// Map from plan card `slug` to pinned offering id (proposal 3).
    pub pins: BTreeMap<String, String>,
    pub failure: Option<Value>,
    pub countdown_purpose: Option<String>,
    pub countdown_deadline: Option<f64>,
    pub updated_at: f64,
}

/// Insert or replace a `phase0_sessions` row.
pub fn upsert_phase0_session(
    tx: &Transaction<'_>,
    row: &Phase0SessionRow,
) -> Result<(), StoreError> {
    non_empty(&row.goal_id, "goal_id must not be empty")?;
    let prepare_json = row.prepare.as_ref().map(to_json_text).transpose()?;
    let plan_json = row.plan.as_ref().map(to_json_text).transpose()?;
    let failure_json = row.failure.as_ref().map(to_json_text).transpose()?;
    tx.execute(
        "INSERT INTO phase0_sessions ( \
            goal_id, questions_json, attachments_json, folder_json, prepare_json, \
            plan_json, pins_json, failure_json, countdown_purpose, countdown_deadline, updated_at \
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(goal_id) DO UPDATE SET \
            questions_json = excluded.questions_json, \
            attachments_json = excluded.attachments_json, \
            folder_json = excluded.folder_json, \
            prepare_json = excluded.prepare_json, \
            plan_json = excluded.plan_json, \
            pins_json = excluded.pins_json, \
            failure_json = excluded.failure_json, \
            countdown_purpose = excluded.countdown_purpose, \
            countdown_deadline = excluded.countdown_deadline, \
            updated_at = excluded.updated_at",
        params![
            row.goal_id,
            to_json_text(&row.questions)?,
            to_json_text(&row.attachments)?,
            to_json_text(&row.folder)?,
            prepare_json,
            plan_json,
            to_json_text(&row.pins)?,
            failure_json,
            row.countdown_purpose,
            row.countdown_deadline,
            row.updated_at,
        ],
    )?;
    Ok(())
}

/// Read the `phase0_sessions` row of `goal_id`.
pub fn get_phase0_session(
    conn: &Connection,
    goal_id: &str,
) -> Result<Option<Phase0SessionRow>, StoreError> {
    query_one(
        conn,
        "SELECT * FROM phase0_sessions WHERE goal_id = ?",
        &[&goal_id],
        |row| {
            let id: String = row.get("goal_id")?;
            let q_raw: String = row.get("questions_json")?;
            let a_raw: String = row.get("attachments_json")?;
            let f_raw: String = row.get("folder_json")?;
            let prep_raw: Option<String> = row.get("prepare_json")?;
            let plan_raw: Option<String> = row.get("plan_json")?;
            let pins_raw: String = row.get("pins_json")?;
            let fail_raw: Option<String> = row.get("failure_json")?;
            Ok(Phase0SessionRow {
                questions: from_json(&q_raw, "phase0_sessions", "questions_json", &id)?,
                attachments: from_json(&a_raw, "phase0_sessions", "attachments_json", &id)?,
                folder: from_json(&f_raw, "phase0_sessions", "folder_json", &id)?,
                prepare: from_opt_json(prep_raw, "phase0_sessions", "prepare_json", &id)?,
                plan: from_opt_json(plan_raw, "phase0_sessions", "plan_json", &id)?,
                pins: from_json(&pins_raw, "phase0_sessions", "pins_json", &id)?,
                failure: from_opt_json(fail_raw, "phase0_sessions", "failure_json", &id)?,
                countdown_purpose: row.get("countdown_purpose")?,
                countdown_deadline: row.get("countdown_deadline")?,
                updated_at: row.get("updated_at")?,
                goal_id: id,
            })
        },
    )
}

/// Set or clear a preview pin (`slug -> offering_id`) in `phase0_sessions.pins_json` (proposal 3).
pub fn set_phase0_pin(
    tx: &Transaction<'_>,
    goal_id: &str,
    slug: &str,
    offering_id: Option<&str>,
    now: f64,
) -> Result<(), StoreError> {
    non_empty(slug, "plan card slug must not be empty")?;
    let Some(mut session) = get_phase0_session(tx, goal_id)? else {
        return Err(StoreError::Invalid("phase0 session not found"));
    };
    match offering_id {
        Some(o) => {
            non_empty(o, "pinned offering must not be empty")?;
            session.pins.insert(slug.to_string(), o.to_string());
        }
        None => {
            session.pins.remove(slug);
        }
    }
    tx.execute(
        "UPDATE phase0_sessions SET pins_json = ?, updated_at = ? WHERE goal_id = ?",
        params![to_json_text(&session.pins)?, now, goal_id],
    )?;
    Ok(())
}

/// Drop slugs removed by a replan from `phase0_sessions.pins_json` (proposal 3).
pub fn prune_phase0_pins_for_replan(
    tx: &Transaction<'_>,
    goal_id: &str,
    kept_slugs: &[&str],
    now: f64,
) -> Result<(), StoreError> {
    let Some(mut session) = get_phase0_session(tx, goal_id)? else {
        return Err(StoreError::Invalid("phase0 session not found"));
    };
    let keep: BTreeSet<&str> = kept_slugs.iter().copied().collect();
    session.pins.retain(|k, _| keep.contains(k.as_str()));
    tx.execute(
        "UPDATE phase0_sessions SET pins_json = ?, updated_at = ? WHERE goal_id = ?",
        params![to_json_text(&session.pins)?, now, goal_id],
    )?;
    Ok(())
}

/// Copy preview pins from `phase0_sessions.pins_json` into `cards.pinned_offering` by matching
/// `(goal_id, slug)` and empty `pins_json` in the caller's transaction (proposal 3).
/// Returns the number of cards pinned.
///
/// Every pin must name a card of the goal. A replan drops pins through
/// [`prune_phase0_pins_for_replan`]; a pin with no card here is refused before anything is
/// written, so it is neither lost nor confused with that explicit cleanup.
pub fn promote_phase0_pins_to_cards(
    tx: &Transaction<'_>,
    goal_id: &str,
    now: f64,
) -> Result<usize, StoreError> {
    let Some(session) = get_phase0_session(tx, goal_id)? else {
        return Ok(0);
    };
    for slug in session.pins.keys() {
        let card: Option<String> = tx
            .query_row(
                "SELECT id FROM cards WHERE goal_id = ? AND slug = ? LIMIT 1",
                params![goal_id, slug],
                |r| r.get(0),
            )
            .optional()?;
        if card.is_none() {
            return Err(StoreError::Invalid("phase0 pin names no card of the goal"));
        }
    }
    let mut updated = 0usize;
    for (slug, offering_id) in &session.pins {
        let n = tx.execute(
            "UPDATE cards SET pinned_offering = ?, updated_at = ? \
             WHERE goal_id = ? AND slug = ?",
            params![offering_id, now, goal_id, slug],
        )?;
        updated += n;
    }
    tx.execute(
        "UPDATE phase0_sessions SET pins_json = '{}', updated_at = ? WHERE goal_id = ?",
        params![now, goal_id],
    )?;
    Ok(updated)
}

// ------------------------------------------------------------------------------------ blueprints

/// One `blueprints` row (§27.7).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlueprintRow {
    pub goal_id: String,
    pub version: i64,
    pub hash: String,
    pub form: String,
    pub form_label: Option<Value>,
    pub approval_mode: String,
    pub summary: Value,
    pub contracts: Value,
    pub skeleton: Vec<Value>,
    pub field_origins: BTreeMap<String, Value>,
    pub quality: Value,
    pub violations: Vec<Value>,
    pub applied_skills: Vec<Value>,
    pub origin: String,
    pub made_by: Option<Value>,
    pub confirmed_at: Option<f64>,
    pub confirmed_by: Option<String>,
    pub created_at: f64,
}

fn blueprint_from_row(row: &Row<'_>) -> Result<BlueprintRow, StoreError> {
    let goal_id: String = row.get("goal_id")?;
    let version: i64 = row.get("version")?;
    let id = format!("{goal_id}#v{version}");
    let form_label_raw: Option<String> = row.get("form_label_json")?;
    let summary_raw: String = row.get("summary_json")?;
    let contracts_raw: String = row.get("contracts_json")?;
    let skeleton_raw: String = row.get("skeleton_json")?;
    let origins_raw: String = row.get("field_origins_json")?;
    let quality_raw: String = row.get("quality_json")?;
    let violations_raw: String = row.get("violations_json")?;
    let skills_raw: String = row.get("applied_skills_json")?;
    let made_by_raw: Option<String> = row.get("made_by_json")?;
    Ok(BlueprintRow {
        goal_id,
        version,
        hash: row.get("hash")?,
        form: row.get("form")?,
        form_label: from_opt_json(form_label_raw, "blueprints", "form_label_json", &id)?,
        approval_mode: row.get("approval_mode")?,
        summary: from_json(&summary_raw, "blueprints", "summary_json", &id)?,
        contracts: from_json(&contracts_raw, "blueprints", "contracts_json", &id)?,
        skeleton: from_json(&skeleton_raw, "blueprints", "skeleton_json", &id)?,
        field_origins: from_json(&origins_raw, "blueprints", "field_origins_json", &id)?,
        quality: from_json(&quality_raw, "blueprints", "quality_json", &id)?,
        violations: from_json(&violations_raw, "blueprints", "violations_json", &id)?,
        applied_skills: from_json(&skills_raw, "blueprints", "applied_skills_json", &id)?,
        origin: row.get("origin")?,
        made_by: from_opt_json(made_by_raw, "blueprints", "made_by_json", &id)?,
        confirmed_at: row.get("confirmed_at")?,
        confirmed_by: row.get("confirmed_by")?,
        created_at: row.get("created_at")?,
    })
}

/// Insert a new blueprint version for a goal.
pub fn insert_blueprint(tx: &Transaction<'_>, row: &BlueprintRow) -> Result<(), StoreError> {
    non_empty(&row.goal_id, "goal_id must not be empty")?;
    if row.version < 1 {
        return Err(StoreError::Invalid("blueprint version starts at 1"));
    }
    non_empty(&row.hash, "blueprint hash must not be empty")?;
    non_empty(&row.form, "blueprint form must not be empty")?;
    non_empty(
        &row.approval_mode,
        "blueprint approval_mode must not be empty",
    )?;
    non_empty(&row.origin, "blueprint origin must not be empty")?;
    let form_label_json = row.form_label.as_ref().map(to_json_text).transpose()?;
    let made_by_json = row.made_by.as_ref().map(to_json_text).transpose()?;
    tx.execute(
        "INSERT INTO blueprints ( \
            goal_id, version, hash, form, form_label_json, approval_mode, summary_json, \
            contracts_json, skeleton_json, field_origins_json, quality_json, violations_json, \
            applied_skills_json, origin, made_by_json, confirmed_at, confirmed_by, created_at \
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            row.goal_id,
            row.version,
            row.hash,
            row.form,
            form_label_json,
            row.approval_mode,
            to_json_text(&row.summary)?,
            to_json_text(&row.contracts)?,
            to_json_text(&row.skeleton)?,
            to_json_text(&row.field_origins)?,
            to_json_text(&row.quality)?,
            to_json_text(&row.violations)?,
            to_json_text(&row.applied_skills)?,
            row.origin,
            made_by_json,
            row.confirmed_at,
            row.confirmed_by,
            row.created_at,
        ],
    )?;
    Ok(())
}

/// Mark a blueprint version confirmed.
pub fn confirm_blueprint(
    tx: &Transaction<'_>,
    goal_id: &str,
    version: i64,
    confirmed_by: &str,
    confirmed_at: f64,
) -> Result<bool, StoreError> {
    non_empty(confirmed_by, "confirmed_by must not be empty")?;
    let n = tx.execute(
        "UPDATE blueprints SET confirmed_at = ?, confirmed_by = ? \
         WHERE goal_id = ? AND version = ?",
        params![confirmed_at, confirmed_by, goal_id, version],
    )?;
    Ok(n > 0)
}

/// Read a specific blueprint version.
pub fn get_blueprint(
    conn: &Connection,
    goal_id: &str,
    version: i64,
) -> Result<Option<BlueprintRow>, StoreError> {
    query_one(
        conn,
        "SELECT * FROM blueprints WHERE goal_id = ? AND version = ?",
        &[&goal_id, &version],
        blueprint_from_row,
    )
}

/// Read the latest blueprint version for a goal.
pub fn latest_blueprint(
    conn: &Connection,
    goal_id: &str,
) -> Result<Option<BlueprintRow>, StoreError> {
    query_one(
        conn,
        "SELECT * FROM blueprints WHERE goal_id = ? ORDER BY version DESC LIMIT 1",
        &[&goal_id],
        blueprint_from_row,
    )
}

// ------------------------------------------------------------------------------ package_requests

/// One `package_requests` row (§27.9, ids `D...`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PackageRequestRow {
    pub id: String,
    pub goal_id: String,
    pub card_id: String,
    pub attempt_id: String,
    pub ecosystem: String,
    pub name: String,
    pub version_spec: Option<String>,
    pub change: String,
    pub reason: String,
    pub state: String,
    pub decided_by: Option<String>,
    pub created_at: f64,
    pub updated_at: f64,
}

fn package_request_from_row(row: &Row<'_>) -> Result<PackageRequestRow, StoreError> {
    Ok(PackageRequestRow {
        id: row.get("id")?,
        goal_id: row.get("goal_id")?,
        card_id: row.get("card_id")?,
        attempt_id: row.get("attempt_id")?,
        ecosystem: row.get("ecosystem")?,
        name: row.get("name")?,
        version_spec: row.get("version_spec")?,
        change: row.get("change")?,
        reason: row.get("reason")?,
        state: row.get("state")?,
        decided_by: row.get("decided_by")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

/// Insert a new package change request.
pub fn insert_package_request(
    tx: &Transaction<'_>,
    row: &PackageRequestRow,
) -> Result<(), StoreError> {
    non_empty(&row.id, "package_request id must not be empty")?;
    non_empty(&row.ecosystem, "ecosystem must not be empty")?;
    non_empty(&row.name, "package name must not be empty")?;
    non_empty(&row.change, "change must not be empty")?;
    non_empty(&row.state, "state must not be empty")?;
    tx.execute(
        "INSERT INTO package_requests ( \
            id, goal_id, card_id, attempt_id, ecosystem, name, version_spec, \
            change, reason, state, decided_by, created_at, updated_at \
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            row.id,
            row.goal_id,
            row.card_id,
            row.attempt_id,
            row.ecosystem,
            row.name,
            row.version_spec,
            row.change,
            row.reason,
            row.state,
            row.decided_by,
            row.created_at,
            row.updated_at,
        ],
    )?;
    Ok(())
}

/// Record a decision on a package request.
pub fn decide_package_request(
    tx: &Transaction<'_>,
    id: &str,
    state: &str,
    decided_by: &str,
    now: f64,
) -> Result<bool, StoreError> {
    non_empty(state, "state must not be empty")?;
    non_empty(decided_by, "decided_by must not be empty")?;
    let n = tx.execute(
        "UPDATE package_requests SET state = ?, decided_by = ?, updated_at = ? WHERE id = ?",
        params![state, decided_by, now, id],
    )?;
    Ok(n > 0)
}

/// Put a request to the person again: what they approved could not be done.
pub fn reopen_package_request(tx: &Transaction<'_>, id: &str, now: f64) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE package_requests SET state = 'pending', decided_by = NULL, updated_at = ? \
         WHERE id = ?",
        params![now, id],
    )?;
    Ok(())
}

/// List package requests filtered optionally by state and/or card.
pub fn list_package_requests(
    conn: &Connection,
    state: Option<&str>,
    card_id: Option<&str>,
) -> Result<Vec<PackageRequestRow>, StoreError> {
    let mut sql = String::from("SELECT * FROM package_requests WHERE 1=1");
    let mut args: Vec<&dyn ToSql> = Vec::new();
    if let Some(s) = &state {
        sql.push_str(" AND state = ?");
        args.push(s);
    }
    if let Some(c) = &card_id {
        sql.push_str(" AND card_id = ?");
        args.push(c);
    }
    sql.push_str(" ORDER BY created_at, id");
    query_all(conn, &sql, &args, package_request_from_row)
}

// ------------------------------------------------------------------------------------- feedbacks

/// One `feedbacks` row (ids `F...`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FeedbackRow {
    pub id: String,
    pub goal_id: String,
    pub text: String,
    pub state: String,
    pub affected_cards: Vec<String>,
    pub created_at: f64,
    pub applied_at: Option<f64>,
}

/// Insert a feedback entry on a running goal.
pub fn insert_feedback(tx: &Transaction<'_>, row: &FeedbackRow) -> Result<(), StoreError> {
    non_empty(&row.id, "feedback id must not be empty")?;
    non_empty(&row.goal_id, "goal_id must not be empty")?;
    non_empty(&row.state, "feedback state must not be empty")?;
    tx.execute(
        "INSERT INTO feedbacks ( \
            id, goal_id, text, state, affected_cards_json, created_at, applied_at \
         ) VALUES (?, ?, ?, ?, ?, ?, ?)",
        params![
            row.id,
            row.goal_id,
            row.text,
            row.state,
            to_json_text(&row.affected_cards)?,
            row.created_at,
            row.applied_at,
        ],
    )?;
    Ok(())
}

/// Mark a feedback entry applied with its affected card ids.
pub fn apply_feedback(
    tx: &Transaction<'_>,
    id: &str,
    state: &str,
    affected_cards: &[String],
    applied_at: f64,
) -> Result<bool, StoreError> {
    non_empty(state, "feedback state must not be empty")?;
    let n = tx.execute(
        "UPDATE feedbacks SET state = ?, affected_cards_json = ?, applied_at = ? WHERE id = ?",
        params![state, to_json_text(&affected_cards)?, applied_at, id],
    )?;
    Ok(n > 0)
}

/// List feedbacks of a goal ordered by `(created_at, id)`.
pub fn list_feedbacks(conn: &Connection, goal_id: &str) -> Result<Vec<FeedbackRow>, StoreError> {
    query_all(
        conn,
        "SELECT * FROM feedbacks WHERE goal_id = ? ORDER BY created_at, id",
        &[&goal_id],
        |row| {
            let id: String = row.get("id")?;
            let cards_raw: String = row.get("affected_cards_json")?;
            Ok(FeedbackRow {
                affected_cards: from_json(&cards_raw, "feedbacks", "affected_cards_json", &id)?,
                goal_id: row.get("goal_id")?,
                text: row.get("text")?,
                state: row.get("state")?,
                created_at: row.get("created_at")?,
                applied_at: row.get("applied_at")?,
                id,
            })
        },
    )
}

// -------------------------------------------------------------------------------------- landings

/// One `landings` row with its 1-based `landing_seq` within its goal (proposal 13).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LandingRow {
    pub id: i64,
    /// 1-based rank by `id` among the goal's landings.
    pub landing_seq: i64,
    pub goal_id: String,
    pub repo_id: String,
    pub target: String,
    pub branch: String,
    pub remote: Option<String>,
    pub sha: Option<String>,
    pub state: String,
    pub undo_of_merge_id: Option<String>,
    pub created_at: f64,
    pub updated_at: f64,
}

/// Input to insert a new `landings` row.
#[derive(Clone, Debug)]
pub struct NewLanding<'a> {
    pub goal_id: &'a str,
    pub repo_id: &'a str,
    pub target: &'a str,
    pub branch: &'a str,
    pub remote: Option<&'a str>,
    pub sha: Option<&'a str>,
    pub state: &'a str,
    pub undo_of_merge_id: Option<&'a str>,
    pub now: f64,
}

/// Insert a new landing row and return its autoincrement `id`.
///
/// Rows are never deleted or overwritten for an undo: an undo inserts a new row naming the
/// undone merge in `undo_of_merge_id` while the original landing row keeps its state (proposal 13).
pub fn insert_landing(tx: &Transaction<'_>, row: &NewLanding<'_>) -> Result<i64, StoreError> {
    non_empty(row.goal_id, "goal_id must not be empty")?;
    non_empty(row.repo_id, "repo_id must not be empty")?;
    non_empty(row.target, "landing target must not be empty")?;
    non_empty(row.branch, "landing branch must not be empty")?;
    non_empty(row.state, "landing state must not be empty")?;
    tx.execute(
        "INSERT INTO landings ( \
            goal_id, repo_id, target, branch, remote, sha, state, \
            undo_of_merge_id, created_at, updated_at \
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            row.goal_id,
            row.repo_id,
            row.target,
            row.branch,
            row.remote,
            row.sha,
            row.state,
            row.undo_of_merge_id,
            row.now,
            row.now,
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

/// Transition an in-progress landing row to a new state (and optional commit sha).
///
/// Only a row still `not_landed` or `landing` moves. A finished row (`landed`, `failed`,
/// `reverted`) keeps its state and sha: undoing a landing inserts a new row through
/// [`insert_landing`] (proposal 13). Returns `false` for a missing row.
pub fn update_landing_state(
    tx: &Transaction<'_>,
    id: i64,
    state: &str,
    sha: Option<&str>,
    now: f64,
) -> Result<bool, StoreError> {
    non_empty(state, "landing state must not be empty")?;
    let cur: Option<String> = tx
        .query_row("SELECT state FROM landings WHERE id = ?", [id], |r| {
            r.get(0)
        })
        .optional()?;
    let Some(cur) = cur else {
        return Ok(false);
    };
    if !matches!(cur.as_str(), "not_landed" | "landing") {
        return Err(StoreError::Invalid(
            "landing row already finished; record an undo as a new row",
        ));
    }
    let n = tx.execute(
        "UPDATE landings SET state = ?, sha = COALESCE(?, sha), updated_at = ? WHERE id = ?",
        params![state, sha, now, id],
    )?;
    Ok(n > 0)
}

/// List all landings of a goal in `id` order, computing 1-based `landing_seq`.
pub fn list_landings(conn: &Connection, goal_id: &str) -> Result<Vec<LandingRow>, StoreError> {
    let mut rows = query_all(
        conn,
        "SELECT * FROM landings WHERE goal_id = ? ORDER BY id",
        &[&goal_id],
        landing_row,
    )?;
    number_landings(&mut rows);
    Ok(rows)
}

fn landing_row(row: &Row<'_>) -> Result<LandingRow, StoreError> {
    Ok(LandingRow {
        id: row.get("id")?,
        landing_seq: 0,
        goal_id: row.get("goal_id")?,
        repo_id: row.get("repo_id")?,
        target: row.get("target")?,
        branch: row.get("branch")?,
        remote: row.get("remote")?,
        sha: row.get("sha")?,
        state: row.get("state")?,
        undo_of_merge_id: row.get("undo_of_merge_id")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

fn number_landings(rows: &mut [LandingRow]) {
    for (idx, row) in rows.iter_mut().enumerate() {
        row.landing_seq = i64::try_from(idx + 1).unwrap_or(i64::MAX);
    }
}

/// [`list_landings`] of every goal `wanted` takes, in one query. The rows of a goal it does
/// not take are not decoded, so they cannot fail the read; those of one it takes fail as
/// [`list_landings`] fails.
pub fn list_landings_of_goals(
    conn: &Connection,
    wanted: impl Fn(&str) -> bool,
) -> Result<HashMap<String, Vec<LandingRow>>, StoreError> {
    let mut stmt = conn.prepare("SELECT * FROM landings ORDER BY id")?;
    let mut rows = stmt.query([])?;
    let mut by_goal: HashMap<String, Vec<LandingRow>> = HashMap::new();
    while let Some(row) = rows.next()? {
        // `WHERE goal_id = ?` with a text id matches only a text id.
        let Some(goal_id) = text_str(row.get_ref("goal_id")?).filter(|g| wanted(g)) else {
            continue;
        };
        let goal_id = goal_id.to_owned();
        let landing = landing_row(row)?;
        by_goal.entry(goal_id).or_default().push(landing);
    }
    for rows in by_goal.values_mut() {
        number_landings(rows);
    }
    Ok(by_goal)
}

// ------------------------------------------------------------------------------------- briefings

/// One `briefings` row (§25.6, §27.10, ids `B...`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BriefingRow {
    pub id: String,
    pub scope: String,
    /// `None` for away and morning briefings.
    pub goal_id: Option<String>,
    pub period_from: f64,
    pub period_to: f64,
    pub payload: Value,
    pub read_at: Option<f64>,
    pub created_at: f64,
}

fn briefing_from_row(row: &Row<'_>) -> Result<BriefingRow, StoreError> {
    let id: String = row.get("id")?;
    let payload_raw: String = row.get("payload_json")?;
    Ok(BriefingRow {
        payload: from_json(&payload_raw, "briefings", "payload_json", &id)?,
        scope: row.get("scope")?,
        goal_id: row.get("goal_id")?,
        period_from: row.get("period_from")?,
        period_to: row.get("period_to")?,
        read_at: row.get("read_at")?,
        created_at: row.get("created_at")?,
        id,
    })
}

/// Insert a new briefing row.
pub fn insert_briefing(tx: &Transaction<'_>, row: &BriefingRow) -> Result<(), StoreError> {
    non_empty(&row.id, "briefing id must not be empty")?;
    non_empty(&row.scope, "briefing scope must not be empty")?;
    tx.execute(
        "INSERT INTO briefings ( \
            id, scope, goal_id, period_from, period_to, payload_json, read_at, created_at \
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            row.id,
            row.scope,
            row.goal_id,
            row.period_from,
            row.period_to,
            to_json_text(&row.payload)?,
            row.read_at,
            row.created_at,
        ],
    )?;
    Ok(())
}

/// Write a briefing again with what is true now. Whether it was read stays.
pub fn set_briefing_payload(
    tx: &Transaction<'_>,
    id: &str,
    payload: &Value,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE briefings SET payload_json = ?2 WHERE id = ?1",
        params![id, to_json_text(payload)?],
    )?;
    Ok(())
}

/// Read one briefing by id.
pub fn get_briefing(conn: &Connection, id: &str) -> Result<Option<BriefingRow>, StoreError> {
    query_one(
        conn,
        "SELECT * FROM briefings WHERE id = ?",
        &[&id],
        briefing_from_row,
    )
}

/// List unread briefings in `created_at` order (uses partial index `briefings_unread`).
pub fn list_unread_briefings(conn: &Connection) -> Result<Vec<BriefingRow>, StoreError> {
    query_all(
        conn,
        "SELECT * FROM briefings WHERE read_at IS NULL ORDER BY created_at, id",
        &[],
        briefing_from_row,
    )
}

/// List briefings for a goal in `created_at` order.
pub fn list_goal_briefings(
    conn: &Connection,
    goal_id: &str,
) -> Result<Vec<BriefingRow>, StoreError> {
    query_all(
        conn,
        "SELECT * FROM briefings WHERE goal_id = ? ORDER BY created_at, id",
        &[&goal_id],
        briefing_from_row,
    )
}

/// List recent briefings newest-first (`created_at DESC, rowid DESC`), up to `limit` rows.
pub fn list_briefings(conn: &Connection, limit: usize) -> Result<Vec<BriefingRow>, StoreError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let lim = i64::try_from(limit).unwrap_or(i64::MAX);
    query_all(
        conn,
        "SELECT * FROM briefings ORDER BY created_at DESC, rowid DESC LIMIT ?",
        &[&lim],
        briefing_from_row,
    )
}

/// Count unread briefings (`read_at IS NULL`).
pub fn count_unread_briefings(conn: &Connection) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM briefings WHERE read_at IS NULL",
        [],
        |r| r.get(0),
    )?)
}

/// Latest `goal_done` briefing id for `goal_id`, if any.
pub fn latest_goal_briefing_id(
    conn: &Connection,
    goal_id: &str,
) -> Result<Option<String>, StoreError> {
    query_one(
        conn,
        "SELECT id FROM briefings WHERE goal_id = ? AND scope = 'goal_done' \
         ORDER BY created_at DESC, rowid DESC LIMIT 1",
        &[&goal_id],
        |r| Ok(r.get(0)?),
    )
}

/// Raw `briefings` row before JSON parsing so callers can isolate a single malformed
/// `payload_json` without masking SQLite errors.
#[derive(Clone, Debug, PartialEq)]
pub struct RawBriefingRow {
    pub rowid: i64,
    pub id: String,
    pub scope: String,
    pub goal_id: Option<String>,
    pub period_from: f64,
    pub period_to: f64,
    pub payload_json: String,
    pub read_at: Option<f64>,
    pub created_at: f64,
}

fn raw_briefing_from_row(row: &Row<'_>) -> Result<RawBriefingRow, StoreError> {
    Ok(RawBriefingRow {
        rowid: row.get("rowid")?,
        id: row.get("id")?,
        scope: row.get("scope")?,
        goal_id: row.get("goal_id")?,
        period_from: row.get("period_from")?,
        period_to: row.get("period_to")?,
        payload_json: row.get("payload_json")?,
        read_at: row.get("read_at")?,
        created_at: row.get("created_at")?,
    })
}

/// Read one raw `briefings` row by `id` without parsing `payload_json`.
pub fn get_raw_briefing(conn: &Connection, id: &str) -> Result<Option<RawBriefingRow>, StoreError> {
    query_one(
        conn,
        "SELECT rowid, * FROM briefings WHERE id = ?",
        &[&id],
        raw_briefing_from_row,
    )
}

/// Read one raw `briefings` row by `id` with `rowid <= max_rowid`, without parsing
/// `payload_json`.
pub fn get_raw_briefing_at_or_before(
    conn: &Connection,
    id: &str,
    max_rowid: i64,
) -> Result<Option<RawBriefingRow>, StoreError> {
    query_one(
        conn,
        "SELECT rowid, * FROM briefings WHERE id = ? AND rowid <= ?",
        &[&id, &max_rowid],
        raw_briefing_from_row,
    )
}

/// Greatest `rowid` in `briefings`, or `0` when the table is empty.
pub fn max_briefing_rowid(conn: &Connection) -> Result<i64, StoreError> {
    Ok(
        conn.query_row("SELECT COALESCE(MAX(rowid), 0) FROM briefings", [], |r| {
            r.get(0)
        })?,
    )
}

/// List all unread raw `briefings` rows newest-first (uses partial index `briefings_unread`).
pub fn list_raw_unread_briefings(conn: &Connection) -> Result<Vec<RawBriefingRow>, StoreError> {
    query_all(
        conn,
        "SELECT rowid, * FROM briefings WHERE read_at IS NULL \
         ORDER BY created_at DESC, rowid DESC",
        &[],
        raw_briefing_from_row,
    )
}

/// List raw `goal_done` rows that name a goal, newest-first.
pub fn list_raw_goal_done_briefings(conn: &Connection) -> Result<Vec<RawBriefingRow>, StoreError> {
    query_all(
        conn,
        "SELECT rowid, * FROM briefings \
         WHERE scope = 'goal_done' AND goal_id IS NOT NULL \
         ORDER BY created_at DESC, rowid DESC",
        &[],
        raw_briefing_from_row,
    )
}

/// Stream raw `briefings` rows newest-first, invoking `visit` until it returns `false` or all
/// rows are visited. Row-level JSON decoding stays with the caller while SQLite errors
/// propagate directly.
pub fn visit_raw_briefings(
    conn: &Connection,
    mut visit: impl FnMut(RawBriefingRow) -> bool,
) -> Result<(), StoreError> {
    let mut stmt =
        conn.prepare("SELECT rowid, * FROM briefings ORDER BY created_at DESC, rowid DESC")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let raw = raw_briefing_from_row(row)?;
        if !visit(raw) {
            break;
        }
    }
    Ok(())
}

/// Mark a briefing as read.
pub fn mark_briefing_read(
    tx: &Transaction<'_>,
    id: &str,
    read_at: f64,
) -> Result<bool, StoreError> {
    let n = tx.execute(
        "UPDATE briefings SET read_at = ? WHERE id = ? AND read_at IS NULL",
        params![read_at, id],
    )?;
    Ok(n > 0)
}

// -------------------------------------------------------------------------------- duration_stats

/// One `duration_stats` row (U13).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DurationStatRow {
    pub id: i64,
    pub stage: String,
    pub model_key: Option<String>,
    pub difficulty: Option<String>,
    pub duration_s: f64,
    pub recorded_at: f64,
}

/// Append one duration sample and prune the bucket `(stage, model_key, difficulty)` to keep
/// at most [`DURATION_STATS_CAP`] (50) newest rows in the same transaction (proposal 9).
pub fn record_duration_stat(
    tx: &Transaction<'_>,
    stage: &str,
    model_key: Option<&str>,
    difficulty: Option<&str>,
    duration_s: f64,
    recorded_at: f64,
) -> Result<i64, StoreError> {
    non_empty(stage, "duration stage must not be empty")?;
    if !duration_s.is_finite() || duration_s < 0.0 {
        return Err(StoreError::Invalid(
            "duration_s must be finite and non-negative",
        ));
    }
    tx.execute(
        "INSERT INTO duration_stats (stage, model_key, difficulty, duration_s, recorded_at) \
         VALUES (?, ?, ?, ?, ?)",
        params![stage, model_key, difficulty, duration_s, recorded_at],
    )?;
    let inserted_id = tx.last_insert_rowid();
    tx.execute(
        "DELETE FROM duration_stats \
         WHERE stage = ? AND model_key IS ? AND difficulty IS ? \
           AND id NOT IN ( \
               SELECT id FROM duration_stats \
               WHERE stage = ? AND model_key IS ? AND difficulty IS ? \
               ORDER BY recorded_at DESC, id DESC \
               LIMIT ? \
           )",
        params![
            stage,
            model_key,
            difficulty,
            stage,
            model_key,
            difficulty,
            i64::try_from(DURATION_STATS_CAP).unwrap_or(50),
        ],
    )?;
    Ok(inserted_id)
}

/// List recorded duration samples for `(stage, model_key, difficulty)`, newest first.
pub fn list_duration_stats(
    conn: &Connection,
    stage: &str,
    model_key: Option<&str>,
    difficulty: Option<&str>,
) -> Result<Vec<DurationStatRow>, StoreError> {
    query_all(
        conn,
        "SELECT * FROM duration_stats \
         WHERE stage = ? AND model_key IS ? AND difficulty IS ? \
         ORDER BY recorded_at DESC, id DESC",
        &[&stage, &model_key, &difficulty],
        |row| {
            Ok(DurationStatRow {
                id: row.get("id")?,
                stage: row.get("stage")?,
                model_key: row.get("model_key")?,
                difficulty: row.get("difficulty")?,
                duration_s: row.get("duration_s")?,
                recorded_at: row.get("recorded_at")?,
            })
        },
    )
}

// ------------------------------------------------------------------------------- personal_skills

/// One `personal_skills` row (U42, ids `K...`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PersonalSkillRow {
    pub id: String,
    pub name: String,
    pub source_kind: String,
    pub path: String,
    pub sha256: String,
    pub confirmed_sha256: Option<String>,
    pub state: String,
    pub size_bytes: i64,
    pub host_only_hint: Option<Value>,
    pub updated_at: f64,
}

fn personal_skill_from_row(row: &Row<'_>) -> Result<PersonalSkillRow, StoreError> {
    let id: String = row.get("id")?;
    let hint_raw: Option<String> = row.get("host_only_hint_json")?;
    Ok(PersonalSkillRow {
        host_only_hint: from_opt_json(hint_raw, "personal_skills", "host_only_hint_json", &id)?,
        name: row.get("name")?,
        source_kind: row.get("source_kind")?,
        path: row.get("path")?,
        sha256: row.get("sha256")?,
        confirmed_sha256: row.get("confirmed_sha256")?,
        state: row.get("state")?,
        size_bytes: row.get("size_bytes")?,
        updated_at: row.get("updated_at")?,
        id,
    })
}

/// Insert or update a scanned personal skill keyed by its unique `path` (proposal 12).
/// Preserves `confirmed_sha256` on rescan so an edited file stops matching until reconfirmed.
pub fn upsert_personal_skill(
    tx: &Transaction<'_>,
    row: &PersonalSkillRow,
) -> Result<(), StoreError> {
    non_empty(&row.id, "personal_skill id must not be empty")?;
    non_empty(&row.name, "personal_skill name must not be empty")?;
    non_empty(&row.source_kind, "source_kind must not be empty")?;
    non_empty(&row.path, "personal_skill path must not be empty")?;
    non_empty(&row.sha256, "sha256 must not be empty")?;
    non_empty(&row.state, "personal_skill state must not be empty")?;
    let hint_json = row.host_only_hint.as_ref().map(to_json_text).transpose()?;
    tx.execute(
        "INSERT INTO personal_skills ( \
            id, name, source_kind, path, sha256, confirmed_sha256, state, \
            size_bytes, host_only_hint_json, updated_at \
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(path) DO UPDATE SET \
            name = excluded.name, \
            source_kind = excluded.source_kind, \
            sha256 = excluded.sha256, \
            state = excluded.state, \
            size_bytes = excluded.size_bytes, \
            host_only_hint_json = excluded.host_only_hint_json, \
            updated_at = excluded.updated_at",
        params![
            row.id,
            row.name,
            row.source_kind,
            row.path,
            row.sha256,
            row.confirmed_sha256,
            row.state,
            row.size_bytes,
            hint_json,
            row.updated_at,
        ],
    )?;
    Ok(())
}

/// Confirm a skill's current `sha256` and update its state.
pub fn confirm_personal_skill(
    tx: &Transaction<'_>,
    id: &str,
    sha256: &str,
    state: &str,
    now: f64,
) -> Result<bool, StoreError> {
    non_empty(sha256, "confirmed_sha256 must not be empty")?;
    non_empty(state, "personal_skill state must not be empty")?;
    let n = tx.execute(
        "UPDATE personal_skills \
         SET confirmed_sha256 = ?, state = ?, updated_at = ? \
         WHERE id = ? AND sha256 = ?",
        params![sha256, state, now, id, sha256],
    )?;
    Ok(n > 0)
}

/// List all scanned personal skills in `id` order.
pub fn list_personal_skills(conn: &Connection) -> Result<Vec<PersonalSkillRow>, StoreError> {
    query_all(
        conn,
        "SELECT * FROM personal_skills ORDER BY id",
        &[],
        personal_skill_from_row,
    )
}

/// List only skills in state `confirmed` whose current `sha256` equals `confirmed_sha256`
/// (safe to send to workers, DESIGN §27.14 `SkillState`). A `disabled` skill keeps its
/// confirmed hash but is never listed.
pub fn list_confirmed_personal_skills(
    conn: &Connection,
) -> Result<Vec<PersonalSkillRow>, StoreError> {
    query_all(
        conn,
        "SELECT * FROM personal_skills \
         WHERE state = 'confirmed' \
           AND confirmed_sha256 IS NOT NULL AND sha256 = confirmed_sha256 \
         ORDER BY id",
        &[],
        personal_skill_from_row,
    )
}

// ---------------------------------------------------------------------------- quota_observations

/// One `quota_observations` row (U44, §27.3 `LimitObservation`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuotaObservationRow {
    pub id: i64,
    pub account: String,
    pub window_name: String,
    pub used_frac: f64,
    pub resets_at: Option<f64>,
    pub observed_at: f64,
    pub source: String,
}

fn quota_obs_from_row(row: &Row<'_>) -> Result<QuotaObservationRow, StoreError> {
    Ok(QuotaObservationRow {
        id: row.get("id")?,
        account: row.get("account")?,
        window_name: row.get("window_name")?,
        used_frac: row.get("used_frac")?,
        resets_at: row.get("resets_at")?,
        observed_at: row.get("observed_at")?,
        source: row.get("source")?,
    })
}

/// Append one quota observation and enforce proposal 9 retention in the same transaction:
/// drop rows older than 14 days relative to `observed_at` while always keeping the newest row
/// per `(account, window_name)`.
pub fn record_quota_observation(
    tx: &Transaction<'_>,
    account: &str,
    window_name: &str,
    used_frac: f64,
    resets_at: Option<f64>,
    observed_at: f64,
    source: &str,
) -> Result<i64, StoreError> {
    non_empty(account, "account must not be empty")?;
    non_empty(window_name, "window_name must not be empty")?;
    non_empty(source, "source must not be empty")?;
    if !used_frac.is_finite() || !(0.0..=1.0).contains(&used_frac) {
        return Err(StoreError::Invalid("used_frac must be in [0.0, 1.0]"));
    }
    if !observed_at.is_finite() {
        return Err(StoreError::Invalid("observed_at must be finite"));
    }
    if resets_at.is_some_and(|t| !t.is_finite()) {
        return Err(StoreError::Invalid("resets_at must be finite"));
    }
    tx.execute(
        "INSERT INTO quota_observations ( \
            account, window_name, used_frac, resets_at, observed_at, source \
         ) VALUES (?, ?, ?, ?, ?, ?)",
        params![
            account,
            window_name,
            used_frac,
            resets_at,
            observed_at,
            source
        ],
    )?;
    let inserted_id = tx.last_insert_rowid();
    let cutoff = observed_at - QUOTA_RETENTION_SECS;
    tx.execute(
        "DELETE FROM quota_observations \
         WHERE observed_at < ? \
           AND id NOT IN ( \
               SELECT q1.id FROM quota_observations q1 \
               WHERE NOT EXISTS ( \
                   SELECT 1 FROM quota_observations q2 \
                   WHERE q2.account = q1.account \
                     AND q2.window_name = q1.window_name \
                     AND (q2.observed_at > q1.observed_at \
                          OR (q2.observed_at = q1.observed_at AND q2.id > q1.id)) \
               ) \
           )",
        [cutoff],
    )?;
    Ok(inserted_id)
}

/// Read the newest quota observation for `(account, window_name)`.
pub fn latest_quota_observation(
    conn: &Connection,
    account: &str,
    window_name: &str,
) -> Result<Option<QuotaObservationRow>, StoreError> {
    query_one(
        conn,
        "SELECT * FROM quota_observations \
         WHERE account = ? AND window_name = ? \
         ORDER BY observed_at DESC, id DESC LIMIT 1",
        &[&account, &window_name],
        quota_obs_from_row,
    )
}

/// List quota observations for `(account, window_name)` in chronological order.
pub fn list_quota_observations(
    conn: &Connection,
    account: &str,
    window_name: &str,
) -> Result<Vec<QuotaObservationRow>, StoreError> {
    query_all(
        conn,
        "SELECT * FROM quota_observations \
         WHERE account = ? AND window_name = ? \
         ORDER BY observed_at ASC, id ASC",
        &[&account, &window_name],
        quota_obs_from_row,
    )
}

// ------------------------------------------------------------------ proof_bundles & proof_artifacts

/// One `proof_artifacts` row (U51, §27.10).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProofArtifactRow {
    pub id: i64,
    pub bundle_id: String,
    pub proof_id: Option<String>,
    pub kind: String,
    pub proof_path: Option<String>,
    pub title: Value,
    pub how: Value,
    pub command: Option<Value>,
    pub required: bool,
    pub status: String,
    pub flaky: bool,
    pub sha: String,
    pub file: Option<String>,
    pub excerpt: Option<String>,
    pub metric: Option<Value>,
    pub created_at: f64,
}

/// Input to create one `proof_artifacts` row inside [`insert_proof_bundle`].
#[derive(Clone, Debug)]
pub struct NewProofArtifact {
    pub proof_id: Option<String>,
    pub kind: String,
    pub proof_path: Option<String>,
    pub title: Value,
    pub how: Value,
    pub command: Option<Value>,
    pub required: bool,
    pub status: String,
    pub flaky: bool,
    pub sha: String,
    pub file: Option<String>,
    pub excerpt: Option<String>,
    pub metric: Option<Value>,
    pub created_at: f64,
}

/// One `proof_bundles` row together with its `proof_artifacts` in `id` order (proposal 17).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProofBundleRow {
    pub id: String,
    pub goal_id: String,
    pub card_id: Option<String>,
    pub milestone: String,
    pub sha: String,
    pub playbook: String,
    pub unexercised: Vec<String>,
    pub created_at: f64,
    pub artifacts: Vec<ProofArtifactRow>,
}

/// Input to insert a new immutable proof bundle and its artifacts atomically (proposal 17).
#[derive(Clone, Debug)]
pub struct NewProofBundle {
    pub id: String,
    pub goal_id: String,
    pub card_id: Option<String>,
    pub milestone: String,
    pub sha: String,
    pub playbook: String,
    pub unexercised: Vec<String>,
    pub created_at: f64,
    pub artifacts: Vec<NewProofArtifact>,
}

/// Insert a proof bundle and all its artifacts in the caller's transaction (proposal 17).
///
/// Bundles and their artifacts are immutable once written; a rerun inserts a new bundle.
/// A bundle with zero artifacts is valid and still persisted.
pub fn insert_proof_bundle(
    tx: &Transaction<'_>,
    bundle: &NewProofBundle,
) -> Result<Vec<i64>, StoreError> {
    non_empty(&bundle.id, "proof bundle id must not be empty")?;
    non_empty(&bundle.goal_id, "goal_id must not be empty")?;
    non_empty(&bundle.milestone, "milestone must not be empty")?;
    non_empty(&bundle.sha, "sha must not be empty")?;
    non_empty(&bundle.playbook, "playbook must not be empty")?;

    tx.execute(
        "INSERT INTO proof_bundles ( \
            id, goal_id, card_id, milestone, sha, playbook, unexercised_json, created_at \
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            bundle.id,
            bundle.goal_id,
            bundle.card_id,
            bundle.milestone,
            bundle.sha,
            bundle.playbook,
            to_json_text(&bundle.unexercised)?,
            bundle.created_at,
        ],
    )?;

    let mut artifact_ids = Vec::with_capacity(bundle.artifacts.len());
    for a in &bundle.artifacts {
        non_empty(&a.kind, "proof artifact kind must not be empty")?;
        non_empty(&a.status, "proof artifact status must not be empty")?;
        non_empty(&a.sha, "proof artifact sha must not be empty")?;
        let command_json = a.command.as_ref().map(to_json_text).transpose()?;
        let metric_json = a.metric.as_ref().map(to_json_text).transpose()?;
        tx.execute(
            "INSERT INTO proof_artifacts ( \
                bundle_id, proof_id, kind, proof_path, title_json, how_json, command_json, \
                required, status, flaky, sha, file, excerpt, metric_json, created_at \
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                bundle.id,
                a.proof_id,
                a.kind,
                a.proof_path,
                to_json_text(&a.title)?,
                to_json_text(&a.how)?,
                command_json,
                i64::from(a.required),
                a.status,
                i64::from(a.flaky),
                a.sha,
                a.file,
                a.excerpt,
                metric_json,
                a.created_at,
            ],
        )?;
        artifact_ids.push(tx.last_insert_rowid());
    }
    Ok(artifact_ids)
}

fn load_bundle_artifacts(
    conn: &Connection,
    bundle_id: &str,
) -> Result<Vec<ProofArtifactRow>, StoreError> {
    query_all(
        conn,
        "SELECT * FROM proof_artifacts WHERE bundle_id = ? ORDER BY id ASC",
        &[&bundle_id],
        |row| {
            let id: i64 = row.get("id")?;
            let id_str = id.to_string();
            let title_raw: String = row.get("title_json")?;
            let how_raw: String = row.get("how_json")?;
            let cmd_raw: Option<String> = row.get("command_json")?;
            let metric_raw: Option<String> = row.get("metric_json")?;
            let required: i64 = row.get("required")?;
            let flaky: i64 = row.get("flaky")?;
            Ok(ProofArtifactRow {
                id,
                bundle_id: row.get("bundle_id")?,
                proof_id: row.get("proof_id")?,
                kind: row.get("kind")?,
                proof_path: row.get("proof_path")?,
                title: from_json(&title_raw, "proof_artifacts", "title_json", &id_str)?,
                how: from_json(&how_raw, "proof_artifacts", "how_json", &id_str)?,
                command: from_opt_json(cmd_raw, "proof_artifacts", "command_json", &id_str)?,
                required: required != 0,
                status: row.get("status")?,
                flaky: flaky != 0,
                sha: row.get("sha")?,
                file: row.get("file")?,
                excerpt: row.get("excerpt")?,
                metric: from_opt_json(metric_raw, "proof_artifacts", "metric_json", &id_str)?,
                created_at: row.get("created_at")?,
            })
        },
    )
}

fn proof_bundle_header(row: &Row<'_>) -> Result<ProofBundleRow, StoreError> {
    let id: String = row.get("id")?;
    let unex_raw: String = row.get("unexercised_json")?;
    Ok(ProofBundleRow {
        unexercised: from_json(&unex_raw, "proof_bundles", "unexercised_json", &id)?,
        goal_id: row.get("goal_id")?,
        card_id: row.get("card_id")?,
        milestone: row.get("milestone")?,
        sha: row.get("sha")?,
        playbook: row.get("playbook")?,
        created_at: row.get("created_at")?,
        artifacts: Vec::new(),
        id,
    })
}

/// Read one proof bundle and its artifacts in `id` order.
pub fn get_proof_bundle(
    conn: &Connection,
    bundle_id: &str,
) -> Result<Option<ProofBundleRow>, StoreError> {
    let Some(mut bundle) = query_one(
        conn,
        "SELECT * FROM proof_bundles WHERE id = ?",
        &[&bundle_id],
        proof_bundle_header,
    )?
    else {
        return Ok(None);
    };
    bundle.artifacts = load_bundle_artifacts(conn, &bundle.id)?;
    Ok(Some(bundle))
}

/// Read the current proof bundle for `(goal_id, milestone)`: the one with the greatest
/// `(created_at, id)` (proposal 17).
pub fn current_proof_bundle(
    conn: &Connection,
    goal_id: &str,
    milestone: &str,
) -> Result<Option<ProofBundleRow>, StoreError> {
    let Some(mut bundle) = query_one(
        conn,
        "SELECT * FROM proof_bundles \
         WHERE goal_id = ? AND milestone = ? \
         ORDER BY created_at DESC, id DESC LIMIT 1",
        &[&goal_id, &milestone],
        proof_bundle_header,
    )?
    else {
        return Ok(None);
    };
    bundle.artifacts = load_bundle_artifacts(conn, &bundle.id)?;
    Ok(Some(bundle))
}

/// List all proof bundles for `(goal_id, milestone)` in `(created_at ASC, id ASC)` order.
pub fn list_proof_bundles(
    conn: &Connection,
    goal_id: &str,
    milestone: &str,
) -> Result<Vec<ProofBundleRow>, StoreError> {
    let mut bundles = query_all(
        conn,
        "SELECT * FROM proof_bundles \
         WHERE goal_id = ? AND milestone = ? \
         ORDER BY created_at ASC, id ASC",
        &[&goal_id, &milestone],
        proof_bundle_header,
    )?;
    for bundle in &mut bundles {
        bundle.artifacts = load_bundle_artifacts(conn, &bundle.id)?;
    }
    Ok(bundles)
}

/// The artifacts of a goal's latest goal-level bundle, counted ([`latest_goal_bundle_counts`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BundleCounts {
    /// Every artifact of the bundle.
    pub artifacts: i64,
    /// Required artifacts that did not pass, or passed flaky.
    pub failed_required: i64,
}

/// For every goal `wanted` takes that has a goal-level bundle (`card_id` NULL) at
/// `milestone`, the artifact counts of the latest one, latest by `(created_at, rowid)`, in
/// one query. As the per-goal read of the latest bundle's `id`, only that row is decoded,
/// and only for a goal taken.
pub fn latest_goal_bundle_counts(
    conn: &Connection,
    milestone: &str,
    wanted: impl Fn(&str) -> bool,
) -> Result<HashMap<String, BundleCounts>, StoreError> {
    // `id` first, as the per-goal query reads it, so a row fails with that read's error.
    let mut stmt = conn.prepare(
        "SELECT b.id, b.goal_id, \
                (SELECT COUNT(*) FROM proof_artifacts WHERE bundle_id = b.id), \
                (SELECT COUNT(*) FROM proof_artifacts \
                 WHERE bundle_id = b.id AND required = 1 AND (status != 'pass' OR flaky != 0)) \
         FROM proof_bundles b \
         WHERE b.card_id IS NULL AND b.milestone = ? \
         ORDER BY b.goal_id, b.created_at DESC, b.rowid DESC",
    )?;
    let mut rows = stmt.query([milestone])?;
    let mut latest = HashMap::new();
    while let Some(row) = rows.next()? {
        // Rows come latest first within a goal: its first row is its latest bundle.
        // `WHERE goal_id = ?` with a text id matches only a text id.
        let Some(goal_id) = text_str(row.get_ref(1)?)
            .filter(|g| wanted(g) && !latest.contains_key(*g))
            .map(str::to_owned)
        else {
            continue;
        };
        let _id: String = row.get(0)?;
        latest.insert(
            goal_id,
            BundleCounts {
                artifacts: row.get(2)?,
                failed_required: row.get(3)?,
            },
        );
    }
    Ok(latest)
}

// ----------------------------------------------------------------------------- kv helpers (P10)

fn kv_upsert(tx: &Transaction<'_>, key: &str, value: &Value, now: f64) -> Result<(), StoreError> {
    non_empty(key, "kv key must not be empty")?;
    tx.execute(
        "INSERT INTO kv (key, value, updated_at) VALUES (?, ?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![key, to_json_text(value)?, now],
    )?;
    Ok(())
}

fn kv_get(conn: &Connection, key: &str) -> Result<Option<Value>, StoreError> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM kv WHERE key = ?", [key], |r| r.get(0))
        .optional()?;
    raw.map(|text| from_json(&text, "kv", "value", key))
        .transpose()
}

/// Store the latest `DoctorReport` in `kv` under `doctor:last_report` (proposal 10).
pub fn set_doctor_last_report(
    tx: &Transaction<'_>,
    report: &Value,
    now: f64,
) -> Result<(), StoreError> {
    kv_upsert(tx, KV_DOCTOR_LAST_REPORT, report, now)
}

/// Read the latest `DoctorReport` from `kv`.
pub fn get_doctor_last_report(conn: &Connection) -> Result<Option<Value>, StoreError> {
    kv_get(conn, KV_DOCTOR_LAST_REPORT)
}

/// Store the last-seen timestamp in `kv` under `ux:last_seen_at` (proposal 10).
pub fn set_ux_last_seen_at(tx: &Transaction<'_>, seen_at: f64, now: f64) -> Result<(), StoreError> {
    if !seen_at.is_finite() {
        return Err(StoreError::Invalid("seen_at must be finite"));
    }
    kv_upsert(tx, KV_UX_LAST_SEEN_AT, &json!(seen_at), now)
}

/// Read `ux:last_seen_at` from `kv`.
pub fn get_ux_last_seen_at(conn: &Connection) -> Result<Option<f64>, StoreError> {
    let Some(val) = kv_get(conn, KV_UX_LAST_SEEN_AT)? else {
        return Ok(None);
    };
    val.as_f64().map(Some).ok_or_else(|| StoreError::BadJson {
        table: "kv",
        column: "value",
        id: KV_UX_LAST_SEEN_AT.to_string(),
    })
}

/// Record a dismissed todo item version in `kv` (`todo:dismissed:<item_id>`, proposal 10).
pub fn dismiss_todo(
    tx: &Transaction<'_>,
    item_id: &str,
    version: u64,
    now: f64,
) -> Result<(), StoreError> {
    non_empty(item_id, "todo item_id must not be empty")?;
    let key = format!("{KV_TODO_DISMISSED_PREFIX}{item_id}");
    kv_upsert(tx, &key, &json!({"version": version}), now)
}

/// Read the dismissed version of a todo item from `kv`.
pub fn todo_dismissed_version(conn: &Connection, item_id: &str) -> Result<Option<u64>, StoreError> {
    non_empty(item_id, "todo item_id must not be empty")?;
    let key = format!("{KV_TODO_DISMISSED_PREFIX}{item_id}");
    let Some(val) = kv_get(conn, &key)? else {
        return Ok(None);
    };
    val.get("version")
        .and_then(Value::as_u64)
        .map(Some)
        .ok_or_else(|| StoreError::BadJson {
            table: "kv",
            column: "value",
            id: key,
        })
}
