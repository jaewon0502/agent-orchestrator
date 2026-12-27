//! Stop and pause from the human socket (DESIGN §11.2, §27.5; port of the v4 reference
//! `manager/ops.py` `_op_pause` and `_op_stop`, `manager/core.py` `apply_stop_all`, `paused`
//! and `_write_stop_file`).
//!
//! The database effects are the reference's: a stop row and a `stopped` event, or the
//! `paused` key and a `paused` event, in one transaction. Telling running attempts to stop
//! belongs to the manager loop (S5a): the caller passes how many attempts are running and
//! signals them itself.
//!
//! One difference by design (PORTING.md R5): the reference's full-stop event carries the
//! reason as a Korean sentence ("a person stopped it"); here it carries the key
//! [`HUMAN_STOP_REASON`].

use std::collections::{BTreeMap, HashSet};
use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use orch_contract::ids::{Kind, parse_canonical_id};
use orch_contract::{
    ActionError, ActionParams, ActionRequest, ActionResponse, ActionStatus, MessageKey, MessageRef,
};
use orch_store::write::{self as store, StopScope};
use orch_store::{Connection, StoreError, Transaction, read};
use serde_json::{Map, Value, json};

use crate::events::{self, EmitError, Level};
use crate::phase0::drive::COUNTDOWN_S;

/// The `kv` key that holds the pause (`{"since": <time>, "reason": ...}`).
pub const PAUSE_KV_KEY: &str = "paused";

/// The pause reason recorded when a foreground screen loses its lease (§22.3, §26.6).
pub const LEASE_LOST_PAUSE_REASON: &str = "lease_lost";

/// The `kv` key of the stop for a canonical repository that is no longer what was last accepted
/// (§7.1, §24.2, §27.3 scope `repo`). Only a person's [`resume`] of that repository lifts it.
pub const REPOSITORY_STOP_KV_KEY: &str = "repository_stop";

/// What an event of such a stop and the cards it holds give as the reason (§27.3 `repo_changed`).
pub const REPOSITORY_CHANGED_REASON: &str = "repo_changed";

/// The reason a full stop from the human socket records.
pub const HUMAN_STOP_REASON: &str = "human";

/// Seconds the socket waits for the main loop to record a stop before it writes the
/// stop-request file instead (`STOP_ANSWER_S`).
pub const STOP_ANSWER_S: f64 = 2.0;

/// Why a stop or pause was not recorded.
#[derive(Debug)]
pub enum ControlError {
    /// An unknown scope, a full stop with a target or a partial stop without one.
    BadRequest(&'static str),
    /// The card or offering to stop is not there, or what to resume is not stopped.
    NotFound,
    Emit(EmitError),
    Store(StoreError),
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadRequest(why) => f.write_str(why),
            Self::NotFound => f.write_str("no such stop"),
            Self::Emit(e) => write!(f, "{e}"),
            Self::Store(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ControlError {}

impl From<StoreError> for ControlError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<EmitError> for ControlError {
    fn from(e: EmitError) -> Self {
        match e {
            EmitError::Store(s) => Self::Store(s),
            other => Self::Emit(other),
        }
    }
}

/// Python's truth value of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// The queue stands: the `paused` key holds a true value, or the canonical repository changed.
///
/// # Errors
/// A database failure or a `kv` value that is not JSON.
pub fn paused(conn: &Connection) -> Result<bool, StoreError> {
    Ok(read::kv_get(conn, PAUSE_KV_KEY)?.is_some_and(|v| truthy(&v)) || repository_changed(conn)?)
}

/// The reason of the pause in the `paused` key, if there is one (`"lease_lost"` when paused due to foreground lease loss,
/// or `"human"` for a plain pause without an explicit reason field).
///
/// # Errors
/// A database failure or malformed JSON in `kv`.
pub fn pause_reason(conn: &Connection) -> Result<Option<String>, StoreError> {
    let Some(val) = read::kv_get(conn, PAUSE_KV_KEY)? else {
        return Ok(None);
    };
    if !truthy(&val) {
        return Ok(None);
    }
    let reason = val
        .as_object()
        .and_then(|map| map.get("reason"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(HUMAN_STOP_REASON);
    Ok(Some(reason.to_owned()))
}

/// Whether an active full stop (`scope = "all"`) is currently recorded in `stops`.
///
/// # Errors
/// A database failure.
pub fn has_full_stop(conn: &Connection) -> Result<bool, StoreError> {
    Ok(read::active_stops(conn)?.iter().any(|s| s.scope == "all"))
}

/// The number of the newest event, for [`full_stop_since`].
///
/// # Errors
/// A database failure.
pub fn newest_event(conn: &Connection) -> Result<i64, StoreError> {
    Ok(conn.query_row("SELECT COALESCE(MAX(n), 0) FROM events", [], |r| r.get(0))?)
}

/// Whether a full stop was recorded after event `n`, lifted again or not. It ended every CLI
/// that ran then, so such a call's failure says nothing about its route.
///
/// # Errors
/// A database failure.
pub fn full_stop_since(conn: &Connection, n: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM events WHERE n > ?1 AND kind = 'stopped' \
         AND json_extract(subject_ids, '$.scope') = 'all')",
        [n],
        |r| r.get(0),
    )?)
}

/// Pause: when not paused yet, set the key and record a `paused` event. Returns whether
/// this call paused (the reference answers `{"paused": true}` either way).
///
/// # Errors
/// A database failure.
pub fn pause(tx: &Transaction<'_>, now: f64) -> Result<bool, ControlError> {
    pause_with_reason(tx, None, now)
}

/// Pause with an optional explicit `reason` (e.g. [`LEASE_LOST_PAUSE_REASON`]).
///
/// An explicit human pause upgrades an existing `lease_lost` pause to a human pause so later
/// `recovery_resume` cannot automatically lift a pause the person explicitly chose (§26.6).
/// Repeating the same pause class or downgrading a human pause to `lease_lost` is a no-op with
/// no duplicate event.
///
/// # Errors
/// A database failure or non-finite timestamp.
pub fn pause_with_reason(
    tx: &Transaction<'_>,
    reason: Option<&str>,
    now: f64,
) -> Result<bool, ControlError> {
    if !now.is_finite() {
        return Err(ControlError::BadRequest("now must be finite"));
    }
    let normalized = reason.filter(|r| !r.trim().is_empty());
    let requested_lease_loss = normalized == Some(LEASE_LOST_PAUSE_REASON);
    if let Some(existing) = pause_reason(tx)?
        && (existing != LEASE_LOST_PAUSE_REASON || requested_lease_loss)
    {
        return Ok(false);
    }
    let val = match normalized {
        Some(r) => json!({ "since": now, "reason": r }),
        None => json!({ "since": now }),
    };
    store::kv_set(tx, PAUSE_KV_KEY, &val, now)?;
    let mut payload = Map::new();
    if let Some(r) = normalized {
        payload.insert("reason".to_owned(), Value::String(r.to_owned()));
    }
    events::emit(tx, "paused", Level::Info, &BTreeMap::new(), &payload, now)?;
    Ok(true)
}

/// Pause new attempts because a foreground screen lost its lease (§22.3, §26.6).
/// Leaves an existing human pause or full stop untouched.
///
/// # Errors
/// A database failure.
pub fn pause_for_lease_loss(tx: &Transaction<'_>, now: f64) -> Result<bool, ControlError> {
    if has_full_stop(tx)? {
        return Ok(false);
    }
    pause_with_reason(tx, Some(LEASE_LOST_PAUSE_REASON), now)
}

/// The `kv` key of the fingerprint the canonical repository `repo` was last accepted with.
#[must_use]
pub fn integrity_key(repo: &str) -> String {
    format!("repo:{repo}:integrity")
}

/// The stop [`stop_for_repository`] recorded, if it stands: the repository (`repo`), how it
/// differs (`changes`) and the fingerprint a resume accepts (`seen`).
///
/// # Errors
/// As [`pause_reason`].
pub fn repository_stop(conn: &Connection) -> Result<Option<Value>, StoreError> {
    Ok(read::kv_get(conn, REPOSITORY_STOP_KV_KEY)?.filter(Value::is_object))
}

/// Whether the queue is stopped because the canonical repository changed.
///
/// # Errors
/// As [`pause_reason`].
pub fn repository_changed(conn: &Connection) -> Result<bool, StoreError> {
    Ok(repository_stop(conn)?.is_some())
}

/// Stop the merge queue and new attempts because the canonical repository `repo` is no
/// longer what was last accepted. `changes` says how, and `seen` is the fingerprint those
/// were read from (None when it could not be read), which a person's [`resume`] accepts. No
/// other resume lifts it. A later look that finds something else replaces both. Returns whether anything was written.
///
/// # Errors
/// A database failure or non-finite timestamp.
pub fn stop_for_repository(
    tx: &Transaction<'_>,
    repo: &str,
    changes: &[String],
    seen: Option<&Value>,
    now: f64,
) -> Result<bool, ControlError> {
    if !now.is_finite() {
        return Err(ControlError::BadRequest("now must be finite"));
    }
    let standing = repository_stop(tx)?.filter(|v| v["repo"] == repo);
    let since = standing
        .as_ref()
        .map_or_else(|| json!(now), |v| v["since"].clone());
    let val = json!({
        "since": since,
        "repo": repo,
        "changes": changes,
        "seen": seen,
    });
    if standing.as_ref() == Some(&val) {
        return Ok(false);
    }
    store::kv_set(tx, REPOSITORY_STOP_KV_KEY, &val, now)?;
    if standing.is_none() {
        let payload = Map::from_iter([("reason".to_owned(), json!(REPOSITORY_CHANGED_REASON))]);
        events::emit(tx, "paused", Level::Info, &BTreeMap::new(), &payload, now)?;
    }
    if standing.is_none_or(|v| v["changes"] != val["changes"]) {
        let (level, note) = if changes.is_empty() {
            (Level::Info, "canonical repository is as it was")
        } else {
            (Level::High, "canonical repository changed")
        };
        let payload = Map::from_iter([
            ("ok".to_owned(), json!(changes.is_empty())),
            ("note".to_owned(), json!(note)),
            ("changes".to_owned(), json!(changes)),
        ]);
        let subjects = BTreeMap::from([("repo".to_owned(), repo.to_owned())]);
        events::emit(tx, "integrity", level, &subjects, &payload, now)?;
    }
    Ok(true)
}

/// Accept the repository a [`stop_for_repository`] stopped for as it was last seen: the
/// next check compares with that, so a change made since stops the queue again. A repository
/// that could not be read has nothing to accept, and the next check looks at it again. Nor is
/// a `main` that is gone accepted: the next check stops for it again.
fn accept_repository(tx: &Transaction<'_>, now: f64) -> Result<(), ControlError> {
    let Some(pause) = repository_stop(tx)? else {
        return Ok(());
    };
    let (Some(repo), true) = (pause["repo"].as_str(), pause["seen"].is_object()) else {
        return Ok(());
    };
    store::kv_set(tx, &integrity_key(repo), &pause["seen"], now)?;
    if let Some(main) = pause["seen"]["main"].as_str() {
        crate::phase0::seed::remember_main(tx, repo, &[Some(main.to_owned())], now)?;
    }
    let payload = Map::from_iter([
        ("ok".to_owned(), json!(true)),
        ("note".to_owned(), json!("accepted by a person")),
        ("changes".to_owned(), pause["changes"].clone()),
    ]);
    let subjects = BTreeMap::from([("repo".to_owned(), repo.to_owned())]);
    events::emit(tx, "integrity", Level::Info, &subjects, &payload, now)?;
    Ok(())
}

/// What a [`resume`] call cleared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resumed {
    pub cleared_stops: usize,
    pub cleared_pause: bool,
}

impl Resumed {
    #[must_use]
    pub const fn any(self) -> bool {
        self.cleared_stops > 0 || self.cleared_pause
    }
}

/// Let the cards whose attempt a stop ended go on from their snapshot and handoff (§11.2):
/// all of them, or only `card`. One that a full stop or a stop of its own still covers stays.
/// Returns whether any does.
fn wake_stopped(tx: &Transaction<'_>, card: Option<&str>, now: f64) -> Result<bool, ControlError> {
    let mut woke = false;
    let stops = read::active_stops(tx)?;
    if stops.iter().any(|s| s.scope == "all") {
        return Ok(woke);
    }
    let mut query = tx
        .prepare("SELECT id, goal_id, repo_id, lineage_id FROM cards WHERE state = 'stopped'")
        .map_err(StoreError::from)?;
    let names = ["card", "goal", "repo", "lineage"];
    let cards = query
        .query_map([], |row| {
            let of = |(i, name): (usize, &str)| Ok((name.to_owned(), row.get(i)?));
            names.into_iter().enumerate().map(of).collect()
        })
        .and_then(Iterator::collect::<Result<Vec<BTreeMap<String, String>>, _>>)
        .map_err(StoreError::from)?;
    for subjects in cards {
        let id = subjects["card"].as_str();
        let own = |s: &read::StopRow| s.scope == "card" && s.target.as_deref() == Some(id);
        if card.is_some_and(|c| c != id) || stops.iter().any(own) {
            continue;
        }
        orch_store::work::set_card_state(tx, id, "waiting", Some(&["stopped"]), now)?;
        let payload = Map::from_iter([("state".to_owned(), json!("waiting"))]);
        events::emit(tx, "card_state", Level::Info, &subjects, &payload, now)?;
        woke = true;
    }
    Ok(woke)
}

/// Give every countdown that still runs its whole time again (§24.3): while the queue stood,
/// it was not acted on, and a person who resumes must be able to stop it. One that a person
/// stopped has no deadline and stays so. `updated_at` stays too, as nothing was planned anew.
fn count_again(tx: &Transaction<'_>, now: f64) -> Result<(), ControlError> {
    if orch_store::user_version(tx)? < 4 {
        return Ok(());
    }
    tx.execute(
        "UPDATE phase0_sessions SET countdown_deadline = ?1 WHERE countdown_deadline IS NOT NULL",
        [now + COUNTDOWN_S],
    )
    .map_err(StoreError::from)?;
    Ok(())
}

/// Lift an active stop or queue pause (`ActionParams::Resume`, DESIGN.md §26.4, §27.5).
///
/// - `scope = "all"`, `target = None`: clears any active full stop (`scope = "all"`) and any
///   active pause (`kv["paused"]`), while leaving narrower scoped stops (`card`, `vendor`,
///   `offering`, `repo`) in place.
/// - `scope = "repo"`, `target = Some(id)`: takes the repository as it was last seen for the new
///   baseline, and lifts the stop for its change.
/// - `scope = "card" | "vendor" | "offering"`, `target = Some(t)`: clears matching active stops
///   only.
///
/// # Errors
/// [`ControlError::BadRequest`] on invalid scope/target combinations or non-finite `now`,
/// [`ControlError::NotFound`] when nothing that the resume could lift is stopped, or a database
/// failure.
pub fn resume(
    tx: &Transaction<'_>,
    scope: &str,
    target: Option<&str>,
    now: f64,
) -> Result<Resumed, ControlError> {
    if !now.is_finite() {
        return Err(ControlError::BadRequest("now must be finite"));
    }
    if scope == "repo" {
        return resume_repository(tx, target, now);
    }
    let parsed_scope =
        StopScope::parse(scope).ok_or(ControlError::BadRequest("unknown resume scope"))?;
    match (parsed_scope, target) {
        (StopScope::All, None) => {
            let cleared_stops = store::clear_stop(tx, StopScope::All, None, now)?;
            let cleared_pause = pause_reason(tx)?.is_some();
            if cleared_pause {
                store::kv_set(tx, PAUSE_KV_KEY, &Value::Bool(false), now)?;
            }
            let woke = wake_stopped(tx, None, now)?;
            if cleared_stops == 0 && !cleared_pause && !woke {
                return Err(ControlError::NotFound);
            }
            if cleared_stops > 0 || cleared_pause {
                count_again(tx, now)?;
                let mut payload = Map::new();
                payload.insert("cleared_stops".to_owned(), json!(cleared_stops));
                payload.insert("cleared_pause".to_owned(), json!(cleared_pause));
                events::emit(
                    tx,
                    "resumed",
                    Level::Info,
                    &subjects_of("all"),
                    &payload,
                    now,
                )?;
            }
            Ok(Resumed {
                cleared_stops,
                cleared_pause,
            })
        }
        (StopScope::All, Some(_)) => Err(ControlError::BadRequest("a full resume names no target")),
        (_, None) => Err(ControlError::BadRequest("a scoped resume needs a target")),
        (StopScope::Vendor, Some(t)) if !STOP_VENDORS.contains(&t) => {
            Err(ControlError::BadRequest("unknown vendor"))
        }
        (other, Some(t)) => {
            if t.trim().is_empty() {
                return Err(ControlError::BadRequest("resume target must not be empty"));
            }
            let cleared_stops = store::clear_stop(tx, other, Some(t), now)?;
            let woke = other == StopScope::Card && wake_stopped(tx, Some(t), now)?;
            if cleared_stops == 0 && !woke {
                return Err(ControlError::NotFound);
            }
            if cleared_stops > 0 {
                let mut payload = Map::new();
                payload.insert("target".to_owned(), Value::String(t.to_owned()));
                events::emit(
                    tx,
                    "resumed",
                    Level::Info,
                    &subjects_of(other.as_str()),
                    &payload,
                    now,
                )?;
            }
            Ok(Resumed {
                cleared_stops,
                cleared_pause: false,
            })
        }
    }
}

fn resume_repository(
    tx: &Transaction<'_>,
    target: Option<&str>,
    now: f64,
) -> Result<Resumed, ControlError> {
    let repo = target.ok_or(ControlError::BadRequest("a scoped resume needs a target"))?;
    if repository_stop(tx)?.is_none_or(|v| v["repo"] != repo) {
        return Err(ControlError::NotFound);
    }
    accept_repository(tx, now)?;
    store::kv_set(tx, REPOSITORY_STOP_KV_KEY, &Value::Null, now)?;
    count_again(tx, now)?;
    let payload = Map::from_iter([("target".to_owned(), json!(repo))]);
    events::emit(
        tx,
        "resumed",
        Level::Info,
        &subjects_of("repo"),
        &payload,
        now,
    )?;
    Ok(Resumed {
        cleared_stops: 1,
        cleared_pause: false,
    })
}

/// Lift a lease-loss pause that interrupted no goal, once a screen is back: there is nothing
/// a recovery banner could name. `false` when another pause or a full stop is in force.
///
/// # Errors
/// As [`resume`].
pub(crate) fn lift_lease_loss_pause(tx: &Transaction<'_>, now: f64) -> Result<bool, ControlError> {
    if has_full_stop(tx)? || pause_reason(tx)?.as_deref() != Some(LEASE_LOST_PAUSE_REASON) {
        return Ok(false);
    }
    resume(tx, "all", None, now).map(|r| r.cleared_pause)
}

/// Outcome of [`recovery_resume`] (`ActionParams::RecoveryResume`, DESIGN.md §26.6, §27.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoveryResumeOutcome {
    /// Cleared the `lease_lost` pause for the listed goals while leaving any scoped stops intact.
    Resumed { goal_ids: Vec<String> },
    /// No `lease_lost` pause is active or a full stop takes precedence (stale recovery banner).
    Stale,
}

/// Resume work after a foreground lease-loss pause (`recovery_lease_lost.json`).
///
/// Validates that `goal_ids` is non-empty, unique, valid `Kind::Goal` IDs that exist in `goals`
/// as active goals, that the engine is paused specifically for `lease_lost`, and that no full
/// stop is active. Clears only `kv["paused"]` so any scoped card/vendor/offering stops stay
/// intact.
///
/// # Errors
/// [`ControlError::BadRequest`] on invalid `goal_ids` or non-finite `now`,
/// [`ControlError::NotFound`] if any goal does not exist, or database errors.
pub fn recovery_resume(
    tx: &Transaction<'_>,
    goal_ids: &[String],
    now: f64,
) -> Result<RecoveryResumeOutcome, ControlError> {
    if !now.is_finite() {
        return Err(ControlError::BadRequest("now must be finite"));
    }
    if goal_ids.is_empty() {
        return Err(ControlError::BadRequest("goal_ids must not be empty"));
    }
    let mut seen = HashSet::with_capacity(goal_ids.len());
    for gid in goal_ids {
        parse_canonical_id(gid, Some(Kind::Goal))
            .map_err(|_| ControlError::BadRequest("invalid goal_id"))?;
        if !seen.insert(gid.as_str()) {
            return Err(ControlError::BadRequest("duplicate goal_id"));
        }
    }
    for gid in goal_ids {
        let Some(goal) = read::get_goal(tx, gid)? else {
            return Err(ControlError::NotFound);
        };
        if goal.state != "active" {
            return Ok(RecoveryResumeOutcome::Stale);
        }
    }
    if has_full_stop(tx)? || pause_reason(tx)?.as_deref() != Some(LEASE_LOST_PAUSE_REASON) {
        return Ok(RecoveryResumeOutcome::Stale);
    }
    store::kv_set(tx, PAUSE_KV_KEY, &Value::Bool(false), now)?;
    count_again(tx, now)?;
    let mut payload = Map::new();
    payload.insert(
        "reason".to_owned(),
        Value::String(LEASE_LOST_PAUSE_REASON.to_owned()),
    );
    payload.insert("goal_ids".to_owned(), json!(goal_ids));
    events::emit(
        tx,
        "resumed",
        Level::Info,
        &subjects_of("all"),
        &payload,
        now,
    )?;
    Ok(RecoveryResumeOutcome::Resumed {
        goal_ids: goal_ids.to_vec(),
    })
}

/// Effect of applying a foreground `exit_choice` (`ActionParams::ExitChoice`, DESIGN.md §26.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitEffect {
    /// Keep workers running in background; caller releases the foreground lease.
    ContinueInBackground,
    /// Queue paused for human exit; running attempts finish, caller releases the lease.
    PausedForExit,
    /// Full stop recorded; caller ends running attempts under a full stop.
    StoppedAll,
}

/// Record the database effect of an explicit foreground `exit_choice` (`"background"`, `"pause"`,
/// or `"stop_all"`, matching `exit_foreground_busy.json`).
///
/// # Errors
/// [`ControlError::BadRequest`] on unknown choice or non-finite `now`, or database errors.
pub fn apply_exit_choice(
    tx: &Transaction<'_>,
    choice: &str,
    running: i64,
    now: f64,
) -> Result<ExitEffect, ControlError> {
    if !now.is_finite() {
        return Err(ControlError::BadRequest("now must be finite"));
    }
    match choice {
        "background" => Ok(ExitEffect::ContinueInBackground),
        "pause" => {
            let _ = pause_with_reason(tx, Some(HUMAN_STOP_REASON), now)?;
            Ok(ExitEffect::PausedForExit)
        }
        "stop_all" => {
            let _ = stop(tx, "all", None, running, now)?;
            Ok(ExitEffect::StoppedAll)
        }
        _ => Err(ControlError::BadRequest("unknown exit choice")),
    }
}

/// What a recorded stop covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stopped {
    pub scope: StopScope,
    pub target: Option<String>,
    /// The stop row (an identical active stop is reused).
    pub stop_id: i64,
}

/// The vendors a vendor stop may name: the reference's `control.schema.VENDORS`, and
/// `openai`, the vendor of the Codex adapter, which the port runs and the reference does not.
pub const STOP_VENDORS: &[&str] = &["anthropic", "google", "openai"];

/// Record a stop. As the reference checks a request before it stops anything
/// (`human.protocol._scope_target`), a full stop (`scope` "all") names no target and a
/// partial stop names one: a card or an offering that exists, or a vendor in
/// [`STOP_VENDORS`]. `running` is how many attempts are running, recorded in a full stop's
/// event.
///
/// # Errors
/// [`ControlError::BadRequest`] for an unknown scope, a full stop with a target, a partial
/// stop without one or an unknown vendor; [`ControlError::NotFound`] for a card or offering
/// that does not exist; or a database failure.
pub fn stop(
    tx: &Transaction<'_>,
    scope: &str,
    target: Option<&str>,
    running: i64,
    now: f64,
) -> Result<Stopped, ControlError> {
    let scope = StopScope::parse(scope).ok_or(ControlError::BadRequest("unknown stop scope"))?;
    let target = match (scope, target) {
        (StopScope::All, None) => None,
        (StopScope::All, Some(_)) => {
            return Err(ControlError::BadRequest("a full stop names no target"));
        }
        (_, None) => return Err(ControlError::BadRequest("a partial stop needs a target")),
        (StopScope::Vendor, Some(t)) if !STOP_VENDORS.contains(&t) => {
            return Err(ControlError::BadRequest("unknown vendor"));
        }
        (StopScope::Card, Some(t)) if read::get_card(tx, t)?.is_none() => {
            return Err(ControlError::NotFound);
        }
        (StopScope::Offering, Some(t)) if !read::offering_exists(tx, t)? => {
            return Err(ControlError::NotFound);
        }
        (_, Some(t)) => Some(t),
    };
    let (subjects, payload) = match target {
        None => (
            subjects_of("all"),
            json!({ "reason": HUMAN_STOP_REASON, "attempts": running }),
        ),
        Some(t) => (subjects_of(scope.as_str()), json!({ "target": t })),
    };
    // A stop already in force is the same stop: the stop-request file and the screen's
    // request for one full stop both reach here, and it is recorded once (§11.2).
    let again = read::active_stops(tx)?
        .iter()
        .any(|s| s.scope == scope.as_str() && s.target.as_deref() == target);
    let stop_id = store::add_stop(tx, scope, target, now)?;
    let Value::Object(payload) = payload else {
        unreachable!("a JSON object literal")
    };
    if !again {
        events::emit(tx, "stopped", Level::Warn, &subjects, &payload, now)?;
    }
    Ok(Stopped {
        scope,
        target: target.map(str::to_string),
        stop_id,
    })
}

fn subjects_of(scope: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("scope".to_string(), scope.to_string())])
}

/// The stop-request file the socket writes when the main loop does not record a full stop
/// within [`STOP_ANSWER_S`]: created only if absent (`O_EXCL`), never through a symlink,
/// mode 0600, holding `stop <unix time>`. Returns `false` when the file was already there.
///
/// # Errors
/// Any other I/O failure.
pub fn write_stop_file(path: &Path, now: f64) -> io::Result<bool> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path);
    let mut file = match file {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => return Err(e),
    };
    file.write_all(format!("stop {now:.0}\n").as_bytes())?;
    Ok(true)
}

pub(crate) fn message(key: MessageKey) -> MessageRef {
    MessageRef {
        key,
        args: BTreeMap::new(),
        text_args: BTreeMap::new(),
    }
}

/// A `rejected` answer with the error `code` and its sentence's key.
pub(crate) fn rejected(request_id: String, code: &str, key: MessageKey) -> ActionResponse {
    ActionResponse {
        request_id,
        status: ActionStatus::Rejected,
        receipt: None,
        error: Some(ActionError {
            code: code.to_string(),
            message: message(key),
        }),
        challenge: None,
        effects: Vec::new(),
        result: None,
    }
}

/// A `done` answer with no result.
pub(crate) fn done(request_id: String) -> ActionResponse {
    ActionResponse {
        request_id,
        status: ActionStatus::Done,
        receipt: None,
        error: None,
        challenge: None,
        effects: Vec::new(),
        result: None,
    }
}

/// A `stale` answer (e.g. a recovery banner whose `lease_lost` pause was already cleared or
/// superseded by a full stop).
pub(crate) fn stale(request_id: String) -> ActionResponse {
    ActionResponse {
        request_id,
        status: ActionStatus::Stale,
        receipt: None,
        error: None,
        challenge: None,
        effects: Vec::new(),
        result: None,
    }
}

/// Whether the request's own target agrees with its parameters, as the screen checks it
/// (`orch-tui` `link::validate::scoped_target`): a full stop, a pause, and a vendor or
/// offering stop/resume have no target of their own, and a card stop/resume's is that same card.
fn request_target_agrees(req: &ActionRequest) -> bool {
    match (&req.target, &req.params) {
        (None, _) => true,
        (
            Some(t),
            ActionParams::Stop {
                scope,
                target: Some(id),
            }
            | ActionParams::Resume {
                scope,
                target: Some(id),
            },
        ) => {
            t.id == *id
                && match scope.as_str() {
                    "card" => t.kind == Kind::Card,
                    "repo" => t.kind == Kind::Repo,
                    _ => false,
                }
        }
        (Some(_), _) => false,
    }
}

/// Whether a `resume` request has a syntactically valid scope, target, and `expect` shape.
pub(crate) fn resume_request_valid(req: &ActionRequest) -> bool {
    let ActionParams::Resume { scope, target } = &req.params else {
        return false;
    };
    if !request_target_agrees(req)
        || req.expect.blueprint.is_some()
        || req.expect.merge_id.is_some()
    {
        return false;
    }
    if scope == "repo" {
        // It names the row that showed what changed (§27.4).
        return target.is_some() && req.item_id.is_some() && req.expect.item_version.is_some();
    }
    let Some(parsed) = StopScope::parse(scope) else {
        return false;
    };
    match (parsed, target.as_deref()) {
        (StopScope::All, None) => true,
        (StopScope::Vendor, Some(v)) => STOP_VENDORS.contains(&v),
        (StopScope::Card | StopScope::Offering, Some(t)) => !t.trim().is_empty(),
        _ => false,
    }
}

fn session_action_shape_valid(req: &ActionRequest) -> bool {
    req.item_id.is_none()
        && req.target.is_none()
        && req.expect.item_version.is_none()
        && req.expect.blueprint.is_none()
        && req.expect.merge_id.is_none()
}

/// Answer a `stop`, `pause`, `resume`, `recovery_resume`, or `exit_choice` action on `conn`,
/// in one `BEGIN IMMEDIATE` transaction. `None` for any other action. A refused request is a
/// `rejected` answer (`bad_request` or `not_found`) or `stale` for an outdated recovery banner;
/// a database failure is an error for the socket to answer `internal`.
///
/// # Errors
/// A database failure.
pub fn act(
    conn: &mut Connection,
    req: &ActionRequest,
    running: i64,
    now: f64,
) -> Option<Result<ActionResponse, ControlError>> {
    let id = req.request_id.clone();
    if matches!(
        req.params,
        ActionParams::Pause { .. } | ActionParams::Stop { .. } | ActionParams::Resume { .. }
    ) && !request_target_agrees(req)
    {
        return Some(Ok(rejected(id, "bad_request", MessageKey::ErrorBadRequest)));
    }
    // A refused control action must leave nothing behind, so the transaction is rolled back on it.
    let mut refused = None;
    let mut is_stale = false;
    let outcome = match &req.params {
        // The reference's pause takes no arguments: it pauses the whole queue, which an
        // action writes as scope "all" with no target. Anything narrower is refused rather
        // than taken for a pause of everything.
        ActionParams::Pause { scope, target } if scope != "all" || target.is_some() => {
            return Some(Ok(rejected(id, "bad_request", MessageKey::ErrorBadRequest)));
        }
        ActionParams::Pause { .. } => orch_store::write(conn, |tx| {
            pause(tx, now)
                .map(|_| ())
                .or_else(|e| keep(&mut refused, e))
        }),
        ActionParams::Stop { scope, target } => orch_store::write(conn, |tx| {
            stop(tx, scope, target.as_deref(), running, now)
                .map(|_| ())
                .or_else(|e| keep(&mut refused, e))
        }),
        ActionParams::Resume { scope, target } => {
            if !resume_request_valid(req) {
                return Some(Ok(rejected(id, "bad_request", MessageKey::ErrorBadRequest)));
            }
            orch_store::write(conn, |tx| {
                resume(tx, scope, target.as_deref(), now)
                    .map(|_| ())
                    .or_else(|e| keep(&mut refused, e))
            })
        }
        ActionParams::RecoveryResume { goal_ids } => {
            if !session_action_shape_valid(req) {
                return Some(Ok(rejected(id, "bad_request", MessageKey::ErrorBadRequest)));
            }
            orch_store::write(conn, |tx| match recovery_resume(tx, goal_ids, now) {
                Ok(RecoveryResumeOutcome::Resumed { .. }) => Ok(()),
                Ok(RecoveryResumeOutcome::Stale) => {
                    is_stale = true;
                    Ok(())
                }
                Err(e) => keep(&mut refused, e),
            })
        }
        ActionParams::ExitChoice { choice } => {
            if !session_action_shape_valid(req) {
                return Some(Ok(rejected(id, "bad_request", MessageKey::ErrorBadRequest)));
            }
            orch_store::write(conn, |tx| {
                apply_exit_choice(tx, choice, running, now)
                    .map(|_| ())
                    .or_else(|e| keep(&mut refused, e))
            })
        }
        _ => return None,
    };
    Some(match (outcome, refused) {
        (Ok(()), _) if is_stale => Ok(stale(id)),
        (Ok(()), _) => Ok(done(id)),
        (Err(_), Some(ControlError::NotFound)) => {
            Ok(rejected(id, "not_found", MessageKey::ErrorNotFound))
        }
        // An unknown scope, a target where none or another belongs, or a target the event
        // log refuses (not ASCII, or not a name).
        (Err(_), Some(ControlError::BadRequest(_) | ControlError::Emit(_))) => {
            Ok(rejected(id, "bad_request", MessageKey::ErrorBadRequest))
        }
        (Err(_), Some(e)) => Err(e),
        (Err(e), None) => Err(ControlError::Store(e)),
    })
}

/// Keep a refusal and fail the transaction so that it rolls back.
fn keep(slot: &mut Option<ControlError>, e: ControlError) -> Result<(), StoreError> {
    let out = match &e {
        ControlError::Store(_) => Err(StoreError::Invalid("stop or pause failed")),
        _ => Err(StoreError::Invalid("stop or pause refused")),
    };
    *slot = Some(e);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_contract::{ActionKind, Expect, TargetRef};

    fn db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut conn = orch_store::open(dir.path().join("orch.db")).expect("open");
        orch_store::migrate(&mut conn).expect("migrate");
        (dir, conn)
    }

    fn request(params: ActionParams) -> ActionRequest {
        ActionRequest {
            request_id: "r1".to_string(),
            action: params.action(),
            item_id: None,
            target: None,
            params,
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        }
    }

    fn stop_req(scope: &str, target: Option<&str>) -> ActionRequest {
        request(ActionParams::Stop {
            scope: scope.to_string(),
            target: target.map(str::to_string),
        })
    }

    fn events(conn: &Connection) -> Vec<(String, String, String, String)> {
        let mut st = conn
            .prepare("SELECT kind, level, subject_ids, payload FROM events ORDER BY n")
            .expect("prepare");
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .expect("query")
            .map(|r| r.expect("row"))
            .collect()
    }

    fn stops(conn: &Connection) -> Vec<(String, Option<String>)> {
        read::active_stops(conn)
            .expect("stops")
            .into_iter()
            .map(|s| (s.scope, s.target))
            .collect()
    }

    fn add_offering(conn: &Connection, id: &str) {
        conn.execute(
            "INSERT INTO offerings(id, harness, route, model_alias, model, model_vendor, \
             limit_owner, updated_at) VALUES (?, 'claude', 'r', 'a', 'm', 'v', 'o', 1.0)",
            [id],
        )
        .expect("offering");
    }

    #[test]
    fn a_request_target_names_the_same_card_or_nothing() {
        let (_d, mut conn) = db();
        add_offering(&conn, "claude-opus");
        let card = |id: &str| TargetRef {
            kind: Kind::Card,
            id: id.to_string(),
        };
        let pause = |target: Option<&str>| ActionParams::Pause {
            scope: "all".into(),
            target: target.map(str::to_string),
        };
        let stop = |scope: &str, target: Option<&str>| ActionParams::Stop {
            scope: scope.into(),
            target: target.map(str::to_string),
        };
        // The card's id, but not as a card.
        let goal = TargetRef {
            kind: Kind::Goal,
            id: "C00001".into(),
        };
        let cases = [
            (stop("all", None), card("C00001"), "bad_request"),
            (pause(None), card("C00001"), "bad_request"),
            (
                stop("vendor", Some("openai")),
                card("C00001"),
                "bad_request",
            ),
            // Even a target that spells the vendor: only a card stop has one.
            (
                stop("vendor", Some("openai")),
                card("openai"),
                "bad_request",
            ),
            (
                stop("offering", Some("claude-opus")),
                card("C00001"),
                "bad_request",
            ),
            (stop("card", Some("C00001")), card("C00002"), "bad_request"),
            (stop("card", Some("C00001")), goal, "bad_request"),
            // The same card passes this check and is then looked up.
            (stop("card", Some("C00001")), card("C00001"), "not_found"),
        ];
        for (params, target, code) in cases {
            let mut req = request(params);
            req.target = Some(target);
            let out = act(&mut conn, &req, 0, 3.0)
                .expect("handled")
                .expect("answered");
            assert_eq!(out.status, ActionStatus::Rejected, "{req:?}");
            assert_eq!(out.error.expect("error").code, code, "{req:?}");
        }
        assert!(stops(&conn).is_empty());
        assert!(events(&conn).is_empty());
        assert!(!paused(&conn).expect("paused"));
    }

    #[test]
    fn a_pause_narrower_than_the_queue_is_refused() {
        let (_d, mut conn) = db();
        for (scope, target) in [
            ("card", Some("C00001")),
            ("card", None),
            ("vendor", Some("openai")),
            ("all", Some("C00001")),
            ("", None),
        ] {
            let out = act(
                &mut conn,
                &request(ActionParams::Pause {
                    scope: scope.into(),
                    target: target.map(str::to_string),
                }),
                0,
                10.0,
            )
            .expect("handled")
            .expect("answered");
            assert_eq!(out.status, ActionStatus::Rejected, "{scope} {target:?}");
            assert_eq!(out.error.expect("error").code, "bad_request");
        }
        assert!(!paused(&conn).expect("paused"));
        assert!(events(&conn).is_empty());
    }

    #[test]
    fn pause_sets_the_key_once_and_records_one_event() {
        let (_d, mut conn) = db();
        assert!(!paused(&conn).expect("paused"));
        for _ in 0..2 {
            let out = act(
                &mut conn,
                &request(ActionParams::Pause {
                    scope: "all".into(),
                    target: None,
                }),
                0,
                10.0,
            )
            .expect("handled")
            .expect("ok");
            assert_eq!(out.status, ActionStatus::Done);
        }
        assert!(paused(&conn).expect("paused"));
        assert_eq!(
            read::kv_get(&conn, PAUSE_KV_KEY).expect("kv"),
            Some(json!({"since": 10.0}))
        );
        let ev = events(&conn);
        assert_eq!(ev.len(), 1);
        assert_eq!(
            (ev[0].0.as_str(), ev[0].1.as_str(), ev[0].3.as_str()),
            ("paused", "info", "{}")
        );
    }

    #[test]
    fn a_false_pause_value_is_not_paused() {
        let (_d, mut conn) = db();
        for v in [
            json!(null),
            json!(false),
            json!(0),
            json!(""),
            json!({}),
            json!([]),
        ] {
            orch_store::write(&mut conn, |tx| store::kv_set(tx, PAUSE_KV_KEY, &v, 1.0))
                .expect("kv");
            assert!(!paused(&conn).expect("paused"), "{v}");
        }
        orch_store::write(&mut conn, |tx| {
            store::kv_set(tx, PAUSE_KV_KEY, &json!(1), 1.0)
        })
        .expect("kv");
        assert!(paused(&conn).expect("paused"));
    }

    #[test]
    fn stop_all_records_the_reason_key_and_the_running_count() {
        let (_d, mut conn) = db();
        // As the reference's request check: a full stop names no target, and a refused one
        // records nothing.
        for target in ["C00001", "", "openai"] {
            let out = act(&mut conn, &stop_req("all", Some(target)), 3, 4.0)
                .expect("handled")
                .expect("answered");
            assert_eq!(out.status, ActionStatus::Rejected, "{target:?}");
            assert_eq!(out.error.expect("error").code, "bad_request");
        }
        assert!(stops(&conn).is_empty());
        assert!(events(&conn).is_empty());
        let out = act(&mut conn, &stop_req("all", None), 3, 5.0)
            .expect("handled")
            .expect("ok");
        assert_eq!(out.status, ActionStatus::Done);
        assert_eq!(stops(&conn), vec![("all".to_string(), None)]);
        let ev = events(&conn);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].0, "stopped");
        assert_eq!(ev[0].1, "warn");
        assert_eq!(ev[0].2, r#"{"scope":"all"}"#);
        assert_eq!(ev[0].3, r#"{"attempts":3,"reason":"human"}"#);
        // A second full stop is the same stop: it reuses the row and is not told again.
        act(&mut conn, &stop_req("all", None), 0, 6.0)
            .expect("handled")
            .expect("ok");
        assert_eq!(stops(&conn).len(), 1);
        assert_eq!(events(&conn).len(), 1);
    }

    #[test]
    fn partial_stops_check_their_target() {
        let (_d, mut conn) = db();
        add_offering(&conn, "claude-opus");
        let cases = [
            ("card", Some("c-00001"), Some("not_found")),
            ("card", None, Some("bad_request")),
            ("offering", Some("nope"), Some("not_found")),
            ("offering", None, Some("bad_request")),
            ("vendor", None, Some("bad_request")),
            ("galaxy", Some("x"), Some("bad_request")),
            ("vendor", Some("caf\u{e9}"), Some("bad_request")),
            ("vendor", Some(""), Some("bad_request")),
            ("vendor", Some("unknown-vendor"), Some("bad_request")),
            ("vendor", Some("Anthropic"), Some("bad_request")),
            ("offering", Some("claude-opus"), None),
            ("vendor", Some("openai"), None),
            ("vendor", Some("anthropic"), None),
            ("vendor", Some("google"), None),
        ];
        for (scope, target, want) in cases {
            let out = act(&mut conn, &stop_req(scope, target), 0, 7.0)
                .expect("handled")
                .expect("answered");
            match want {
                Some(code) => {
                    assert_eq!(out.status, ActionStatus::Rejected, "{scope} {target:?}");
                    assert_eq!(out.error.expect("error").code, code, "{scope} {target:?}");
                }
                None => assert_eq!(out.status, ActionStatus::Done, "{scope} {target:?}"),
            }
        }
        // Refused stops leave no row and use no event number.
        assert_eq!(
            stops(&conn),
            vec![
                ("offering".to_string(), Some("claude-opus".to_string())),
                ("vendor".to_string(), Some("openai".to_string())),
                ("vendor".to_string(), Some("anthropic".to_string())),
                ("vendor".to_string(), Some("google".to_string())),
            ]
        );
        let ev = events(&conn);
        assert_eq!(ev.len(), 4);
        assert_eq!(ev[0].2, r#"{"scope":"offering"}"#);
        assert_eq!(ev[0].3, r#"{"target":"claude-opus"}"#);
        let last: i64 = conn
            .query_row("SELECT last FROM id_counters WHERE kind = 'E'", [], |r| {
                r.get(0)
            })
            .expect("counter");
        assert_eq!(last, 4);
    }

    /// A resume that had nothing to lift does not read as one that did (§11.2).
    #[test]
    fn a_scoped_resume_without_its_stop_is_not_found() {
        let (_d, mut conn) = db();
        seed_goal_and_card(&mut conn);
        add_offering(&conn, "claude-opus");
        let answer = |conn: &mut Connection, params: ActionParams| {
            let out = act(conn, &request(params), 0, 7.0);
            let out = out.expect("handled").expect("answered");
            (out.status, out.error.map(|e| e.code))
        };
        let resume = |scope: &str, target: Option<&str>| ActionParams::Resume {
            scope: scope.into(),
            target: target.map(str::to_owned),
        };
        let done = (ActionStatus::Done, None);
        let not_found = (ActionStatus::Rejected, Some("not_found".to_owned()));
        for (scope, target) in [
            ("card", "C00001"),
            ("card", "C99999"),
            ("offering", "claude-opus"),
            ("offering", "nothing"),
            ("vendor", "openai"),
        ] {
            let out = answer(&mut conn, resume(scope, Some(target)));
            assert_eq!(out, not_found, "{scope} {target}");
        }
        let stop = stop_req("vendor", Some("openai")).params;
        assert_eq!(answer(&mut conn, stop), done);
        assert_eq!(answer(&mut conn, resume("vendor", Some("openai"))), done);
        assert_eq!(
            answer(&mut conn, resume("vendor", Some("openai"))),
            not_found
        );
        // A card that another stop ended waits again though no stop names it.
        conn.execute("UPDATE cards SET state = 'stopped'", [])
            .unwrap();
        assert_eq!(answer(&mut conn, resume("card", Some("C00001"))), done);
        let state: String = conn
            .query_row("SELECT state FROM cards", [], |r| r.get(0))
            .unwrap();
        assert_eq!(state, "waiting");
        // The whole queue goes on once, whatever held it.
        let pause = ActionParams::Pause {
            scope: "all".into(),
            target: None,
        };
        assert_eq!(answer(&mut conn, pause), done);
        assert_eq!(answer(&mut conn, resume("all", None)), done);
        assert_eq!(answer(&mut conn, resume("all", None)), not_found);
    }

    #[test]
    fn other_actions_are_not_handled() {
        let (_d, mut conn) = db();
        let req = request(ActionParams::GoalFollowup {
            goal_id: "G1".into(),
        });
        assert_eq!(req.action, ActionKind::GoalFollowup);
        assert!(act(&mut conn, &req, 0, 1.0).is_none());
    }

    #[test]
    fn the_stop_file_is_created_once_private_and_never_through_a_link() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("stop_request");
        assert!(write_stop_file(&path, 1234.6).expect("write"));
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "stop 1235\n");
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!write_stop_file(&path, 9.0).expect("again"));
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "stop 1235\n");

        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), &link).expect("symlink");
        // O_EXCL refuses an existing name, a dangling link included.
        assert!(!write_stop_file(&link, 1.0).expect("link"));
        assert!(!dir.path().join("elsewhere").exists());
    }

    fn seed_goal_and_card(conn: &mut Connection) {
        orch_store::write(conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', '/tmp/src', '/tmp/can', 'main', 1.0)",
                [],
            )?;
            orch_store::work::insert_goal(
                tx,
                &orch_store::work::NewGoal {
                    id: "G1",
                    repo_id: "R1",
                    prompt: "test goal",
                    state: "active",
                    milestone: None,
                    allowed_effects: &[],
                    created_at: Some(1.0),
                },
                1.0,
            )?;
            orch_store::work::insert_lineage(tx, "L1", "R1", &[], &[], 1.0)?;
            let spec = json!({});
            orch_store::work::insert_cards(
                tx,
                &[orch_store::work::NewCard {
                    id: "C00001",
                    goal_id: "G1",
                    repo_id: "R1",
                    lineage_id: "L1",
                    slug: "card-1",
                    kind: "build",
                    spec: &spec,
                    depends_on: &[],
                    state: "queued",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: None,
                    hold_kind: None,
                    created_at: Some(1.0),
                }],
                1.0,
            )
        })
        .unwrap();
    }

    #[test]
    fn resume_wakes_the_cards_a_stop_ended_unless_another_stop_covers_them() {
        let (_d, mut conn) = db();
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, created_at, updated_at)
               VALUES ('C00001', 'G1', 'R1', 'L1', 'a', 'build', '{}', 'stopped', 1, 1),
                      ('C00002', 'G1', 'R1', 'L2', 'b', 'build', '{}', 'stopped', 1, 1),
                      ('C00003', 'G1', 'R1', 'L3', 'c', 'build', '{}', 'held', 1, 1);",
        )
        .unwrap();
        let stop = |conn: &mut Connection, scope: &str, target: Option<&str>| {
            orch_store::write(conn, |tx| {
                store::add_stop(tx, StopScope::parse(scope).unwrap(), target, 2.0).map(|_| ())
            })
            .unwrap();
        };
        let lift = |conn: &mut Connection, scope: &str, target: Option<&str>| {
            orch_store::write(conn, |tx| Ok(resume(tx, scope, target, 3.0).unwrap())).unwrap();
            let mut states = conn.prepare("SELECT state FROM cards ORDER BY id").unwrap();
            let states = states.query_map([], |r| r.get(0)).unwrap();
            states.collect::<Result<Vec<String>, _>>().unwrap()
        };
        stop(&mut conn, "all", None);
        stop(&mut conn, "card", Some("C00002"));
        // The full stop still covers it.
        assert_eq!(
            lift(&mut conn, "card", Some("C00002")),
            ["stopped", "stopped", "held"]
        );
        stop(&mut conn, "card", Some("C00002"));
        assert_eq!(lift(&mut conn, "all", None), ["waiting", "stopped", "held"]);
        assert_eq!(
            lift(&mut conn, "card", Some("C00002")),
            ["waiting", "waiting", "held"]
        );
        let woken = events(&conn).into_iter().filter(|e| e.0 == "card_state");
        assert_eq!(woken.count(), 2);
    }

    #[test]
    fn resume_clears_full_stop_and_pause_without_disturbing_scoped_stops() {
        let (_d, mut conn) = db();
        seed_goal_and_card(&mut conn);
        orch_store::write(&mut conn, |tx| {
            let _ = stop(tx, "all", None, 2, 10.0).unwrap();
            let _ = stop(tx, "card", Some("C00001"), 0, 11.0).unwrap();
            let _ = pause(tx, 12.0).unwrap();
            Ok(())
        })
        .unwrap();
        assert!(has_full_stop(&conn).unwrap());
        assert_eq!(pause_reason(&conn).unwrap().as_deref(), Some("human"));

        // Full resume clears full stop + pause, leaving the card stop active.
        let r =
            orch_store::write(&mut conn, |tx| Ok(resume(tx, "all", None, 20.0).unwrap())).unwrap();
        assert_eq!(
            r,
            Resumed {
                cleared_stops: 1,
                cleared_pause: true,
            }
        );
        assert!(!has_full_stop(&conn).unwrap());
        assert!(!paused(&conn).unwrap());
        assert_eq!(
            stops(&conn),
            vec![("card".to_owned(), Some("C00001".to_owned()))]
        );

        // Scoped resume clears only the card stop.
        let r2 = orch_store::write(&mut conn, |tx| {
            Ok(resume(tx, "card", Some("C00001"), 21.0).unwrap())
        })
        .unwrap();
        assert_eq!(
            r2,
            Resumed {
                cleared_stops: 1,
                cleared_pause: false,
            }
        );
        assert!(stops(&conn).is_empty());
    }

    #[test]
    fn recovery_resume_clears_lease_lost_pause_respects_full_stop_and_keeps_card_stop() {
        let (_d, mut conn) = db();
        seed_goal_and_card(&mut conn);
        orch_store::write(&mut conn, |tx| {
            assert!(pause_for_lease_loss(tx, 10.0).unwrap());
            let _ = stop(tx, "card", Some("C00001"), 0, 11.0).unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(pause_reason(&conn).unwrap().as_deref(), Some("lease_lost"));

        // Full stop takes precedence over recovery_resume -> Stale.
        orch_store::write(&mut conn, |tx| {
            let _ = stop(tx, "all", None, 1, 12.0).unwrap();
            let res = recovery_resume(tx, &["G1".to_owned()], 13.0).unwrap();
            assert_eq!(res, RecoveryResumeOutcome::Stale);
            let _ = store::clear_stop(tx, StopScope::All, None, 14.0)?;
            Ok(())
        })
        .unwrap();

        // Once full stop is cleared, recovery_resume clears lease_lost pause and keeps C00001 stopped.
        let out = orch_store::write(&mut conn, |tx| {
            Ok(recovery_resume(tx, &["G1".to_owned()], 15.0).unwrap())
        })
        .unwrap();
        assert_eq!(
            out,
            RecoveryResumeOutcome::Resumed {
                goal_ids: vec!["G1".to_owned()]
            }
        );
        assert!(!paused(&conn).unwrap());
        assert_eq!(
            stops(&conn),
            vec![("card".to_owned(), Some("C00001".to_owned()))]
        );

        // Second recovery_resume is Stale.
        let again = orch_store::write(&mut conn, |tx| {
            Ok(recovery_resume(tx, &["G1".to_owned()], 16.0).unwrap())
        })
        .unwrap();
        assert_eq!(again, RecoveryResumeOutcome::Stale);
    }

    /// A hold does not use up the time a person has to stop a plan or a design (§24.3).
    #[test]
    fn a_countdown_begins_again_when_the_queue_goes_on() {
        type Hold = fn(&Transaction<'_>);
        type Lift = fn(&Transaction<'_>, f64) -> bool;
        let lift_all: Lift = |tx, now| resume(tx, "all", None, now).expect("resume").any();
        let holds: [(&str, Hold, Lift); 5] = [
            (
                "pause",
                |tx| assert!(pause(tx, 10.0).expect("pause")),
                lift_all,
            ),
            (
                "full stop",
                |tx| drop(stop(tx, "all", None, 0, 10.0).expect("stop")),
                lift_all,
            ),
            (
                "lost screen",
                |tx| assert!(pause_for_lease_loss(tx, 10.0).expect("pause")),
                |tx, now| lift_lease_loss_pause(tx, now).expect("lift"),
            ),
            (
                "lost screen, by its banner",
                |tx| assert!(pause_for_lease_loss(tx, 10.0).expect("pause")),
                |tx, now| {
                    let goals = ["G1".to_owned()];
                    let done = recovery_resume(tx, &goals, now).expect("resume");
                    matches!(done, RecoveryResumeOutcome::Resumed { .. })
                },
            ),
            (
                "changed repository",
                |tx| {
                    let seen = json!({"config": "sha256:new"});
                    let changes = ["config: changed".to_owned()];
                    assert!(stop_for_repository(tx, "R1", &changes, Some(&seen), 10.0).unwrap());
                },
                |tx, now| {
                    let done = resume(tx, "repo", Some("R1"), now);
                    done.expect("resume").any()
                },
            ),
        ];
        for (name, hold, lift) in holds {
            // One that ran out in the hold, one with a little left, one a person stopped.
            for (deadline, after) in [
                (Some(25.0), Some(70.0)),
                (Some(55.0), Some(70.0)),
                (None, None),
            ] {
                let (_d, mut conn) = db();
                seed_goal_and_card(&mut conn);
                let left = orch_store::write(&mut conn, |tx| {
                    let row = orch_store::v4::Phase0SessionRow {
                        goal_id: "G1".into(),
                        questions: Vec::new(),
                        attachments: Vec::new(),
                        folder: json!({"path_display": "~/notes", "kind": "empty"}),
                        prepare: None,
                        plan: None,
                        pins: BTreeMap::new(),
                        failure: None,
                        countdown_purpose: Some("launch".into()),
                        countdown_deadline: deadline,
                        updated_at: 5.0,
                    };
                    orch_store::v4::upsert_phase0_session(tx, &row)?;
                    hold(tx);
                    assert!(lift(tx, 50.0), "{name}");
                    let row = orch_store::v4::get_phase0_session(tx, "G1")?.expect("session");
                    assert!((row.updated_at - 5.0).abs() < f64::EPSILON, "{name}");
                    Ok(row.countdown_deadline)
                })
                .expect("write");
                assert_eq!(left, after, "{name}, {deadline:?}");
            }
        }
    }

    #[test]
    fn a_resume_of_one_card_leaves_the_countdowns() {
        let (_d, mut conn) = db();
        seed_goal_and_card(&mut conn);
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO phase0_sessions (goal_id, folder_json, countdown_purpose, \
                 countdown_deadline, updated_at) VALUES ('G1', '{}', 'launch', 55.0, 5.0)",
                [],
            )?;
            let _ = stop(tx, "card", Some("C00001"), 0, 10.0).expect("stop");
            assert!(
                resume(tx, "card", Some("C00001"), 50.0)
                    .expect("resume")
                    .any()
            );
            let row = orch_store::v4::get_phase0_session(tx, "G1")?.expect("session");
            assert_eq!(row.countdown_deadline, Some(55.0));
            Ok(())
        })
        .expect("write");
    }

    #[test]
    fn apply_exit_choice_handles_background_pause_and_stop_all() {
        let (_d, mut conn) = db();
        let bg = orch_store::write(&mut conn, |tx| {
            Ok(apply_exit_choice(tx, "background", 2, 10.0).unwrap())
        })
        .unwrap();
        assert_eq!(bg, ExitEffect::ContinueInBackground);
        assert!(!paused(&conn).unwrap());
        assert!(stops(&conn).is_empty());

        let pz = orch_store::write(&mut conn, |tx| {
            Ok(apply_exit_choice(tx, "pause", 2, 11.0).unwrap())
        })
        .unwrap();
        assert_eq!(pz, ExitEffect::PausedForExit);
        assert!(paused(&conn).unwrap());
        assert!(stops(&conn).is_empty());

        let sa = orch_store::write(&mut conn, |tx| {
            Ok(apply_exit_choice(tx, "stop_all", 2, 12.0).unwrap())
        })
        .unwrap();
        assert_eq!(sa, ExitEffect::StoppedAll);
        assert!(has_full_stop(&conn).unwrap());
    }

    #[test]
    fn explicit_human_pause_upgrades_lease_lost_blocks_recovery_resume_and_deduplicates_events() {
        // Case 1: lease_lost -> apply_exit_choice("pause") upgrades reason to human and blocks recovery_resume.
        let (_d1, mut c1) = db();
        seed_goal_and_card(&mut c1);
        orch_store::write(&mut c1, |tx| {
            assert!(pause_for_lease_loss(tx, 10.0).unwrap());
            // Repeating lease_lost does not emit a duplicate event.
            assert!(!pause_for_lease_loss(tx, 10.5).unwrap());
            assert_eq!(
                apply_exit_choice(tx, "pause", 0, 11.0).unwrap(),
                ExitEffect::PausedForExit
            );
            // Repeating exit pause does not emit a duplicate event.
            assert_eq!(
                apply_exit_choice(tx, "pause", 0, 11.5).unwrap(),
                ExitEffect::PausedForExit
            );
            Ok(())
        })
        .unwrap();
        assert_eq!(pause_reason(&c1).unwrap().as_deref(), Some("human"));
        assert_eq!(events(&c1).len(), 2);
        let stale = orch_store::write(&mut c1, |tx| {
            Ok(recovery_resume(tx, &["G1".to_owned()], 12.0).unwrap())
        })
        .unwrap();
        assert_eq!(stale, RecoveryResumeOutcome::Stale);
        assert!(paused(&c1).unwrap());

        // Case 2: lease_lost -> plain pause(tx, ...) upgrades reason to human and blocks recovery_resume.
        let (_d2, mut c2) = db();
        seed_goal_and_card(&mut c2);
        orch_store::write(&mut c2, |tx| {
            assert!(pause_for_lease_loss(tx, 10.0).unwrap());
            assert!(pause(tx, 11.0).unwrap());
            assert!(!pause(tx, 11.5).unwrap());
            Ok(())
        })
        .unwrap();
        assert_eq!(pause_reason(&c2).unwrap().as_deref(), Some("human"));
        assert_eq!(events(&c2).len(), 2);
        let stale2 = orch_store::write(&mut c2, |tx| {
            Ok(recovery_resume(tx, &["G1".to_owned()], 12.0).unwrap())
        })
        .unwrap();
        assert_eq!(stale2, RecoveryResumeOutcome::Stale);
        assert!(paused(&c2).unwrap());

        // Case 3: reverse order (human pause -> pause_for_lease_loss) keeps human reason with no duplicate event.
        let (_d3, mut c3) = db();
        seed_goal_and_card(&mut c3);
        orch_store::write(&mut c3, |tx| {
            assert!(pause(tx, 10.0).unwrap());
            assert!(!pause_for_lease_loss(tx, 11.0).unwrap());
            Ok(())
        })
        .unwrap();
        assert_eq!(pause_reason(&c3).unwrap().as_deref(), Some("human"));
        assert_eq!(events(&c3).len(), 1);
        let stale3 = orch_store::write(&mut c3, |tx| {
            Ok(recovery_resume(tx, &["G1".to_owned()], 12.0).unwrap())
        })
        .unwrap();
        assert_eq!(stale3, RecoveryResumeOutcome::Stale);
    }

    #[test]
    fn a_stop_for_a_changed_repository_outlives_every_resume_but_its_own() {
        let (_dir, mut conn) = db();
        let seen = json!({ "config": "sha256:new" });
        let changes = ["config: changed".to_owned()];
        let stop_for_it = |conn: &mut Connection, now| {
            orch_store::write(conn, |tx| {
                Ok(stop_for_repository(tx, "R1", &changes, Some(&seen), now).expect("stop"))
            })
            .expect("write")
        };
        let act_on = |conn: &mut Connection, run: &dyn Fn(&Transaction<'_>)| {
            orch_store::write(conn, |tx| {
                run(tx);
                Ok(())
            })
            .expect("write");
        };
        act_on(&mut conn, &|tx| {
            pause_for_lease_loss(tx, 1.0).expect("pause");
        });
        assert!(stop_for_it(&mut conn, 2.0));
        assert!(!stop_for_it(&mut conn, 3.0), "the same look writes nothing");
        // Each other stop and pause comes and goes beside it.
        act_on(&mut conn, &|tx| {
            assert!(lift_lease_loss_pause(tx, 4.0).expect("lift"));
            assert_eq!(pause_reason(tx).expect("read"), None);
            assert!(pause(tx, 5.0).expect("pause"));
            stop(tx, "all", None, 0, 5.0).expect("stop");
            let lifted = resume(tx, "all", None, 6.0).expect("resume");
            assert_eq!((lifted.cleared_stops, lifted.cleared_pause), (1, true));
            assert!(matches!(
                resume(tx, "all", None, 6.0),
                Err(ControlError::NotFound)
            ));
        });
        assert!(repository_changed(&conn).expect("read") && paused(&conn).expect("read"));
        let accepted = |conn: &Connection| read::kv_get(conn, &integrity_key("R1")).expect("read");
        assert_eq!(accepted(&conn), None);
        act_on(&mut conn, &|tx| {
            assert!(matches!(
                resume(tx, "repo", Some("R2"), 7.0),
                Err(ControlError::NotFound)
            ));
            // Nobody stops for it but the manager.
            assert!(stop(tx, "repo", Some("R1"), 0, 7.0).is_err());
            assert!(resume(tx, "repo", Some("R1"), 7.0).expect("resume").any());
        });
        assert!(!paused(&conn).expect("read"));
        assert_eq!(accepted(&conn), Some(seen));
    }
}
