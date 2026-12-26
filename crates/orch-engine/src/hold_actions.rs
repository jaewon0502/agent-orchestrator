//! Hold recovery actions for held cards (DESIGN.md §25.5, §27.5, ENG-M1).
//!
//! Covers the human-confirmed hold-resolution mutations behind the diagnosis screen:
//! `hold_retry_hint`, `hold_retry_route`, `hold_edit_card`, `hold_accept_replan`,
//! `hold_skip_card`, and `hold_open_workspace` / `hold_workspace_done`.
//!
//! Every action validates that the target card exists and is currently in `held` state, writes its
//! database effects in one `BEGIN IMMEDIATE` transaction, resets lineage holds/strikes on retry,
//! and emits an `"unheld"` event.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read as _;
use std::path::Path;

use orch_contract::ids::{Kind, parse_canonical_id};
use orch_contract::{Outcome, PlanPreview, PremiseReport};
use orch_store::write::{IdKind, kv_set};
use orch_store::{Connection, StoreError, Transaction, read, v4, work};
use serde_json::{Map, Value, json};

use crate::clean::clean_text;
use crate::events::{self, EmitError, Level};
use crate::gitops::NumStat;
use crate::manager::codec::enum_from;
use crate::manager::judging::JUDGES_PASSED;
use crate::manager::worker_failure::CONTENT_REFUSED;
use crate::model::CardSpec;
use crate::phase0::plan_cards::{self, DepsFault};
use crate::phase0::session;

/// Maximum character length accepted for a human retry hint (matches `ActionSpec` `max_len: 2000`).
pub const MAX_HINT_CHARS: usize = 2_000;
/// Maximum byte size accepted for an edited `card_json` payload.
pub const MAX_CARD_JSON_BYTES: usize = 64 * 1024;

// Offerings turned off and on (§5). Drift is scoped to the CLI version the manager pins; a
// person turns the others back on.

/// The reason [`crate::manager`] writes on the offerings a CLI drift turns off.
pub(crate) const DRIFT_REASON: &str = "unexpected CLI behavior";
/// The reason it writes on the offering whose CLI asks for a login.
pub(crate) const LOGIN_REASON: &str = "worker login required";
/// `offerings.disabled_reason` when the vendor wants a newer CLI (§4.7).
pub(crate) const UPGRADE_REASON: &str = "the CLI needs an update";
const MAX_CLI_STATE: u64 = 1 << 20;

/// Outcome of [`enable_offering`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnableOutcome {
    /// It is on, or already was.
    On,
    /// Off after a credential leak: turning it on needs the person's identity (§0 H).
    Leaked,
    NotFound,
}

/// Whether a registered credential was seen in `offering`'s output with no enable since. A
/// later disable for another reason overwrites `disabled_reason`, so the events say it.
///
/// # Errors
/// A database failure.
pub fn leak_disabled(conn: &Connection, offering: &str) -> Result<bool, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT kind, payload FROM events WHERE kind IN ('offering_enabled', 'leak_detected') \
         AND json_extract(subject_ids, '$.offering') = ?1 ORDER BY n DESC",
    )?;
    let mut rows = stmt.query([offering])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(0)? == "offering_enabled" {
            return Ok(false);
        }
        let payload: String = row.get(1)?;
        if serde_json::from_str::<Value>(&payload).is_ok_and(|p| p["registered"] == true) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn disabled_reason(
    conn: &Connection,
    offering: &str,
) -> Result<Option<Option<String>>, StoreError> {
    let mut stmt = conn.prepare("SELECT disabled, disabled_reason FROM offerings WHERE id = ?1")?;
    let mut rows = stmt.query([offering])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    Ok(Some(match row.get::<_, i64>(0)? {
        0 => None,
        _ => Some(row.get::<_, Option<String>>(1)?.unwrap_or_default()),
    }))
}

pub(crate) fn turn_on(
    tx: &Transaction<'_>,
    offering: &str,
    why: &str,
    now: f64,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE offerings SET disabled = 0, disabled_reason = NULL, updated_at = ?2 WHERE id = ?1",
        (offering, now),
    )?;
    switched(tx, "offering_enabled", Level::Info, offering, why, now)
}

/// Turn `offering` off for `why`. One already off for that reason stays as it is.
pub(crate) fn turn_off(
    tx: &Transaction<'_>,
    offering: &str,
    why: &str,
    level: Level,
    now: f64,
) -> Result<(), StoreError> {
    if disabled_reason(tx, offering)?.flatten().as_deref() == Some(why) {
        return Ok(());
    }
    tx.execute(
        "UPDATE offerings SET disabled = 1, disabled_reason = ?2, updated_at = ?3 WHERE id = ?1",
        (offering, why, now),
    )?;
    switched(tx, "offering_disabled", level, offering, why, now)
}

fn switched(
    tx: &Transaction<'_>,
    kind: &str,
    level: Level,
    offering: &str,
    why: &str,
    now: f64,
) -> Result<(), StoreError> {
    let subjects = BTreeMap::from([("offering".to_owned(), offering.to_owned())]);
    let payload = Map::from_iter([("reason".to_owned(), Value::from(why))]);
    events::emit(tx, kind, level, &subjects, &payload, now).map_err(|e| match e {
        EmitError::Store(e) => e,
        _ => StoreError::Invalid("offering event"),
    })?;
    Ok(())
}

/// `offering_enable`: the person turns an offering back on.
///
/// # Errors
/// A database failure.
pub fn enable_offering(
    conn: &mut Connection,
    offering: &str,
    now: f64,
) -> Result<EnableOutcome, StoreError> {
    orch_store::write(conn, |tx| match disabled_reason(tx, offering)? {
        None => Ok(EnableOutcome::NotFound),
        Some(None) => Ok(EnableOutcome::On),
        Some(Some(_)) if leak_disabled(tx, offering)? => Ok(EnableOutcome::Leaked),
        Some(Some(_)) => {
            turn_on(tx, offering, "turned on by a person", now)?;
            Ok(EnableOutcome::On)
        }
    })
}

/// `offering_disable`: the person turns an offering off. It takes no new work, and nothing but
/// the person turns it on again, whatever it was off for before. Returns whether it exists.
///
/// # Errors
/// A database failure.
pub fn disable_offering(
    conn: &mut Connection,
    offering: &str,
    now: f64,
) -> Result<bool, StoreError> {
    orch_store::write(conn, |tx| {
        if disabled_reason(tx, offering)?.is_none() {
            return Ok(false);
        }
        turn_off(tx, offering, "turned off by a person", Level::Info, now)?;
        Ok(true)
    })
}

/// The version of the copy the manager runs for `harness`, as its pin state records it.
pub(crate) fn pinned_version(state_root: &Path, harness: &str) -> Option<String> {
    // The harness comes from the offerings table and names one folder.
    if harness.is_empty()
        || !harness
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    let path = state_root.join("cli").join(harness).join("state.json");
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_CLI_STATE)
        .read_to_end(&mut bytes)
        .ok()?;
    let state: Value = serde_json::from_slice(&bytes).ok()?;
    state["current"]
        .as_str()
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

/// The offerings off for `reason` of a CLI, with their harness and the whole reason.
fn off_for(conn: &Connection, reason: &str) -> Result<Vec<(String, String, String)>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT id, harness, disabled_reason FROM offerings \
         WHERE disabled = 1 AND disabled_reason LIKE ?1 || '%'",
    )?;
    let rows = stmt.query_map([reason], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Keep each disable for a CLI's behavior to its version (§4.7, §5): note the pinned version on
/// a new one, and turn on those noted with a version the manager no longer runs. One off after
/// a leak stays off. Returns whether any came back.
pub(crate) fn follow_drift(
    conn: &mut Connection,
    state_root: &Path,
    now: f64,
) -> Result<bool, StoreError> {
    let mut back = false;
    for base in [DRIFT_REASON, UPGRADE_REASON] {
        for (id, harness, reason) in off_for(conn, base)? {
            let Some(version) = pinned_version(state_root, &harness) else {
                continue;
            };
            let noted = format!("{base} (cli {version})");
            if reason == base {
                orch_store::write(conn, |tx| {
                    tx.execute(
                        "UPDATE offerings SET disabled_reason = ?2 WHERE id = ?1",
                        (&id, &noted),
                    )?;
                    Ok(())
                })?;
            } else if reason != noted && !leak_disabled(conn, &id)? {
                orch_store::write(conn, |tx| {
                    turn_on(tx, &id, "another CLI version is pinned", now)
                })?;
                back = true;
            }
        }
    }
    Ok(back)
}

/// Turn on what the run that just ended turned off for its CLI: those [`follow_drift`] did not
/// note a version on yet. Another version runs next.
pub(crate) fn undo_drift(conn: &mut Connection, harness: &str, now: f64) -> Result<(), StoreError> {
    for base in [DRIFT_REASON, UPGRADE_REASON] {
        for (id, of, reason) in off_for(conn, base)? {
            if of == harness && reason == base && !leak_disabled(conn, &id)? {
                orch_store::write(conn, |tx| {
                    turn_on(tx, &id, "another CLI version runs next", now)
                })?;
            }
        }
    }
    Ok(())
}

/// Outcome of a hold recovery mutation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HoldActionOutcome {
    /// Hold resolved; card transitioned to `next_state` (e.g. `"waiting"`, `"pinned"`, `"cancelled"`).
    Applied {
        card_id: String,
        lineage_id: String,
        next_state: String,
    },
    /// Human repair workspace recorded while the card stays `held` until `hold_workspace_done`.
    WorkspaceOpened {
        card_id: String,
        workspace_path: String,
        /// Protected files the last work had changed, put back before the folder was filled.
        put_back: Vec<String>,
        /// Where an earlier folder of the card was moved.
        moved_to: Option<String>,
    },
    /// Human workspace submission failed deterministic checks; a failed `offering = "human"`
    /// attempt was recorded and the card stays `held`.
    CheckFailed {
        card_id: String,
        attempt_id: String,
        failures: Vec<String>,
    },
    /// Human workspace submission changed nothing: `result_tree` is the attempt's start tree or
    /// the tree the folder was filled with. No attempt is recorded or issued; the card stays
    /// `held` and the workspace stays open for a resubmit.
    NoChanges { card_id: String },
    /// Card is no longer in an actionable `held` state (or no open workspace exists for
    /// `hold_workspace_done`).
    Stale,
    /// Target card (or offering for `hold_retry_route`) does not exist.
    NotFound,
}

/// Errors raised when validating or executing a hold recovery action.
#[derive(Debug)]
pub enum HoldActionError {
    Invalid(&'static str),
    Store(StoreError),
    Emit(EmitError),
}

impl From<StoreError> for HoldActionError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<EmitError> for HoldActionError {
    fn from(err: EmitError) -> Self {
        match err {
            EmitError::Store(s) => Self::Store(s),
            other => Self::Emit(other),
        }
    }
}

/// `kv` key holding the latest human hint attached via `hold_retry_hint`: `{"text", "at"}`,
/// plus `"attempt"`, the attempt that last carried it (see [`pending_hint`]).
#[must_use]
pub fn hint_kv_key(card_id: &str) -> String {
    format!("card:{card_id}:human_hint")
}

/// Attempt ends in which the worker had its turn with the hint: a success (a `blocked`
/// report included) or a failure of the work itself.
const HINT_DELIVERED: [Outcome; 4] = [
    Outcome::Succeeded,
    Outcome::TaskFail,
    Outcome::VerifierFail,
    Outcome::CommanderCheckFail,
];

/// The human hint the next attempt of `card_id` carries, or `None`. Hold choice `1` puts the
/// hint into the next handoff as a human instruction (DESIGN.md §25.5), once.
///
/// Until the attempt that carried it ended in one of [`HINT_DELIVERED`], every new attempt
/// carries it again: an attempt that ended on its route or infrastructure (quota, billing,
/// login, model, drift, transient, timeout), a stop, memory shedding or a manager restart did
/// not give the model its turn, and the hint must not be lost. A new `hold_retry_hint` stores
/// a value without `"attempt"`, so its text goes out again.
pub(crate) fn pending_hint(conn: &Connection, card_id: &str) -> Result<Option<String>, StoreError> {
    let Some(stored) = read::kv_get(conn, &hint_kv_key(card_id))? else {
        return Ok(None);
    };
    let Some(text) = stored
        .get("text")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return Ok(None);
    };
    if let Some(carrier) = stored.get("attempt").and_then(Value::as_str) {
        let outcome = read::get_attempt(conn, carrier)?.and_then(|a| a.outcome);
        if outcome
            .as_deref()
            .and_then(enum_from::<Outcome>)
            .is_some_and(|o| HINT_DELIVERED.contains(&o))
        {
            return Ok(None);
        }
    }
    Ok(Some(text.to_owned()))
}

/// Record `attempt_id` as the attempt that carries the pending hint `text`. Called in the
/// transaction that inserts the attempt, so the two cannot come apart.
pub(crate) fn record_hint_carrier(
    tx: &Transaction<'_>,
    card_id: &str,
    text: &str,
    attempt_id: &str,
    now: f64,
) -> Result<(), StoreError> {
    let key = hint_kv_key(card_id);
    let Some(Value::Object(mut stored)) = read::kv_get(tx, &key)? else {
        return Ok(());
    };
    if stored.get("text").and_then(Value::as_str) != Some(text) {
        return Ok(());
    }
    stored.insert("attempt".to_owned(), json!(attempt_id));
    kv_set(tx, &key, &Value::Object(stored), now)
}

/// `kv` key holding the active human repair workspace recorded by `hold_open_workspace`.
#[must_use]
pub fn workspace_kv_key(card_id: &str) -> String {
    format!("card:{card_id}:human_workspace")
}

/// `kv` key recording an accepted replan request from `hold_accept_replan`.
#[must_use]
pub fn replan_kv_key(card_id: &str) -> String {
    format!("card:{card_id}:replan_accepted")
}

/// Release a held card with a human retry hint (`ActionParams::HoldRetryHint`).
///
/// # Errors
/// Returns [`HoldActionError::Invalid`] on malformed `card_id`, empty/oversized `hint`, or
/// non-finite `now`, or propagates SQLite/event errors.
pub fn retry_with_hint(
    conn: &mut Connection,
    card_id: &str,
    hint: &str,
    now: f64,
) -> Result<HoldActionOutcome, HoldActionError> {
    parse_canonical_id(card_id, Some(Kind::Card))
        .map_err(|_| HoldActionError::Invalid("invalid card_id"))?;
    if !now.is_finite() {
        return Err(HoldActionError::Invalid("now must be finite"));
    }
    let cleaned = clean_text(hint.trim());
    if cleaned.is_empty() || cleaned.chars().count() > MAX_HINT_CHARS {
        return Err(HoldActionError::Invalid("hint must be 1..=2000 chars"));
    }
    let mut emit_err: Option<EmitError> = None;
    let res = orch_store::write(conn, |tx| {
        let Some(card) = require_actionable_held(tx, card_id)? else {
            return missing_or_stale(tx, card_id);
        };
        kv_set(
            tx,
            &hint_kv_key(card_id),
            &json!({ "text": cleaned, "at": now }),
            now,
        )?;
        let next_state = release_for_retry(tx, &card, "retry_hint", json!({}), now, &mut emit_err)?;
        Ok(HoldActionOutcome::Applied {
            card_id: card.id,
            lineage_id: card.lineage_id,
            next_state,
        })
    });
    if let Some(err) = emit_err {
        return Err(err.into());
    }
    res.map_err(Into::into)
}

/// What stopped the held `card`, where other cards stop for the very same thing: a tool or a
/// service that failed. A failure of the work, what a worker lacks, and content that a provider
/// or a rule of the judges refused are each card's own.
pub(crate) fn shared_cause(card: &read::CardRow) -> Option<&str> {
    (card.state == "held" && card.hold_kind.as_deref() == Some("infra"))
        .then_some(card.hold_reason.as_deref())
        .flatten()
        .filter(|why| {
            !why.is_empty() && !why.contains(CONTENT_REFUSED) && !why.starts_with(JUDGES_PASSED)
        })
}

/// Release cards held for the same cause (`ActionParams::HoldRetryGroup`), all of them or none.
/// `false` when one of them is not held for it any more.
///
/// # Errors
/// Propagates SQLite/event errors.
pub(crate) fn retry_group(
    conn: &mut Connection,
    card_ids: &[String],
    now: f64,
) -> Result<bool, HoldActionError> {
    let mut emit_err: Option<EmitError> = None;
    let res = orch_store::write(conn, |tx| {
        let mut cards = Vec::new();
        for id in card_ids {
            cards.extend(read::get_card(tx, id)?);
        }
        let causes: HashSet<_> = cards.iter().map(shared_cause).collect();
        if cards.len() != card_ids.len() || causes.len() != 1 || causes.contains(&None) {
            return Ok(false);
        }
        for card in &cards {
            release_for_retry(tx, card, "retry_group", json!({}), now, &mut emit_err)?;
        }
        Ok(true)
    });
    if let Some(err) = emit_err {
        return Err(err.into());
    }
    res.map_err(Into::into)
}

/// Release a held card pinned to an alternative route (`ActionParams::HoldRetryRoute`).
///
/// # Errors
/// Returns [`HoldActionError::Invalid`] on malformed `card_id`, empty `offering_id`, or
/// non-finite `now`, or propagates SQLite/event errors.
pub fn retry_with_route(
    conn: &mut Connection,
    card_id: &str,
    offering_id: &str,
    now: f64,
) -> Result<HoldActionOutcome, HoldActionError> {
    parse_canonical_id(card_id, Some(Kind::Card))
        .map_err(|_| HoldActionError::Invalid("invalid card_id"))?;
    if offering_id.trim().is_empty() || !now.is_finite() {
        return Err(HoldActionError::Invalid("invalid offering_id or timestamp"));
    }
    let is_v4 = orch_store::user_version(conn)? >= 4;
    let mut invalid_err: Option<&'static str> = None;
    let mut emit_err: Option<EmitError> = None;
    let res = orch_store::write(conn, |tx| {
        let Some(card) = require_actionable_held(tx, card_id)? else {
            return missing_or_stale(tx, card_id);
        };
        let offering_row: Option<(String, i64, i64)> = {
            let mut stmt = tx
                .prepare("SELECT model_vendor, in_config, disabled FROM offerings WHERE id = ?1")?;
            let mut rows = stmt.query([offering_id])?;
            match rows.next()? {
                Some(r) => Some((r.get(0)?, r.get(1)?, r.get(2)?)),
                None => None,
            }
        };
        let Some((model_vendor, in_config, disabled)) = offering_row else {
            return Ok(HoldActionOutcome::NotFound);
        };
        if in_config == 0 || disabled != 0 {
            invalid_err = Some("offering is disabled or not in config");
            return Err(StoreError::Invalid("offering is disabled or not in config"));
        }
        let stops = read::active_stops(tx)?;
        if stops.iter().any(|s| {
            (s.scope == "offering" && s.target.as_deref() == Some(offering_id))
                || (s.scope == "vendor" && s.target.as_deref() == Some(model_vendor.as_str()))
        }) {
            invalid_err = Some("offering or vendor is stopped by policy");
            return Err(StoreError::Invalid(
                "offering or vendor is stopped by policy",
            ));
        }
        // The scheduler picks from the role of the card's kind alone, so a route of another
        // role would leave the card waiting for good.
        if crate::manager::apply::card_routes(tx, &card.kind)
            .is_some_and(|routes| routes.iter().all(|o| o.id != offering_id))
        {
            invalid_err = Some("offering is not in the role of the card's kind");
            return Err(StoreError::Invalid(
                "offering is not in the role of the card's kind",
            ));
        }
        if is_v4 {
            let _ = v4::set_card_pinned_offering(tx, card_id, Some(offering_id), now)?;
        }
        kv_set(
            tx,
            &format!("card:{card_id}:pinned_offering"),
            &json!({ "offering_id": offering_id, "at": now }),
            now,
        )?;
        let next_state = release_for_retry(
            tx,
            &card,
            "retry_route",
            json!({ "offering_id": offering_id }),
            now,
            &mut emit_err,
        )?;
        Ok(HoldActionOutcome::Applied {
            card_id: card.id,
            lineage_id: card.lineage_id,
            next_state,
        })
    });
    if let Some(msg) = invalid_err {
        return Err(HoldActionError::Invalid(msg));
    }
    if let Some(err) = emit_err {
        return Err(err.into());
    }
    res.map_err(Into::into)
}

/// Update a held card's JSON specification and release it for retry (`ActionParams::HoldEditCard`).
///
/// A `whole` card, the text of the query `card_spec` with its hash, replaces the stored one: a
/// field that is not in it any more has its default. Otherwise the top-level fields of `card_json`
/// are merged into the card's existing `spec_json` object. Refuses non-object payloads, oversized payloads, or mismatched `id` / `goal_id` / `lineage_id` fields.
///
/// # Errors
/// Returns [`HoldActionError::Invalid`] on invalid inputs or malformed JSON, or propagates
/// SQLite/event errors.
pub fn edit_card(
    conn: &mut Connection,
    card_id: &str,
    card_json: &str,
    whole: bool,
    now: f64,
) -> Result<HoldActionOutcome, HoldActionError> {
    parse_canonical_id(card_id, Some(Kind::Card))
        .map_err(|_| HoldActionError::Invalid("invalid card_id"))?;
    if !now.is_finite() || card_json.len() > MAX_CARD_JSON_BYTES {
        return Err(HoldActionError::Invalid("invalid card_json or timestamp"));
    }
    let Value::Object(patch) = serde_json::from_str::<Value>(card_json)
        .map_err(|_| HoldActionError::Invalid("bad json"))?
    else {
        return Err(HoldActionError::Invalid("card_json must be a JSON object"));
    };
    if patch.is_empty() {
        return Err(HoldActionError::Invalid("card_json must not be empty"));
    }
    if let Some(id_val) = patch.get("id")
        && id_val.as_str() != Some(card_id)
    {
        return Err(HoldActionError::Invalid("card_json id mismatch"));
    }
    let mut emit_err: Option<EmitError> = None;
    let mut invalid_err: Option<&'static str> = None;
    let res = orch_store::write(conn, |tx| {
        let Some(card) = require_actionable_held(tx, card_id)? else {
            return missing_or_stale(tx, card_id);
        };
        if let Some(gid) = patch.get("goal_id")
            && gid.as_str() != Some(card.goal_id.as_str())
        {
            invalid_err = Some("card_json goal_id mismatch");
            return Err(StoreError::Invalid("card_json goal_id mismatch"));
        }
        if let Some(lid) = patch.get("lineage_id")
            && lid.as_str() != Some(card.lineage_id.as_str())
        {
            invalid_err = Some("card_json lineage_id mismatch");
            return Err(StoreError::Invalid("card_json lineage_id mismatch"));
        }
        let mut merged = match &card.spec {
            Value::Object(map) if !whole => map.clone(),
            _ => Map::new(),
        };
        for (k, v) in &patch {
            if matches!(k.as_str(), "id" | "goal_id" | "lineage_id" | "repo_id") {
                continue;
            }
            merged.insert(k.clone(), v.clone());
        }
        let mut merged_val = Value::Object(merged);
        let parsed = match crate::manager::codec::spec_from_value(&merged_val) {
            Ok(spec) => spec,
            Err(_) => {
                invalid_err = Some("card_json produces invalid CardSpec");
                return Err(StoreError::Invalid("card_json produces invalid CardSpec"));
            }
        };
        if parsed.title.trim().is_empty()
            || parsed.instructions.trim().is_empty()
            || parsed.timeout_min <= 0
            || parsed.slug != card.slug
            || crate::model::kind_str(parsed.kind) != card.kind
        {
            invalid_err = Some("card_json violates CardSpec invariants");
            return Err(StoreError::Invalid(
                "card_json violates CardSpec invariants",
            ));
        }
        // What intake refuses in a plan, such as a build without its acceptance tests. A card from
        // before a rule keeps what it has.
        let had = crate::manager::codec::spec_from_value(&card.spec)
            .map_or_else(|_| Vec::new(), |old| crate::cards::validate_spec(&old));
        let broken = crate::cards::validate_spec(&parsed);
        if broken.iter().any(|e| !had.iter().any(|h| h.code == e.code)) {
            invalid_err = Some("card_json breaks a rule for cards of its kind");
            return Err(StoreError::Invalid(
                "card_json breaks a rule for cards of its kind",
            ));
        }
        if whole || patch.contains_key("depends_on") {
            match sync_and_validate_depends_on(tx, &card, &parsed.depends_on)? {
                Ok(resolved) => {
                    if let Value::Object(obj) = &mut merged_val {
                        obj.insert("depends_on".to_owned(), json!(resolved));
                    }
                }
                Err(reason) => {
                    invalid_err = Some(reason);
                    return Err(StoreError::Invalid(reason));
                }
            }
        }
        let encoded = serde_json::to_string(&merged_val)
            .map_err(|_| StoreError::Invalid("failed to encode spec"))?;
        tx.execute(
            "UPDATE cards SET spec = ?1, updated_at = ?2 WHERE id = ?3",
            (&encoded, now, card_id),
        )?;
        let extra = asked_change(&card, Some(&parsed));
        let next_state = release_for_retry(tx, &card, "edit_card", extra, now, &mut emit_err)?;
        Ok(HoldActionOutcome::Applied {
            card_id: card.id,
            lineage_id: card.lineage_id,
            next_state,
        })
    });
    if let Some(msg) = invalid_err {
        return Err(HoldActionError::Invalid(msg));
    }
    if let Some(err) = emit_err {
        return Err(err.into());
    }
    res.map_err(Into::into)
}

/// Accept a premise-review replan for a held card (`ActionParams::HoldAcceptReplan`,
/// DESIGN.md §25.5 U54, §26.4).
///
/// Requires a valid stored [`PremiseReport`] with a non-empty, violation-free, acyclic
/// [`PlanPreview`] on the held card's last attempt. In one transaction, cancels the superseded
/// held card, materializes the validated replacement cards with resolved `card_deps`, preserves
/// the original lineage's recorded strike count, and emits `"unheld"`.
///
/// # Errors
/// Returns [`HoldActionError::Invalid`] on malformed `card_id`, non-finite `now`, schema < 4, or
/// missing/invalid replan proposal, or propagates SQLite/event errors.
pub fn accept_replan(
    conn: &mut Connection,
    card_id: &str,
    now: f64,
) -> Result<HoldActionOutcome, HoldActionError> {
    parse_canonical_id(card_id, Some(Kind::Card))
        .map_err(|_| HoldActionError::Invalid("invalid card_id"))?;
    if !now.is_finite() {
        return Err(HoldActionError::Invalid("now must be finite"));
    }
    let has_v4 = orch_store::user_version(conn)? >= 4;
    if !has_v4 {
        return Err(HoldActionError::Invalid(
            "accept_replan requires schema version 4",
        ));
    }
    // The refusals of `replace` are the caller's to read, not trouble of the database.
    orch_store::write(conn, |tx| {
        let Some(card) = require_actionable_held(tx, card_id)? else {
            return missing_or_stale(tx, card_id);
        };
        replace(tx, &card, "human", now)?;
        Ok(HoldActionOutcome::Applied {
            card_id: card.id,
            lineage_id: card.lineage_id,
            next_state: "cancelled".to_owned(),
        })
    })
    .map_err(|err| match err {
        StoreError::Invalid(reason) => HoldActionError::Invalid(reason),
        err => err.into(),
    })
}

/// Put the new plan of its last premise review in the place of `card`, whether a person accepts
/// it or Auto takes it (`by`). Returns why it cannot be as [`StoreError::Invalid`], and then the
/// transaction must be given up.
pub(crate) fn replace(
    tx: &Transaction<'_>,
    card: &read::CardRow,
    by: &str,
    now: f64,
) -> Result<(), StoreError> {
    let (plan, attempt, weakens) =
        load_valid_premise_replan(tx, card)?.map_err(StoreError::Invalid)?;
    let replaced = replaced_with(tx, card)?;
    for gone in &replaced {
        if !work::unhold_card(tx, &gone.id, Some("cancelled"), now)? {
            work::set_card_state(tx, &gone.id, "cancelled", None, now)?;
        }
    }
    // §25.5 U54: preserve the original lineage's strike history when accepting a replan. The
    // hold goes first, or intake would hold the new cards with it.
    let along = clear_lineage_hold_preserving_strikes(tx, &card.lineage_id, now)?;
    let created_ids = match load_replan_specs(tx, &attempt)? {
        Some(specs) => {
            session::take_replan(tx, &card.goal_id, &plan, &specs, &card.lineage_id, now)?
        }
        None => materialize_replan_cards(tx, card, &plan, now)?.map_err(StoreError::Invalid)?,
    };
    for gone in &replaced {
        rewire_dependents(tx, gone, &created_ids, now)?.map_err(StoreError::Invalid)?;
        // The model a person picked for a card is their pick for what takes its place.
        for id in &created_ids {
            tx.execute(
                "UPDATE cards SET pinned_offering = old.pinned_offering \
                 FROM (SELECT pinned_offering, kind FROM cards WHERE id = ?1) AS old \
                 WHERE cards.id = ?2 AND cards.kind = old.kind \
                   AND old.pinned_offering IS NOT NULL",
                [&gone.id, id],
            )?;
        }
    }
    kv_set(
        tx,
        &replan_kv_key(&card.id),
        &json!({ "at": now, "replacement_card_ids": created_ids }),
        now,
    )?;
    let tests = spec_of(card).map(|s| tests_of(&s)).unwrap_or_default();
    let kind = if weakens { "weaken" } else { "neutral" };
    reopen_goal(tx, &card.goal_id, now)?;
    let mut emit_err = None;
    emit_unheld(
        tx,
        card,
        "accept_replan",
        json!({
            "replacement_card_ids": created_ids,
            "change": {"kind": kind, "tests": tests, "attempt": attempt, "by": by},
        }),
        &along,
        now,
        &mut emit_err,
    )
}

/// The cards a new plan for `card` takes the place of: the card, and for a test card the builds
/// that were to pass its tests.
pub(crate) fn replaced_with(
    conn: &Connection,
    card: &read::CardRow,
) -> Result<Vec<read::CardRow>, StoreError> {
    let filter = read::CardFilter {
        goal_id: Some(&card.goal_id),
        ..read::CardFilter::default()
    };
    let mut all = vec![card.clone()];
    if card.kind == "test" {
        all.extend(read::list_cards(conn, filter)?.into_iter().filter(|c| {
            c.kind == "build"
                && !work::TERMINAL_CARD_STATES.contains(&c.state.as_str())
                && c.spec["acceptance"]["card"] == card.id.as_str()
        }));
    }
    Ok(all)
}

/// Whether `specs` no longer ask for every test and driving proof of the cards `replaced`
/// (§25.5 U54): one is gone, or a pinned test would be written again.
pub(crate) fn weakens(
    conn: &Connection,
    replaced: &[read::CardRow],
    specs: &[CardSpec],
) -> Result<bool, StoreError> {
    for card in replaced {
        let Some(old) = spec_of(card) else {
            return Ok(true);
        };
        let gone = |p: &String| !specs.iter().any(|s| s.proofs.contains(p));
        if card.acceptance_ref.is_some() || old.proofs.iter().any(gone) {
            return Ok(true);
        }
        let Some(tests) = &old.acceptance else {
            continue;
        };
        // The card with the tests stays, so they are the same tests only when they are its.
        let stays = match replaced.iter().any(|c| c.id == tests.card) {
            true => None,
            false => read::get_card(conn, &tests.card)?,
        };
        let asked = |id: &String| {
            let mut new = specs.iter().filter_map(|s| s.acceptance.as_ref());
            new.any(|a| {
                let same = |t: &read::CardRow| a.card == t.id || a.card == t.slug;
                a.test_ids.contains(id) && stays.as_ref().is_none_or(same)
            })
        };
        if !tests.test_ids.iter().all(asked) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn replan_specs_key(attempt: &str) -> String {
    format!("attempt:{attempt}:replan_cards")
}

/// Keep the card file of the new plan a review led to. Its report has only a preview, and cards
/// made from that alone could not be checked.
pub(crate) fn save_replan_specs(
    tx: &Transaction<'_>,
    attempt: &str,
    specs: &[CardSpec],
    now: f64,
) -> Result<(), StoreError> {
    let cards = specs.iter().map(crate::manager::codec::spec_to_value);
    kv_set(tx, &replan_specs_key(attempt), &cards.collect(), now)
}

fn load_replan_specs(
    conn: &Connection,
    attempt: &str,
) -> Result<Option<Vec<CardSpec>>, StoreError> {
    let stored = read::kv_get(conn, &replan_specs_key(attempt))?;
    session::specs_from(stored)
}

/// Skip a held card (`ActionParams::HoldSkipCard`), moving it to `"cancelled"` and unholding its
/// lineage if no other card is held there for failures of its own.
///
/// # Errors
/// Returns [`HoldActionError::Invalid`] on malformed `card_id` or non-finite `now`, or propagates
/// SQLite/event errors.
pub fn skip_card(
    conn: &mut Connection,
    card_id: &str,
    now: f64,
) -> Result<HoldActionOutcome, HoldActionError> {
    parse_canonical_id(card_id, Some(Kind::Card))
        .map_err(|_| HoldActionError::Invalid("invalid card_id"))?;
    if !now.is_finite() {
        return Err(HoldActionError::Invalid("now must be finite"));
    }
    let mut emit_err: Option<EmitError> = None;
    let res = orch_store::write(conn, |tx| {
        let Some(card) = require_actionable_held(tx, card_id)? else {
            return missing_or_stale(tx, card_id);
        };
        let _ = work::unhold_card(tx, card_id, Some("cancelled"), now)?;
        let along = release_lineage_if_clear(tx, &card.lineage_id, now)?;
        let extra = asked_change(&card, None);
        emit_unheld(tx, &card, "skip_card", extra, &along, now, &mut emit_err)?;
        Ok(HoldActionOutcome::Applied {
            card_id: card.id,
            lineage_id: card.lineage_id,
            next_state: "cancelled".to_owned(),
        })
    });
    if let Some(err) = emit_err {
        return Err(err.into());
    }
    res.map_err(Into::into)
}

/// Record that the human opened a repair workspace for a held card (`ActionParams::HoldOpenWorkspace`).
/// The card remains `held` until [`complete_workspace_fix`] is confirmed.
///
/// # Errors
/// Returns [`HoldActionError::Invalid`] on malformed `card_id`, empty/relative `workspace_path`,
/// or non-finite `now`, or propagates SQLite errors.
pub fn record_workspace_opened(
    conn: &mut Connection,
    card_id: &str,
    workspace_path: &str,
    now: f64,
) -> Result<HoldActionOutcome, HoldActionError> {
    record_workspace_opened_with_tree(
        conn,
        card_id,
        workspace_path,
        &WorkspaceSource::default(),
        now,
    )
}

/// What a human repair workspace was made from.
#[derive(Clone, Copy, Debug, Default)]
pub struct WorkspaceSource<'a> {
    pub base_sha: Option<&'a str>,
    /// The start tree of the attempt, against which the checks read the whole change.
    pub start_tree: Option<&'a str>,
    /// The tree the folder was first filled with: what differs from it is the person's.
    pub source_tree: Option<&'a str>,
    /// The worker's attempt that tree came from; `None` when no worker had tried.
    pub attempt: Option<&'a str>,
    /// Protected files that attempt had changed, put back before the folder was filled.
    pub put_back: &'a [String],
    /// Where an earlier folder of the card was moved.
    pub moved_to: Option<&'a str>,
}

/// Record a human repair workspace (`ActionParams::HoldOpenWorkspace`) together with what it
/// was made from, so `hold_workspace_done` can collect the edited tree into a `human` attempt
/// (DESIGN §25.5).
///
/// # Errors
/// Returns [`HoldActionError::Invalid`] on malformed `card_id`, empty/relative `workspace_path`,
/// or non-finite `now`, or propagates SQLite errors.
pub fn record_workspace_opened_with_tree(
    conn: &mut Connection,
    card_id: &str,
    workspace_path: &str,
    source: &WorkspaceSource<'_>,
    now: f64,
) -> Result<HoldActionOutcome, HoldActionError> {
    parse_canonical_id(card_id, Some(Kind::Card))
        .map_err(|_| HoldActionError::Invalid("invalid card_id"))?;
    if !now.is_finite()
        || workspace_path.trim().is_empty()
        || !workspace_path.starts_with('/')
        || workspace_path.contains('\0')
    {
        return Err(HoldActionError::Invalid("invalid workspace path"));
    }
    orch_store::write(conn, |tx| {
        let Some(card) = require_actionable_held(tx, card_id)? else {
            return missing_or_stale(tx, card_id);
        };
        let mut payload = Map::new();
        payload.insert("path".to_owned(), json!(workspace_path));
        payload.insert("opened_at".to_owned(), json!(now));
        payload.insert("completed_at".to_owned(), Value::Null);
        for (name, value) in [
            ("base_sha", source.base_sha),
            ("start_tree", source.start_tree),
            ("source_tree", source.source_tree),
            ("source_attempt", source.attempt),
            ("moved_to", source.moved_to),
        ] {
            if let Some(value) = value {
                payload.insert(name.to_owned(), json!(value));
            }
        }
        if !source.put_back.is_empty() {
            payload.insert("put_back".to_owned(), json!(source.put_back));
        }
        kv_set(
            tx,
            &workspace_kv_key(&card.id),
            &Value::Object(payload),
            now,
        )?;
        Ok(HoldActionOutcome::WorkspaceOpened {
            card_id: card.id,
            workspace_path: workspace_path.to_owned(),
            put_back: source.put_back.to_vec(),
            moved_to: source.moved_to.map(str::to_owned),
        })
    })
    .map_err(Into::into)
}

/// Whether the person has a work folder of this card that they opened and did not hand back.
///
/// # Errors
/// Propagates SQLite errors.
pub fn folder_open(conn: &Connection, card_id: &str) -> Result<bool, StoreError> {
    let ws = read::kv_get(conn, &workspace_kv_key(card_id))?;
    Ok(ws.is_some_and(|ws| ws["path"].is_string() && ws["completed_at"].is_null()))
}

/// Keep with the open workspace of `card_id` why the fix in it was not taken, as a code. The
/// refusals of one workspace are counted: the same reason twice does not read the same.
pub(crate) fn refuse_workspace(
    tx: &Transaction<'_>,
    card_id: &str,
    why: &str,
    now: f64,
) -> Result<(), StoreError> {
    let key = workspace_kv_key(card_id);
    let Some(Value::Object(mut ws)) = read::kv_get(tx, &key)? else {
        return Ok(());
    };
    let before = ws.get("refused").and_then(|r| r.get("n"));
    let n = before.and_then(Value::as_u64).unwrap_or(0) + 1;
    ws.insert("refused".to_owned(), json!({"n": n, "why": why, "at": now}));
    kv_set(tx, &key, &Value::Object(ws), now)
}

/// `manual_fix#<n>:<why>` for the last refusal of a fix of the held `card`, if there was one
/// since the hold began.
pub(crate) fn workspace_refusal(
    conn: &Connection,
    card: &read::CardRow,
) -> Result<Option<String>, StoreError> {
    let ws = read::kv_get(conn, &workspace_kv_key(&card.id))?;
    let told = ws.as_ref().and_then(|ws| {
        let refused = ws.get("refused")?;
        let (n, why) = (refused.get("n")?.as_u64()?, refused.get("why")?.as_str()?);
        (refused.get("at")?.as_f64()? >= card.updated_at).then(|| format!("manual_fix#{n}:{why}"))
    });
    Ok(told)
}

/// Who built most of a tree a person hands back. The folder showed the work of `attempt`, so
/// the judge must be another model than that one (§25.5). Only a folder opened on a tree no
/// worker submitted is the person's own. An unknown model is an error: no judge could ever be
/// chosen for the tree, and none may take it for the person's.
fn fix_builder(
    tx: &Transaction<'_>,
    attempt: Option<&read::AttemptRow>,
) -> Result<Value, StoreError> {
    let submitted = |a: &&read::AttemptRow| {
        a.result_tree
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty())
    };
    let Some(attempt) = attempt.filter(submitted) else {
        return Ok(json!({"model_vendor": "human", "model": "human"}));
    };
    let mut builder = match read::kv_get(tx, &format!("attempt:{}:builder", attempt.id))? {
        Some(Value::Object(saved)) => saved,
        _ => {
            let mut stmt = tx.prepare("SELECT model_vendor, model FROM offerings WHERE id = ?1")?;
            let mut rows = stmt.query([&attempt.offering_id])?;
            let Some(row) = rows.next()? else {
                return Err(StoreError::Invalid("the model of the attempt is not known"));
            };
            let mut live = Map::new();
            live.insert("model_vendor".to_owned(), json!(row.get::<_, String>(0)?));
            live.insert("model".to_owned(), json!(row.get::<_, String>(1)?));
            live
        }
    };
    if let Some(served) = &attempt.served_model {
        builder.insert("served_model".to_owned(), json!(served));
    }
    Ok(Value::Object(builder))
}

/// When the attempt a person hands back by hand counts as started: when its folder was opened. A
/// worker may have run since. The engine goes on with the card's last attempt, and that is the
/// one handed back now.
pub(crate) fn fix_started_at(
    ws: &Map<String, Value>,
    attempts: &[read::AttemptRow],
    now: f64,
) -> f64 {
    let opened_at = ws.get("opened_at").and_then(Value::as_f64).unwrap_or(now);
    attempts
        .iter()
        .map(|a| a.started_at)
        .fold(opened_at, f64::max)
}

/// Record a collected human workspace tree as an `offering_id = "human"` worker attempt
/// (DESIGN §25.5). `change` is what git counts between the tree the folder was first filled
/// with and `result_tree`.
///
/// - A folder handed in as it was filled holds nothing of the person's: no attempt.
/// - When `check_failures` is non-empty, records the attempt with `outcome = "failed"` and keeps
///   the card `held` (workspace remains open so the human can fix and resubmit).
/// - When `check_failures` is empty, records the attempt with `role = card.kind`,
///   `outcome = "succeeded"`, and a matching `EndMark` so `Resident` / `Engine` can advance it,
///   marks the workspace complete, transitions the card `held -> checking`, and emits `"unheld"`.
///   From here on the next worker is told `change` and the person's `note`, and nothing of the
///   attempts before it.
///
/// # Errors
/// Returns [`HoldActionError::Invalid`] on invalid arguments or propagates SQLite/event errors.
pub fn complete_workspace_fix_with_tree(
    conn: &mut Connection,
    card_id: &str,
    result_tree: &str,
    change: &[NumStat],
    note: Option<&str>,
    check_failures: &[String],
    now: f64,
) -> Result<HoldActionOutcome, HoldActionError> {
    parse_canonical_id(card_id, Some(Kind::Card))
        .map_err(|_| HoldActionError::Invalid("invalid card_id"))?;
    if !now.is_finite() || result_tree.trim().is_empty() {
        return Err(HoldActionError::Invalid("invalid workspace result"));
    }
    let mut emit_err: Option<EmitError> = None;
    let res = orch_store::write(conn, |tx| {
        let Some(card) = require_actionable_held(tx, card_id)? else {
            return missing_or_stale(tx, card_id);
        };
        let key = workspace_kv_key(card_id);
        let Some(Value::Object(mut ws)) = read::kv_get(tx, &key)? else {
            return Ok(HoldActionOutcome::Stale);
        };
        if ws.get("completed_at").is_some_and(|v| !v.is_null()) {
            return Ok(HoldActionOutcome::Stale);
        }
        let Some(base_sha) = ws
            .get("base_sha")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return Ok(HoldActionOutcome::Stale);
        };
        let Some(start_tree) = ws
            .get("start_tree")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return Ok(HoldActionOutcome::Stale);
        };
        if result_tree == start_tree
            || ws.get("source_tree").and_then(Value::as_str) == Some(result_tree)
        {
            return Ok(HoldActionOutcome::NoChanges { card_id: card.id });
        }
        let attempts = read::list_attempts_for_card(tx, card_id)?;
        let started_at = fix_started_at(&ws, &attempts, now);
        if !check_failures.is_empty() {
            let attempt_id = work::issue_id(tx, IdKind::Attempt)?;
            let reason = check_failures.join(",");
            tx.execute(
                "INSERT INTO attempts \
                 (id, card_id, lineage_id, role, offering_id, host_id, base_sha, start_tree, \
                  started_at, ended_at, outcome, reason, result_tree, counts_as_failure) \
                 VALUES (?1, ?2, ?3, ?4, 'human', 'human', ?5, ?6, ?7, ?8, 'failed', ?9, \
                  ?10, 0)",
                (
                    &attempt_id,
                    &card.id,
                    &card.lineage_id,
                    &card.kind,
                    &base_sha,
                    &start_tree,
                    started_at,
                    now,
                    &reason,
                    result_tree,
                ),
            )?;
            return Ok(HoldActionOutcome::CheckFailed {
                card_id: card.id,
                attempt_id,
                failures: check_failures.to_vec(),
            });
        }

        let attempt_id = work::issue_id(tx, IdKind::Attempt)?;

        tx.execute(
            "INSERT INTO attempts \
             (id, card_id, lineage_id, role, offering_id, host_id, base_sha, start_tree, \
              started_at, ended_at, outcome, result_tree, counts_as_failure) \
             VALUES (?1, ?2, ?3, ?4, 'human', 'human', ?5, ?6, ?7, ?8, 'succeeded', ?9, 0)",
            (
                &attempt_id,
                &card.id,
                &card.lineage_id,
                &card.kind,
                &base_sha,
                &start_tree,
                started_at,
                now,
                result_tree,
            ),
        )?;
        let end_mark = json!({
            "outcome": "succeeded",
            "reason": Value::Null,
            "counts_as_failure": false,
            "worker_status": "done",
            "blocked_reason": Value::Null,
            "leaked": false,
            "result_tree": result_tree,
            "changed": true,
            "claims": Value::Null,
            "at": now,
        });
        work::set_attempt_end_mark(tx, &attempt_id, &end_mark)?;
        // A record without an attempt: no worker had tried, or it is older than that field.
        let source = match ws.get("source_attempt").and_then(Value::as_str) {
            Some(id) => attempts.iter().find(|a| a.id == id),
            None => attempts.iter().rfind(|a| a.offering_id != "human"),
        };
        let builder = fix_builder(tx, source)?;
        kv_set(tx, &format!("attempt:{attempt_id}:builder"), &builder, now)?;
        let note = note.map(|note| clean_text(&crate::redact::redact(note)));
        let note = note.as_deref().map(str::trim).filter(|n| !n.is_empty());
        crate::manager::handoff::hand_back(tx, &card.id, change, note, now)?;
        ws.insert("note".to_owned(), json!(note));
        ws.insert("completed_at".to_owned(), json!(now));
        ws.insert("attempt_id".to_owned(), json!(&attempt_id));
        ws.insert("result_tree".to_owned(), json!(result_tree));
        kv_set(tx, &key, &Value::Object(ws), now)?;

        // The person's tests take the place of the pinned ones, whatever the hold was for.
        drop_end_to_end_pin(tx, &card)?;
        tx.execute(
            "UPDATE cards SET state = 'checking', hold_kind = NULL, hold_reason = NULL, \
             updated_at = ?1 WHERE id = ?2 AND state = 'held'",
            (now, &card.id),
        )?;
        tx.execute("DELETE FROM card_retry WHERE card_id = ?1", [&card.id])?;
        let along = release_lineage_if_clear(tx, &card.lineage_id, now)?;
        reopen_goal(tx, &card.goal_id, now)?;
        emit_unheld(
            tx,
            &card,
            "workspace_done",
            json!({
                "offering_id": "human",
                "attempt_id": attempt_id,
                "result_tree": result_tree,
                "next_state": "checking",
            }),
            &along,
            now,
            &mut emit_err,
        )?;
        Ok(HoldActionOutcome::Applied {
            card_id: card.id,
            lineage_id: card.lineage_id,
            next_state: "checking".to_owned(),
        })
    });
    if let Some(err) = emit_err {
        return Err(err.into());
    }
    res.map_err(Into::into)
}

/// What the person said of the fix that is the attempt `attempt_id` of `card_id`, masked.
pub(crate) fn fix_note(
    conn: &Connection,
    card_id: &str,
    attempt_id: &str,
) -> Result<Option<String>, StoreError> {
    let ws = read::kv_get(conn, &workspace_kv_key(card_id))?;
    Ok(ws
        .filter(|ws| ws["attempt_id"] == attempt_id)
        .and_then(|ws| Some(ws["note"].as_str()?.to_owned())))
}

/// Mark a human repair workspace done (`ActionParams::HoldWorkspaceDone`) and release the held
/// card for re-checking/retry. Returns [`HoldActionOutcome::Stale`] if no open workspace exists.
///
/// # Errors
/// Returns [`HoldActionError::Invalid`] on malformed `card_id` or non-finite `now`, or propagates
/// SQLite/event errors.
pub fn complete_workspace_fix(
    conn: &mut Connection,
    card_id: &str,
    now: f64,
) -> Result<HoldActionOutcome, HoldActionError> {
    parse_canonical_id(card_id, Some(Kind::Card))
        .map_err(|_| HoldActionError::Invalid("invalid card_id"))?;
    if !now.is_finite() {
        return Err(HoldActionError::Invalid("now must be finite"));
    }
    let mut emit_err: Option<EmitError> = None;
    let res = orch_store::write(conn, |tx| {
        let Some(card) = require_actionable_held(tx, card_id)? else {
            return missing_or_stale(tx, card_id);
        };
        let key = workspace_kv_key(card_id);
        let Some(Value::Object(mut ws)) = read::kv_get(tx, &key)? else {
            return Ok(HoldActionOutcome::Stale);
        };
        if ws.get("completed_at").is_some_and(|v| !v.is_null()) {
            return Ok(HoldActionOutcome::Stale);
        }
        ws.insert("completed_at".to_owned(), json!(now));
        kv_set(tx, &key, &Value::Object(ws), now)?;
        let next_state =
            release_for_retry(tx, &card, "workspace_done", json!({}), now, &mut emit_err)?;
        Ok(HoldActionOutcome::Applied {
            card_id: card.id,
            lineage_id: card.lineage_id,
            next_state,
        })
    });
    if let Some(err) = emit_err {
        return Err(err.into());
    }
    res.map_err(Into::into)
}

fn sync_and_validate_depends_on(
    tx: &Transaction<'_>,
    card: &orch_store::read::CardRow,
    deps: &[String],
) -> Result<Result<Vec<String>, &'static str>, StoreError> {
    let goal_cards = read::list_cards(
        tx,
        read::CardFilter {
            goal_id: Some(&card.goal_id),
            ..read::CardFilter::default()
        },
    )?;
    let mut slug_to_id: HashMap<&str, &str> = HashMap::with_capacity(goal_cards.len());
    let mut id_set: HashSet<&str> = HashSet::with_capacity(goal_cards.len());
    for row in &goal_cards {
        slug_to_id.insert(row.slug.as_str(), row.id.as_str());
        id_set.insert(row.id.as_str());
    }

    let mut resolved: Vec<String> = Vec::with_capacity(deps.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(deps.len());
    for raw in deps {
        let Some(&dep_id) = slug_to_id
            .get(raw.as_str())
            .or_else(|| id_set.get(raw.as_str()))
        else {
            return Ok(Err("depends_on references unknown card"));
        };
        if dep_id == card.id {
            return Ok(Err("card cannot depend on itself"));
        }
        if seen.insert(dep_id) {
            resolved.push(dep_id.to_owned());
        }
    }

    // Check whether adding `card.id -> dep_id` creates a cycle in the goal's dependency graph.
    let mut visited: HashSet<String> = HashSet::new();
    let mut stack: Vec<String> = resolved.clone();
    while let Some(node) = stack.pop() {
        if node == card.id {
            return Ok(Err("depends_on introduces a dependency cycle"));
        }
        if !visited.insert(node.clone()) {
            continue;
        }
        for next in waits_on(tx, &node)? {
            if next == card.id {
                return Ok(Err("depends_on introduces a dependency cycle"));
            }
            if !visited.contains(&next) {
                stack.push(next);
            }
        }
    }

    tx.execute("DELETE FROM card_deps WHERE card_id = ?1", [&card.id])?;
    for dep_id in &resolved {
        tx.execute(
            "INSERT INTO card_deps (card_id, depends_on) VALUES (?1, ?2)",
            (&card.id, dep_id),
        )?;
    }
    Ok(Ok(resolved))
}

fn require_actionable_held(
    tx: &Transaction<'_>,
    card_id: &str,
) -> Result<Option<orch_store::read::CardRow>, StoreError> {
    let Some(card) = read::get_card(tx, card_id)? else {
        return Ok(None);
    };
    if card.state != "held" {
        return Ok(None);
    }
    Ok(Some(card))
}

fn missing_or_stale(tx: &Transaction<'_>, card_id: &str) -> Result<HoldActionOutcome, StoreError> {
    Ok(match read::get_card(tx, card_id)? {
        None => HoldActionOutcome::NotFound,
        Some(_) => HoldActionOutcome::Stale,
    })
}

/// Take the pin off an end-to-end card, so that new tests can be written and pinned. A card
/// still pinned goes back to the merge queue with the same tests and no worker, and refuses
/// any others. The ref itself stays until the next pin replaces it.
fn drop_end_to_end_pin(
    tx: &Transaction<'_>,
    card: &orch_store::read::CardRow,
) -> Result<bool, StoreError> {
    if card.acceptance_ref.is_none() || card.spec["end_to_end"] != true {
        return Ok(false);
    }
    drop_pin(tx, &card.id)?;
    Ok(true)
}

pub(crate) fn drop_pin(tx: &Transaction<'_>, card_id: &str) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE cards SET acceptance_ref = NULL, acceptance_hashes = '[]' WHERE id = ?1",
        [card_id],
    )?;
    Ok(())
}

fn release_for_retry(
    tx: &Transaction<'_>,
    card: &orch_store::read::CardRow,
    action: &str,
    extra: Value,
    now: f64,
    emit_err: &mut Option<EmitError>,
) -> Result<String, StoreError> {
    // Tests held for the environment are not at fault: they are merged as they are.
    let keeps_pin = card.acceptance_ref.is_some()
        && (card.hold_kind.as_deref() == Some("infra") || !drop_end_to_end_pin(tx, card)?);
    let next_state = if keeps_pin { "pinned" } else { "waiting" };
    release_card(tx, &card.id, now)?;
    work::unhold_lineage(tx, &card.lineage_id, now)?;
    work::reset_strikes(tx, &card.lineage_id, now)?;
    let along = if card.hold_kind.as_deref() == Some("strikes") {
        release_held_along(tx, &card.lineage_id, now)?
    } else {
        Vec::new()
    };
    reopen_goal(tx, &card.goal_id, now)?;
    emit_unheld(tx, card, action, extra, &along, now, emit_err)?;
    Ok(next_state.to_owned())
}

/// Take a card out of its hold. Match `manager/holds.rs` explicit unhold semantics so stale
/// retry backoff, blocked vendors, and infra streaks do not silently prevent the
/// human-requested retry or route choice.
fn release_card(tx: &Transaction<'_>, card_id: &str, now: f64) -> Result<(), StoreError> {
    let _ = work::unhold_card(tx, card_id, None, now)?;
    kv_set(tx, &format!("card:{card_id}:infra_streak"), &json!(0), now)?;
    work::save_card_retry(tx, card_id, &work::CardRetry::default(), now)?;
    let key = format!("card:{card_id}:hold_lineages");
    if read::kv_get(tx, &key)?.is_some() {
        kv_set(tx, &key, &Value::Null, now)?;
    }
    Ok(())
}

/// Release the cards the third failure in a lineage held along with the one that failed. The
/// person is asked once for all of them (§5), so they go on when that hold is answered. While
/// a held card has open failures of its own, the question stands and none is released. A retry
/// cleared the failures of the whole lineage before this, so it releases every one.
fn release_held_along(
    tx: &Transaction<'_>,
    lineage_id: &str,
    now: f64,
) -> Result<Vec<String>, StoreError> {
    let strikes = work::open_strikes(tx, lineage_id)?;
    let filter = read::CardFilter {
        lineage_id: Some(lineage_id),
        ..read::CardFilter::default()
    };
    let held: Vec<String> = read::list_cards(tx, filter)?
        .into_iter()
        .filter(|c| c.state == "held" && c.hold_kind.as_deref() == Some("strikes"))
        .map(|c| c.id)
        .collect();
    if strikes
        .iter()
        .filter_map(|s| s.card_id.as_ref())
        .any(|id| held.contains(id))
    {
        return Ok(Vec::new());
    }
    for id in &held {
        release_card(tx, id, now)?;
    }
    Ok(held)
}

/// Whether nothing holds the lineage any more, and the cards released with it.
fn release_others(
    tx: &Transaction<'_>,
    lineage_id: &str,
    now: f64,
) -> Result<(bool, Vec<String>), StoreError> {
    let along = release_held_along(tx, lineage_id, now)?;
    let remaining_held: i64 = tx.query_row(
        "SELECT COUNT(*) FROM cards WHERE lineage_id = ?1 AND state = 'held'",
        [lineage_id],
        |r| r.get(0),
    )?;
    Ok((remaining_held == 0 || !along.is_empty(), along))
}

fn clear_lineage_hold_preserving_strikes(
    tx: &Transaction<'_>,
    lineage_id: &str,
    now: f64,
) -> Result<Vec<String>, StoreError> {
    let (clear, along) = release_others(tx, lineage_id, now)?;
    if clear {
        tx.execute(
            "UPDATE lineages SET held = 0, hold_reason = NULL, updated_at = ?1 WHERE id = ?2",
            (now, lineage_id),
        )?;
    }
    Ok(along)
}

/// The report of `card_id`'s last attempt, when that was a premise review that ended with one.
pub(crate) fn premise_report(
    conn: &Connection,
    card_id: &str,
) -> Result<Option<PremiseReport>, StoreError> {
    let Some(last) = read::list_attempts_for_card(conn, card_id)?.pop() else {
        return Ok(None);
    };
    let premise = v4::get_attempt_v4_fields(conn, &last.id)?.and_then(|f| f.premise);
    let report = premise.and_then(|p| serde_json::from_value::<PremiseReport>(p).ok());
    Ok(report.filter(|r| r.card_id == card_id))
}

/// The new plan of the premise review `card` ended with, the attempt that reviewed it and whether
/// the plan weakens the acceptance.
fn load_valid_premise_replan(
    tx: &Transaction<'_>,
    card: &orch_store::read::CardRow,
) -> Result<Result<(PlanPreview, String, bool), &'static str>, StoreError> {
    let Some(report) = premise_report(tx, &card.id)? else {
        return Ok(Err("no premise replan available for card"));
    };
    let Some(plan) = report.replan else {
        return Ok(Err("premise report contains no replan"));
    };
    if !plan.violations.is_empty() {
        return Ok(Err("premise replan has unresolved violations"));
    }
    if plan.cards.is_empty() {
        return Ok(Err("premise replan contains no replacement cards"));
    }
    Ok(Ok((plan, report.attempt_id, report.weakens_acceptance)))
}

pub(crate) fn spec_of(card: &read::CardRow) -> Option<CardSpec> {
    crate::manager::codec::spec_from_value(&card.spec).ok()
}

pub(crate) fn tests_of(spec: &CardSpec) -> Vec<String> {
    let acceptance = spec.acceptance.as_ref();
    acceptance.map(|a| a.test_ids.clone()).unwrap_or_default()
}

/// What an edit of `card` (`new`), or skipping it, changes of what was asked: the `change` of
/// the event, which the finish briefing lists (§25.6). Weaker once a test, proof or criterion it had
/// is gone. Empty when only how it runs changed, such as its time limit.
pub(crate) fn asked_change(card: &read::CardRow, new: Option<&CardSpec>) -> Value {
    let Some(old) = spec_of(card) else {
        return json!({});
    };
    let (had, has) = (tests_of(&old), new.map(tests_of).unwrap_or_default());
    let criteria = new.map_or(&[][..], |n| &n.done_criteria);
    let mut tests: Vec<&String> = had.iter().filter(|t| !has.contains(t)).collect();
    let proofs = new.map_or(&[][..], |n| &n.proofs);
    let weaker = !tests.is_empty()
        || old.proofs.iter().any(|p| !proofs.contains(p))
        || (old.done_criteria.iter()).any(|c| !criteria.iter().any(|n| n.covers(c)));
    tests.extend(has.iter().filter(|t| !had.contains(t)));
    let kind = if weaker {
        "weaken"
    } else if !tests.is_empty() || criteria.len() > old.done_criteria.len() {
        "strengthen"
    } else if new.is_none_or(|n| (&n.title, &n.instructions) != (&old.title, &old.instructions)) {
        "neutral"
    } else {
        return json!({});
    };
    if tests.is_empty() {
        tests = had.iter().collect();
    }
    json!({"change": {"kind": kind, "tests": tests}})
}

/// What a card waits for: its `depends_on` and, for a build, its test card, which
/// `card_deps` does not list.
fn waits_on(tx: &Transaction<'_>, card: &str) -> Result<Vec<String>, StoreError> {
    let mut found = read::card_dependencies(tx, card)?;
    if let Some(card) =
        read::get_card(tx, card)?.and_then(|row| crate::manager::codec::card_from_row(&row).ok())
    {
        found.extend(crate::manager::rules::dependencies(&card).cloned());
    }
    Ok(found)
}

/// Move the cards that waited on a replaced card onto its replacements, all of them: which
/// one carries the part a dependent needs is not known. A build bound to the replaced card
/// as its test card is left alone, and held for the person (`Engine::hold_orphans`).
fn rewire_dependents(
    tx: &Transaction<'_>,
    replaced: &orch_store::read::CardRow,
    replacements: &[String],
    now: f64,
) -> Result<Result<(), &'static str>, StoreError> {
    let mut before_replacements = HashSet::new();
    let mut stack = replacements.to_vec();
    while let Some(node) = stack.pop() {
        for next in waits_on(tx, &node)? {
            if before_replacements.insert(next.clone()) {
                stack.push(next);
            }
        }
    }
    let goal_cards = read::list_cards(
        tx,
        read::CardFilter {
            goal_id: Some(&replaced.goal_id),
            ..read::CardFilter::default()
        },
    )?;
    for dependent in goal_cards {
        if matches!(dependent.state.as_str(), "merged" | "cancelled") || dependent.id == replaced.id
        {
            continue;
        }
        let old = read::card_dependencies(tx, &dependent.id)?;
        if !old.contains(&replaced.id) {
            continue;
        }
        if before_replacements.contains(&dependent.id) {
            return Ok(Err(
                "replacement cards wait on a card that waits on the replaced one",
            ));
        }
        let mut deps: Vec<String> = Vec::with_capacity(old.len() + replacements.len());
        for dep in old {
            let moved = if dep == replaced.id {
                replacements.to_vec()
            } else {
                vec![dep]
            };
            for id in moved {
                if !deps.contains(&id) {
                    deps.push(id);
                }
            }
        }
        let mut spec = dependent.spec.clone();
        if let Value::Object(map) = &mut spec {
            map.insert("depends_on".to_owned(), json!(deps));
        }
        let encoded = serde_json::to_string(&spec)
            .map_err(|_| StoreError::Invalid("failed to encode spec"))?;
        tx.execute(
            "UPDATE cards SET spec = ?1, state = CASE WHEN state = 'ready' THEN 'waiting' \
             ELSE state END, updated_at = ?2 WHERE id = ?3",
            (&encoded, now, &dependent.id),
        )?;
        tx.execute("DELETE FROM card_deps WHERE card_id = ?1", [&dependent.id])?;
        for dep in &deps {
            tx.execute(
                "INSERT INTO card_deps (card_id, depends_on) VALUES (?1, ?2)",
                (&dependent.id, dep),
            )?;
        }
    }
    Ok(Ok(()))
}

fn materialize_replan_cards(
    tx: &Transaction<'_>,
    replaced: &orch_store::read::CardRow,
    plan: &PlanPreview,
    now: f64,
) -> Result<Result<Vec<String>, &'static str>, StoreError> {
    let existing_cards = read::list_cards(
        tx,
        read::CardFilter {
            goal_id: Some(&replaced.goal_id),
            ..read::CardFilter::default()
        },
    )?;
    let mut existing_slug_to_id: HashMap<&str, &str> = HashMap::new();
    let mut existing_id_set: HashSet<&str> = HashSet::new();
    for row in &existing_cards {
        if row.id == replaced.id || row.state == "cancelled" {
            continue;
        }
        existing_slug_to_id.insert(row.slug.as_str(), row.id.as_str());
        existing_id_set.insert(row.id.as_str());
    }

    for pc in &plan.cards {
        if pc.slug.trim().is_empty() || pc.title.text.trim().is_empty() {
            return Ok(Err("replacement card requires non-empty slug and title"));
        }
        if existing_slug_to_id.contains_key(pc.slug.as_str()) {
            return Ok(Err("replacement card slug collides with existing card"));
        }
    }
    // A replacement may wait for another card of this goal, named by its slug or its id.
    let existing = |dep: &str| {
        existing_slug_to_id
            .get(dep)
            .or_else(|| existing_id_set.get(dep))
            .copied()
    };
    if let Err(fault) = plan_cards::check_deps(&plan.cards, |dep| existing(dep).is_some()) {
        return Ok(Err(match fault {
            DepsFault::DuplicateSlug => "duplicate replacement card slug",
            DepsFault::OnItself => "replacement card cannot depend on itself",
            DepsFault::Unknown => "replacement card depends_on references unknown card",
            DepsFault::Cycle => "replacement cards contain a dependency cycle",
        }));
    }

    let zone_owns =
        match session::resolve_confirmed_zone_owns(tx, &replaced.goal_id, &plan.cards, false)? {
            Ok(map) => map,
            Err(reason) => return Ok(Err(reason)),
        };

    let issued_ids = plan
        .cards
        .iter()
        .map(|_| plan_cards::new_card_id(tx))
        .collect::<Result<Vec<_>, _>>()?;
    let place = plan_cards::Place {
        goal_id: &replaced.goal_id,
        repo_id: &replaced.repo_id,
        zone_owns: &zone_owns,
    };
    plan_cards::insert(tx, &place, &plan.cards, &issued_ids, existing, now)?;
    plan_cards::mark(tx, &plan.cards, &issued_ids)?;
    Ok(Ok(issued_ids))
}

pub(crate) fn release_lineage_if_clear(
    tx: &Transaction<'_>,
    lineage_id: &str,
    now: f64,
) -> Result<Vec<String>, StoreError> {
    let (clear, along) = release_others(tx, lineage_id, now)?;
    if clear {
        work::unhold_lineage(tx, lineage_id, now)?;
        work::reset_strikes(tx, lineage_id, now)?;
    }
    Ok(along)
}

/// A card that goes on needs its goal: one undone after the goal was done (§25.6) would wait
/// for ever otherwise.
fn reopen_goal(tx: &Transaction<'_>, goal_id: &str, now: f64) -> Result<(), StoreError> {
    if orch_store::user_version(tx)? >= 4 {
        orch_store::v4::reopen_goal(tx, goal_id, now)?;
    }
    Ok(())
}

fn emit_unheld(
    tx: &Transaction<'_>,
    card: &orch_store::read::CardRow,
    action: &str,
    extra: Value,
    along: &[String],
    now: f64,
    emit_err: &mut Option<EmitError>,
) -> Result<(), StoreError> {
    let mut subjects = BTreeMap::new();
    subjects.insert("card".to_owned(), card.id.clone());
    subjects.insert("lineage".to_owned(), card.lineage_id.clone());
    let mut payload = match extra {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    payload.insert("action".to_owned(), Value::String(action.to_owned()));
    if !along.is_empty() {
        payload.insert("cards".to_owned(), json!(along));
    }
    if let Err(err) = events::emit(tx, "unheld", Level::Info, &subjects, &payload, now) {
        *emit_err = Some(err);
        return Err(StoreError::Invalid("failed to emit unheld event"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_765_400_000.0;

    fn setup_held_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', '/tmp/src', '/tmp/can', 'main', ?1)",
                [NOW - 100.0],
            )?;
            tx.execute(
                "INSERT INTO offerings(id, harness, route, model_alias, model, model_vendor, \
                 limit_owner, updated_at) VALUES ('offering-b', 'agy', 'r', 'a', 'm', 'google', 'o', ?1)",
                [NOW - 100.0],
            )?;
            work::insert_goal(
                tx,
                &work::NewGoal {
                    id: "G1",
                    repo_id: "R1",
                    prompt: "auth fix",
                    state: "active",
                    milestone: None,
                    allowed_effects: &[],
                    created_at: Some(NOW - 100.0),
                },
                NOW - 100.0,
            )?;
            work::insert_lineage(tx, "L1", "R1", &[], &[], NOW - 100.0)?;
            work::hold_lineage(tx, "L1", "strikes", NOW - 10.0)?;
            tx.execute("UPDATE lineages SET strikes = 3 WHERE id = 'L1'", [])?;
            let spec = crate::manager::codec::spec_to_value(&crate::model::CardSpec::new(
                "fix-401",
                crate::model::CardKind::Build,
                "Fix 401 login",
                "Return 401 on missing user.",
            ));
            work::insert_cards(
                tx,
                &[work::NewCard {
                    id: "C00014",
                    goal_id: "G1",
                    repo_id: "R1",
                    lineage_id: "L1",
                    slug: "fix-401",
                    kind: "build",
                    spec: &spec,
                    depends_on: &[],
                    state: "held",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: Some("three strikes"),
                    hold_kind: Some("strikes"),
                    created_at: Some(NOW - 50.0),
                }],
                NOW - 50.0,
            )
        })
        .unwrap();
        (dir, conn)
    }

    /// A validated two-card premise replan on the held card C00014. `first_deps` are the
    /// dependencies of its first replacement card.
    fn attach_two_card_replan(conn: &mut Connection, first_deps: &[&str]) {
        let sample_eta = orch_contract::EtaEstimate {
            stage: "replan".into(),
            elapsed_s: 0,
            min_s: Some(60),
            max_s: Some(120),
            tier: Some(orch_contract::EstimateTier::Short),
            provisional: true,
            overrun_reason: None,
            from_history: false,
        };
        let premise_report = PremiseReport {
            card_id: "C00014".into(),
            attempt_id: "A00001".into(),
            premise: orch_contract::DisplayText::new(
                "Auth middleware expects 401 contract",
                orch_contract::TextOrigin::Model,
            ),
            evidence: orch_contract::DisplayText::new(
                "Two consecutive failures on missing 401 handler",
                orch_contract::TextOrigin::Model,
            ),
            proposal: orch_contract::DisplayText::new(
                "Split into auth contract card and verification test card",
                orch_contract::TextOrigin::Model,
            ),
            reviewer: None,
            replan: Some(PlanPreview {
                cards: vec![
                    orch_contract::PlanCard {
                        card_id: None,
                        slug: "auth-contract".into(),
                        title: orch_contract::DisplayText::new(
                            "Define 401 contract",
                            orch_contract::TextOrigin::Model,
                        ),
                        kind: crate::model::CardKind::Build,
                        milestone: orch_contract::Milestone::M1,
                        zone_id: Some("z-auth".into()),
                        depends_on: first_deps.iter().map(|d| (*d).to_owned()).collect(),
                        playbook: orch_contract::PlaybookKind::Feature,
                        arena: false,
                        requirement_ids: None,
                        difficulty: None,
                        route: None,
                        model: None,
                        skills: None,
                        notes: None,
                    },
                    orch_contract::PlanCard {
                        card_id: None,
                        slug: "auth-tests".into(),
                        title: orch_contract::DisplayText::new(
                            "Verify 401 tests",
                            orch_contract::TextOrigin::Model,
                        ),
                        kind: crate::model::CardKind::Test,
                        milestone: orch_contract::Milestone::M1,
                        zone_id: Some("z-auth".into()),
                        depends_on: vec!["auth-contract".into()],
                        playbook: orch_contract::PlaybookKind::Feature,
                        arena: false,
                        requirement_ids: None,
                        difficulty: None,
                        route: None,
                        model: None,
                        skills: None,
                        notes: None,
                    },
                ],
                review_rounds: 1,
                violations: Vec::new(),
                m1_eta: sample_eta.clone(),
                total_eta: sample_eta,
                limit_safety: orch_contract::LimitSafety::MaySpillApi,
                one_way: None,
            }),
            weakens_acceptance: false,
        };
        let premise_json = serde_json::to_string(&premise_report).unwrap();
        orch_store::write(conn, |tx| {
            insert_replan_test_blueprint(
                tx,
                "G1",
                1,
                "sha256:bp-auth-v1",
                vec![("z-auth", vec!["src/auth/**"])],
                Some(NOW - 50.0),
            )?;
            tx.execute(
                "INSERT INTO attempts \
                 (id, card_id, lineage_id, role, offering_id, host_id, base_sha, start_tree, \
                  started_at, mode, premise_json) \
                 VALUES ('A00001', 'C00014', 'L1', 'build', 'offering-b', 'local', \
                         '1111111111111111111111111111111111111111', \
                         '2222222222222222222222222222222222222222', ?1, 'premise_review', ?2)",
                (NOW - 5.0, &premise_json),
            )?;
            Ok(())
        })
        .unwrap();
    }

    /// An end-to-end card held after its pinned tests failed on `main` (`kind` card_problem),
    /// after three failures (`strikes`), or for the environment (`infra`).
    fn hold_pinned_end_to_end(conn: &mut Connection, kind: &str) {
        let mut spec = crate::model::CardSpec::new(
            "fix-401",
            crate::model::CardKind::Test,
            "Whole flow",
            "Test the whole flow.",
        );
        spec.end_to_end = true;
        let spec = crate::manager::codec::spec_to_value(&spec).to_string();
        orch_store::write(conn, |tx| {
            tx.execute(
                "UPDATE cards SET kind = 'test', spec = ?1, hold_kind = ?2, \
                 acceptance_ref = 'refs/orch/acceptance/C00014', \
                 acceptance_hashes = '[[\"tests/e2e/test_flow.py\", \"00\"]]' WHERE id = 'C00014'",
                (&spec, kind),
            )?;
            Ok(())
        })
        .unwrap();
    }

    type Release = fn(&mut Connection) -> Result<HoldActionOutcome, HoldActionError>;

    /// The three ways to ask for new work from a worker.
    const RELEASES: [Release; 3] = [
        |conn| retry_with_hint(conn, "C00014", "The flow ends at the list", NOW),
        |conn| retry_with_route(conn, "C00014", "offering-b", NOW),
        |conn| {
            edit_card(
                conn,
                "C00014",
                r#"{"instructions":"Stop at the list."}"#,
                false,
                NOW,
            )
        },
    ];

    #[test]
    fn an_end_to_end_card_whose_tests_failed_on_main_goes_back_to_a_worker() {
        for kind in ["card_problem", "strikes"] {
            for release in RELEASES {
                let (_dir, mut conn) = setup_held_db();
                hold_pinned_end_to_end(&mut conn, kind);
                let out = release(&mut conn).unwrap();
                assert!(
                    matches!(&out, HoldActionOutcome::Applied { next_state, .. } if next_state == "waiting"),
                    "{kind}: {out:?}"
                );
                let card = read::get_card(&conn, "C00014").unwrap().unwrap();
                assert_eq!(card.state, "waiting");
                assert_eq!(card.acceptance_ref, None);
                assert!(card.acceptance_hashes.is_empty());
            }
        }
    }

    /// The person's tests are pinned after their judgment, so the ones before make room,
    /// whatever the card was held for.
    #[test]
    fn a_persons_end_to_end_tests_replace_the_pinned_ones() {
        for kind in ["card_problem", "infra", "strikes"] {
            let (_dir, mut conn) = setup_held_db();
            hold_pinned_end_to_end(&mut conn, kind);
            let source = WorkspaceSource {
                base_sha: Some("1111111111111111111111111111111111111111"),
                start_tree: Some("2222222222222222222222222222222222222222"),
                ..WorkspaceSource::default()
            };
            record_workspace_opened_with_tree(&mut conn, "C00014", "/tmp/ws/C00014", &source, NOW)
                .unwrap();
            let fixed = "3333333333333333333333333333333333333333";
            complete_workspace_fix_with_tree(&mut conn, "C00014", fixed, &[], None, &[], NOW + 1.0)
                .unwrap();
            let card = read::get_card(&conn, "C00014").unwrap().unwrap();
            assert_eq!(card.state, "checking");
            assert_eq!(card.acceptance_ref, None, "{kind}");
        }
    }

    #[test]
    fn an_end_to_end_card_held_for_the_environment_keeps_its_tests() {
        for release in RELEASES {
            let (_dir, mut conn) = setup_held_db();
            hold_pinned_end_to_end(&mut conn, "infra");
            let out = release(&mut conn).unwrap();
            assert!(
                matches!(&out, HoldActionOutcome::Applied { next_state, .. } if next_state == "pinned"),
                "{out:?}"
            );
            let card = read::get_card(&conn, "C00014").unwrap().unwrap();
            assert_eq!(card.state, "pinned");
            assert!(card.acceptance_ref.is_some() && !card.acceptance_hashes.is_empty());
        }
    }

    /// A card of goal G1 that waits on the held card.
    fn insert_dependent(conn: &mut Connection) {
        orch_store::write(conn, |tx| {
            work::insert_lineage(tx, "L9", "R1", &[], &[], NOW - 40.0)?;
            let mut spec = crate::model::CardSpec::new(
                "after-401",
                crate::model::CardKind::Chore,
                "After the 401 fix",
                "Document it.",
            );
            spec.depends_on = vec!["C00014".into()];
            let spec = crate::manager::codec::spec_to_value(&spec);
            let depends_on = ["C00014".to_owned()];
            work::insert_cards(
                tx,
                &[work::NewCard {
                    id: "C00090",
                    goal_id: "G1",
                    repo_id: "R1",
                    lineage_id: "L9",
                    slug: "after-401",
                    kind: "chore",
                    spec: &spec,
                    depends_on: &depends_on,
                    state: "waiting",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: None,
                    hold_kind: None,
                    created_at: Some(NOW - 40.0),
                }],
                NOW - 40.0,
            )
        })
        .unwrap();
    }

    #[test]
    fn an_accepted_replan_moves_the_dependents_onto_the_replacement_cards() {
        let (_dir, mut conn) = setup_held_db();
        insert_dependent(&mut conn);
        attach_two_card_replan(&mut conn, &[]);
        accept_replan(&mut conn, "C00014", NOW).unwrap();
        let cards = read::list_cards(&conn, read::CardFilter::default()).unwrap();
        let replacements: Vec<String> = ["auth-contract", "auth-tests"]
            .iter()
            .map(|slug| cards.iter().find(|c| c.slug == *slug).unwrap().id.clone())
            .collect();
        let dependent = read::get_card(&conn, "C00090").unwrap().unwrap();
        assert_eq!(dependent.state, "waiting");
        assert_eq!(dependent.spec["depends_on"], json!(replacements));
        assert_eq!(
            read::card_dependencies(&conn, "C00090").unwrap(),
            replacements
        );
    }

    /// Rewiring such a dependent would leave the two cards waiting on each other.
    #[test]
    fn a_replan_that_waits_on_a_dependent_of_the_replaced_card_is_refused() {
        let (_dir, mut conn) = setup_held_db();
        insert_dependent(&mut conn);
        attach_two_card_replan(&mut conn, &["after-401"]);
        assert!(matches!(
            accept_replan(&mut conn, "C00014", NOW),
            Err(HoldActionError::Invalid(_))
        ));
        let card = read::get_card(&conn, "C00014").unwrap().unwrap();
        assert_eq!(card.state, "held");
    }

    /// Tests that wait on the held card, and a build that waits for those tests without
    /// naming them in `depends_on`.
    fn insert_test_and_build(conn: &mut Connection) {
        orch_store::write(conn, |tx| {
            work::insert_lineage(tx, "L8", "R1", &[], &[], NOW - 40.0)?;
            let mut test = crate::model::CardSpec::new(
                "old-tests",
                crate::model::CardKind::Test,
                "Tests of the old contract",
                "Write them.",
            );
            test.depends_on = vec!["C00014".into()];
            let mut build = crate::model::CardSpec::new(
                "old-build",
                crate::model::CardKind::Build,
                "Build against those tests",
                "Make them pass.",
            );
            build.acceptance = Some(crate::model::Acceptance {
                card: "C00090".into(),
                paths: vec!["tests/**".into()],
                test_ids: vec!["t".into()],
            });
            for (id, slug, kind, spec, depends_on) in [
                (
                    "C00090",
                    "old-tests",
                    "test",
                    &test,
                    vec!["C00014".to_owned()],
                ),
                ("C00091", "old-build", "build", &build, Vec::new()),
            ] {
                work::insert_cards(
                    tx,
                    &[work::NewCard {
                        id,
                        goal_id: "G1",
                        repo_id: "R1",
                        lineage_id: "L8",
                        slug,
                        kind,
                        spec: &crate::manager::codec::spec_to_value(spec),
                        depends_on: &depends_on,
                        state: "waiting",
                        acceptance_ref: None,
                        acceptance_hashes: &[],
                        hold_reason: None,
                        hold_kind: None,
                        created_at: Some(NOW - 40.0),
                    }],
                    NOW - 40.0,
                )?;
            }
            Ok(())
        })
        .unwrap();
    }

    /// A build waits for its test card without naming it in `depends_on`.
    #[test]
    fn a_replan_that_waits_on_a_build_whose_test_waits_on_the_replaced_card_is_refused() {
        let (_dir, mut conn) = setup_held_db();
        insert_test_and_build(&mut conn);
        attach_two_card_replan(&mut conn, &["old-build"]);
        assert!(matches!(
            accept_replan(&mut conn, "C00014", NOW),
            Err(HoldActionError::Invalid(_))
        ));
    }

    #[test]
    fn edit_card_refuses_a_wait_on_a_build_whose_test_waits_on_it() {
        let (_dir, mut conn) = setup_held_db();
        insert_test_and_build(&mut conn);
        let edited = edit_card(
            &mut conn,
            "C00014",
            r#"{"depends_on":["old-build"]}"#,
            false,
            NOW,
        );
        assert!(matches!(edited, Err(HoldActionError::Invalid(_))));
        let card = read::get_card(&conn, "C00014").unwrap().unwrap();
        assert_eq!(card.state, "held");
    }

    #[test]
    fn retry_with_hint_stores_cleaned_hint_resets_strikes_and_returns_stale_if_repeated() {
        let (_dir, mut conn) = setup_held_db();
        let out =
            retry_with_hint(&mut conn, "C00014", "Return 401 when user is None", NOW).unwrap();
        assert_eq!(
            out,
            HoldActionOutcome::Applied {
                card_id: "C00014".into(),
                lineage_id: "L1".into(),
                next_state: "waiting".into(),
            }
        );
        let card = read::get_card(&conn, "C00014").unwrap().unwrap();
        assert_eq!(card.state, "waiting");
        assert!(card.hold_kind.is_none());
        let lin = read::list_lineages(&conn, "R1", None)
            .unwrap()
            .pop()
            .unwrap();
        assert!(!lin.held);
        assert_eq!(lin.strikes, 0);
        assert!(
            read::kv_get(&conn, &hint_kv_key("C00014"))
                .unwrap()
                .is_some()
        );

        // Second call on now-waiting card is Stale.
        assert_eq!(
            retry_with_hint(&mut conn, "C00014", "again", NOW + 1.0).unwrap(),
            HoldActionOutcome::Stale
        );
    }

    /// C00014 failed three times. C00015, of the same lineage and never tried, was held with
    /// it. `own` is how many of the three failures were C00015's.
    fn hold_sibling_along(conn: &mut Connection, own: usize) {
        orch_store::write(conn, |tx| {
            tx.execute(
                "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
                 hold_reason, hold_kind, created_at, updated_at) \
                 SELECT 'C00015', goal_id, repo_id, lineage_id, 'sibling', kind, spec, state, \
                 hold_reason, hold_kind, created_at, updated_at FROM cards WHERE id = 'C00014'",
                [],
            )?;
            tx.execute("UPDATE lineages SET strikes = 0 WHERE id = 'L1'", [])?;
            for i in 0..3 {
                let card = if i < own { "C00015" } else { "C00014" };
                work::add_strike(
                    tx,
                    "L1",
                    &work::Strike {
                        card_id: Some(card),
                        test_ids: &[],
                        attempt_id: None,
                        verdict_id: None,
                        reason: Some("acceptance"),
                    },
                    NOW - 10.0,
                )?;
            }
            events::emit(
                tx,
                "held",
                Level::High,
                &BTreeMap::from([("card".to_owned(), "C00014".to_owned())]),
                json!({"strikes": 3, "cards": ["C00014", "C00015"]})
                    .as_object()
                    .unwrap(),
                NOW - 10.0,
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    }

    /// The person is asked once for a lineage held after three failures. Whatever they
    /// answer, the cards that only waited behind the failed one go on.
    #[test]
    fn an_answered_strike_hold_releases_the_cards_held_along_with_it() {
        const TREE: &str = "2222222222222222222222222222222222222222";
        let fixed: Release = |conn| {
            let source = WorkspaceSource {
                base_sha: Some("1111111111111111111111111111111111111111"),
                start_tree: Some("4b825dc642cb6eb9a060e54bf8d69288fbee4904"),
                ..WorkspaceSource::default()
            };
            record_workspace_opened_with_tree(conn, "C00014", "/tmp/ws/C00014", &source, NOW)?;
            complete_workspace_fix_with_tree(conn, "C00014", TREE, &[], None, &[], NOW)
        };
        let replanned: Release = |conn| {
            attach_two_card_replan(conn, &[]);
            accept_replan(conn, "C00014", NOW)
        };
        let skipped: Release = |conn| skip_card(conn, "C00014", NOW);
        for release in RELEASES.into_iter().chain([fixed, replanned, skipped]) {
            let (_dir, mut conn) = setup_held_db();
            hold_sibling_along(&mut conn, 0);
            assert!(events::held_since(&conn).unwrap().contains_key("C00015"));
            let out = release(&mut conn).unwrap();
            assert!(matches!(out, HoldActionOutcome::Applied { .. }), "{out:?}");
            let sibling = read::get_card(&conn, "C00015").unwrap().unwrap();
            assert_eq!(
                (sibling.state.as_str(), sibling.hold_kind),
                ("waiting", None)
            );
            assert!(!read::get_lineage(&conn, "L1").unwrap().unwrap().held);
            assert!(events::held_since(&conn).unwrap().is_empty());
        }
    }

    /// Skipping one failed card says nothing about another that failed too.
    #[test]
    fn a_card_with_failures_of_its_own_stays_held_when_another_is_skipped() {
        let (_dir, mut conn) = setup_held_db();
        hold_sibling_along(&mut conn, 1);
        skip_card(&mut conn, "C00014", NOW).unwrap();
        let sibling = read::get_card(&conn, "C00015").unwrap().unwrap();
        assert_eq!(sibling.state, "held");
        let lineage = read::get_lineage(&conn, "L1").unwrap().unwrap();
        assert!(lineage.held);
        assert_eq!(lineage.strikes, 3);
    }

    /// A retry starts the count of the whole lineage anew, so no card of it stays behind with
    /// failures that no longer count.
    #[test]
    fn a_retry_also_releases_a_card_with_failures_of_its_own() {
        for release in RELEASES {
            let (_dir, mut conn) = setup_held_db();
            hold_sibling_along(&mut conn, 1);
            release(&mut conn).unwrap();
            let sibling = read::get_card(&conn, "C00015").unwrap().unwrap();
            assert_eq!(sibling.state, "waiting");
            let lineage = read::get_lineage(&conn, "L1").unwrap().unwrap();
            assert_eq!((lineage.held, lineage.strikes), (false, 0));
            assert!(work::open_strikes(&conn, "L1").unwrap().is_empty());
        }
    }

    #[test]
    fn retry_with_route_pins_existing_offering_and_rejects_unknown_offering() {
        let (_dir, mut conn) = setup_held_db();
        assert_eq!(
            retry_with_route(&mut conn, "C00014", "missing-route", NOW).unwrap(),
            HoldActionOutcome::NotFound
        );
        let out = retry_with_route(&mut conn, "C00014", "offering-b", NOW + 1.0).unwrap();
        assert_eq!(
            out,
            HoldActionOutcome::Applied {
                card_id: "C00014".into(),
                lineage_id: "L1".into(),
                next_state: "waiting".into(),
            }
        );
        let v4_fields = v4::get_card_v4_fields(&conn, "C00014").unwrap().unwrap();
        assert_eq!(v4_fields.pinned_offering.as_deref(), Some("offering-b"));
    }

    #[test]
    fn edit_card_merges_spec_and_unholds_while_rejecting_mismatched_id_and_invalid_spec() {
        let (_dir, mut conn) = setup_held_db();
        assert!(edit_card(&mut conn, "C00014", r#"{"id":"C00099"}"#, false, NOW).is_err());

        // Invalid CardSpec field type (owns_paths: 42) must fail and preserve hold + spec.
        assert!(matches!(
            edit_card(&mut conn, "C00014", r#"{"owns_paths":42}"#, false, NOW),
            Err(HoldActionError::Invalid(_))
        ));
        let still_held = read::get_card(&conn, "C00014").unwrap().unwrap();
        assert_eq!(still_held.state, "held");
        assert_eq!(
            still_held.spec["instructions"],
            "Return 401 on missing user."
        );

        let out = edit_card(
            &mut conn,
            "C00014",
            r#"{"instructions":"Handle unknown user as 401.","owns_paths":["src/auth.rs"]}"#,
            false,
            NOW + 1.0,
        )
        .unwrap();
        assert_eq!(
            out,
            HoldActionOutcome::Applied {
                card_id: "C00014".into(),
                lineage_id: "L1".into(),
                next_state: "waiting".into(),
            }
        );
        let card = read::get_card(&conn, "C00014").unwrap().unwrap();
        assert_eq!(card.spec["title"], "Fix 401 login");
        assert_eq!(card.spec["instructions"], "Handle unknown user as 401.");
        assert_eq!(card.spec["owns_paths"], json!(["src/auth.rs"]));
    }

    #[test]
    fn a_whole_card_replaces_the_stored_one() {
        let (_dir, mut conn) = setup_held_db();
        conn.execute_batch(
            "INSERT INTO cards(id, goal_id, repo_id, lineage_id, slug, kind, spec, state, created_at, updated_at)
               SELECT 'C00015', goal_id, repo_id, lineage_id, 'other', kind, spec, 'waiting', 0, 0
               FROM cards WHERE id = 'C00014';
             INSERT INTO card_deps(card_id, depends_on) VALUES ('C00014', 'C00015');
             UPDATE cards SET spec = json_set(spec, '$.depends_on', json('[\"C00015\"]'), '$.milestone', 'M2')
               WHERE id = 'C00014';",
        )
        .unwrap();
        let stored = |conn: &Connection| read::get_card(conn, "C00014").unwrap().unwrap();
        let mut text = stored(&conn).spec;
        let fields = text.as_object_mut().unwrap();
        fields.remove("depends_on").unwrap();
        fields.remove("milestone").unwrap();
        edit_card(&mut conn, "C00014", &text.to_string(), true, NOW).unwrap();
        let spec = stored(&conn).spec;
        assert_eq!(spec["depends_on"], json!([]));
        assert!(spec.get("milestone").is_none(), "{spec}");
        let waits: i64 = conn
            .query_row(
                "SELECT count(*) FROM card_deps WHERE card_id = 'C00014'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(waits, 0);
    }

    /// The card stays as it was, held and with its failures.
    #[test]
    fn an_edit_cannot_take_what_a_card_of_its_kind_needs() {
        let (_dir, mut conn) = setup_held_db();
        insert_test_and_build(&mut conn);
        conn.execute_batch(
            r#"UPDATE cards SET state = 'held', hold_kind = 'strikes', spec = json_set(spec,
                 '$.done_criteria', json('[{"runner":"pytest","argv":["pytest","tests"]}]'))
               WHERE id = 'C00091';
               UPDATE lineages SET held = 1, strikes = 3 WHERE id = 'L8';"#,
        )
        .unwrap();
        let seen = |conn: &Connection| {
            let card = read::get_card(conn, "C00091").unwrap().unwrap();
            let lineage = read::get_lineage(conn, "L8").unwrap().unwrap();
            (card.state, card.spec, lineage.held, lineage.strikes)
        };
        let before = seen(&conn);
        for field in ["acceptance", "done_criteria"] {
            let mut card = before.1.clone();
            card.as_object_mut().unwrap().remove(field).unwrap();
            let refused = edit_card(&mut conn, "C00091", &card.to_string(), true, NOW);
            assert!(
                matches!(refused, Err(HoldActionError::Invalid(_))),
                "{field}"
            );
            assert_eq!(seen(&conn), before, "{field}");
        }
        let empty = r#"{"acceptance":{"card":"C00090","paths":["tests/**"],"test_ids":[]}}"#;
        assert!(edit_card(&mut conn, "C00091", empty, false, NOW).is_err());
        assert_eq!(seen(&conn), before);
        let mut card = before.1.clone();
        card["instructions"] = json!("Make them pass, slowly.");
        edit_card(&mut conn, "C00091", &card.to_string(), true, NOW).unwrap();
        assert_ne!(seen(&conn).0, "held");
    }

    #[test]
    fn the_finish_briefing_lists_what_an_edit_or_a_skip_changed_of_the_request() {
        let (_dir, mut conn) = setup_held_db();
        let listed = |conn: &mut Connection| {
            let made = crate::uxview::briefing::generate_goal_done_briefing(
                conn,
                None,
                "G1",
                0.7,
                NOW + 9.0,
            );
            let rows = made.unwrap().unwrap().amendments;
            rows.into_iter()
                .map(|a| (a.kind, a.tests.join(" "), a.decided_by))
                .collect::<Vec<_>>()
        };
        let row = |kind: &str, tests: &str| (kind.to_owned(), tests.to_owned(), "human".to_owned());
        let edit = |conn: &mut Connection, patch: &str| {
            conn.execute("UPDATE cards SET state = 'held'", []).unwrap();
            edit_card(conn, "C00014", patch, false, NOW + 1.0).unwrap();
        };
        let tests = |ids: &str| {
            format!(r#"{{"acceptance":{{"card":"C1","paths":["tests/*"],"test_ids":{ids}}}}}"#)
        };
        edit(&mut conn, r#"{"timeout_min":60}"#);
        assert_eq!(listed(&mut conn), [], "it only runs longer");
        edit(&mut conn, &tests(r#"["t::a","t::b"]"#));
        edit(&mut conn, r#"{"instructions":"Unknown users get 401."}"#);
        edit(&mut conn, &tests(r#"["t::a"]"#));
        let criteria = |argv: &str, proof: &str| {
            format!(r#"{{"done_criteria":[{{"runner":"pytest","argv":[{argv}]}}{proof}]}}"#)
        };
        let argv = r#""pytest","tests/a.py""#;
        edit(&mut conn, &criteria(argv, r#",{"proof":"m1-cli-1"}"#));
        assert_eq!(
            listed(&mut conn),
            [
                row("weaken", "t::b"),
                row("strengthen", "t::a t::b"),
                row("neutral", "t::a t::b"),
                row("strengthen", "t::a"),
            ]
        );
        edit(&mut conn, &criteria(argv, ""));
        let less = listed(&mut conn);
        assert_eq!(less[1], row("weaken", "t::a"), "a proof is gone");
        conn.execute("UPDATE cards SET state = 'held'", []).unwrap();
        skip_card(&mut conn, "C00014", NOW + 2.0).unwrap();
        let skipped = listed(&mut conn);
        assert_eq!(skipped[..2], [row("weaken", "t::b"), row("weaken", "t::a")]);
    }

    #[test]
    fn emit_failure_rolls_back_card_lineage_and_hint_atomically() {
        let (_dir, mut conn) = setup_held_db();
        conn.execute(
            "CREATE TRIGGER fail_unheld_emit BEFORE INSERT ON events \
             WHEN NEW.kind = 'unheld' \
             BEGIN SELECT RAISE(ABORT, 'injected emit failure'); END",
            [],
        )
        .unwrap();

        let err = retry_with_hint(&mut conn, "C00014", "Try null check", NOW);
        assert!(err.is_err());

        // Card, lineage, strikes, and hint kv must all be rolled back untouched.
        let card = read::get_card(&conn, "C00014").unwrap().unwrap();
        assert_eq!(card.state, "held");
        let lin = read::list_lineages(&conn, "R1", None)
            .unwrap()
            .pop()
            .unwrap();
        assert!(lin.held);
        assert_eq!(lin.strikes, 3);
        assert!(
            read::kv_get(&conn, &hint_kv_key("C00014"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn an_unchanged_workspace_submission_records_no_attempt_and_keeps_the_workspace_open() {
        let (_d, mut conn) = setup_held_db();
        let start = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
        record_workspace_opened_with_tree(
            &mut conn,
            "C00014",
            "/tmp/ws/C00014",
            &WorkspaceSource {
                base_sha: Some("1111111111111111111111111111111111111111"),
                start_tree: Some(start),
                ..WorkspaceSource::default()
            },
            NOW,
        )
        .unwrap();
        let attempts = |conn: &Connection| -> i64 {
            conn.query_row("SELECT COUNT(*) FROM attempts", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(
            complete_workspace_fix_with_tree(&mut conn, "C00014", start, &[], None, &[], NOW + 1.0)
                .unwrap(),
            HoldActionOutcome::NoChanges {
                card_id: "C00014".into()
            }
        );
        assert_eq!(attempts(&conn), 0);
        assert_eq!(
            read::get_card(&conn, "C00014").unwrap().unwrap().state,
            "held"
        );
        // The workspace is still open, so a real change can be submitted afterwards.
        let changed = "2222222222222222222222222222222222222222";
        assert!(matches!(
            complete_workspace_fix_with_tree(
                &mut conn,
                "C00014",
                changed,
                &[],
                None,
                &[],
                NOW + 2.0
            )
            .unwrap(),
            HoldActionOutcome::Applied { .. }
        ));
        assert_eq!(attempts(&conn), 1);
        // No worker's tree was in the folder: the person wrote all of it.
        assert_eq!(
            read::kv_get(&conn, "attempt:A1:builder").unwrap(),
            Some(json!({"model_vendor": "human", "model": "human"}))
        );
    }

    #[test]
    fn a_fix_of_work_by_an_unknown_model_leaves_the_card_held() {
        let (_d, mut conn) = setup_held_db();
        let id = |c: &str| c.repeat(40);
        conn.execute(
            "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, base_sha, \
             start_tree, started_at, ended_at, outcome, result_tree) \
             VALUES ('A1', 'C00014', 'L1', 'build', 'gone', 'local', ?1, ?1, 1.0, 2.0, 'failed', ?2)",
            (id("1"), id("2")),
        )
        .unwrap();
        let source = WorkspaceSource {
            base_sha: Some(&id("1")),
            start_tree: Some(&id("1")),
            source_tree: Some(&id("2")),
            attempt: Some("A1"),
            ..WorkspaceSource::default()
        };
        record_workspace_opened_with_tree(&mut conn, "C00014", "/tmp/ws/C00014", &source, NOW)
            .unwrap();
        // No judge could be chosen for it, so it may not leave the hold.
        let tree = id("3");
        let fix = complete_workspace_fix_with_tree(&mut conn, "C00014", &tree, &[], None, &[], NOW);
        assert!(fix.is_err(), "{fix:?}");
        let card = read::get_card(&conn, "C00014").unwrap().unwrap();
        assert_eq!(card.state, "held");
        let attempts = read::list_attempts_for_card(&conn, "C00014").unwrap();
        assert_eq!(attempts.len(), 1);
    }

    #[test]
    fn a_card_undone_after_its_goal_was_done_takes_the_goal_along_when_it_goes_on() {
        let landed = |conn: &mut Connection| {
            orch_store::write(conn, |tx| {
                work::set_goal_state(tx, "G1", "done", NOW - 5.0)?;
                orch_store::v4::set_goal_phase(tx, "G1", "landed", NOW - 5.0)?;
                orch_store::v4::insert_briefing(
                    tx,
                    &orch_store::v4::BriefingRow {
                        id: "B1".into(),
                        scope: "goal_done".into(),
                        goal_id: Some("G1".into()),
                        period_from: NOW - 100.0,
                        period_to: NOW - 5.0,
                        payload: json!({}),
                        read_at: None,
                        created_at: NOW - 5.0,
                    },
                )?;
                tx.execute(
                    "UPDATE cards SET hold_kind = 'human_undo', hold_reason = 'human_undo'",
                    [],
                )
                .map_err(StoreError::from)
            })
            .unwrap();
        };
        let goal = |conn: &Connection| {
            let state = read::get_goal(conn, "G1").unwrap().unwrap().state;
            let meta = orch_store::v4::get_goal_v4_meta(conn, "G1").unwrap();
            let unread = orch_store::v4::count_unread_briefings(conn).unwrap();
            (state, meta.unwrap().phase, unread)
        };
        // Its briefing told of the work as it was before the undo.
        let running = ("active".to_owned(), "running".to_owned(), 0);
        let done = ("done".to_owned(), "landed".to_owned(), 1);

        let (_d1, mut hinted) = setup_held_db();
        landed(&mut hinted);
        retry_with_hint(&mut hinted, "C00014", "keep the old name", NOW).unwrap();
        assert_eq!(goal(&hinted), running);

        let (_d2, mut fixed) = setup_held_db();
        landed(&mut fixed);
        let source = WorkspaceSource {
            base_sha: Some("1111111111111111111111111111111111111111"),
            start_tree: Some("4b825dc642cb6eb9a060e54bf8d69288fbee4904"),
            ..WorkspaceSource::default()
        };
        record_workspace_opened_with_tree(&mut fixed, "C00014", "/tmp/ws/C00014", &source, NOW)
            .unwrap();
        let tree = "2222222222222222222222222222222222222222";
        let failed = ["verification_failed".to_owned()];
        complete_workspace_fix_with_tree(&mut fixed, "C00014", tree, &[], None, &failed, NOW)
            .unwrap();
        assert_eq!(goal(&fixed), done);
        complete_workspace_fix_with_tree(&mut fixed, "C00014", tree, &[], None, &[], NOW).unwrap();
        assert_eq!(goal(&fixed), running);

        // Without the card the goal is as done as it was.
        let (_d3, mut skipped) = setup_held_db();
        landed(&mut skipped);
        skip_card(&mut skipped, "C00014", NOW).unwrap();
        assert_eq!(goal(&skipped), done);
    }

    #[test]
    fn accept_replan_skip_card_and_workspace_roundtrip_work_atomically() {
        // 1. Workspace open + done lifecycle.
        let (_d1, mut c1) = setup_held_db();
        assert_eq!(
            complete_workspace_fix(&mut c1, "C00014", NOW).unwrap(),
            HoldActionOutcome::Stale
        );
        assert_eq!(
            record_workspace_opened(&mut c1, "C00014", "/tmp/ws/C00014", NOW + 1.0).unwrap(),
            HoldActionOutcome::WorkspaceOpened {
                card_id: "C00014".into(),
                workspace_path: "/tmp/ws/C00014".into(),
                put_back: Vec::new(),
                moved_to: None,
            }
        );
        assert_eq!(
            read::get_card(&c1, "C00014").unwrap().unwrap().state,
            "held"
        );
        assert_eq!(
            complete_workspace_fix(&mut c1, "C00014", NOW + 2.0).unwrap(),
            HoldActionOutcome::Applied {
                card_id: "C00014".into(),
                lineage_id: "L1".into(),
                next_state: "waiting".into(),
            }
        );

        // 2. Accept replan rejects when no PremiseReport replan exists, preserving card & strikes.
        let (_d2, mut c2) = setup_held_db();
        assert!(matches!(
            accept_replan(&mut c2, "C00014", NOW),
            Err(HoldActionError::Invalid(_))
        ));
        assert_eq!(
            read::get_card(&c2, "C00014").unwrap().unwrap().state,
            "held"
        );
        let l1_unchanged = read::list_lineages(&c2, "R1", None)
            .unwrap()
            .into_iter()
            .find(|l| l.id == "L1")
            .unwrap();
        assert!(l1_unchanged.held);
        assert_eq!(l1_unchanged.strikes, 3);

        // Attach a validated 2-card premise replan to an attempt on C00014 and accept it.
        attach_two_card_replan(&mut c2, &[]);

        assert_eq!(
            accept_replan(&mut c2, "C00014", NOW).unwrap(),
            HoldActionOutcome::Applied {
                card_id: "C00014".into(),
                lineage_id: "L1".into(),
                next_state: "cancelled".into(),
            }
        );
        assert!(
            read::kv_get(&c2, &replan_kv_key("C00014"))
                .unwrap()
                .is_some()
        );
        // Original card is cancelled, original lineage preserves strikes = 3, and 2 replacement
        // cards exist with valid CardSpec + wired card_deps.
        assert_eq!(
            read::get_card(&c2, "C00014").unwrap().unwrap().state,
            "cancelled"
        );
        let l1_after = read::list_lineages(&c2, "R1", None)
            .unwrap()
            .into_iter()
            .find(|l| l.id == "L1")
            .unwrap();
        assert!(!l1_after.held);
        assert_eq!(
            l1_after.strikes, 3,
            "accept_replan must preserve original lineage strike history"
        );
        let active_cards: Vec<_> = read::list_cards(
            &c2,
            read::CardFilter {
                goal_id: Some("G1"),
                ..read::CardFilter::default()
            },
        )
        .unwrap()
        .into_iter()
        .filter(|c| c.state != "cancelled")
        .collect();
        assert_eq!(active_cards.len(), 2);
        let first = active_cards
            .iter()
            .find(|c| c.slug == "auth-contract")
            .expect("missing replacement card auth-contract");
        let second = active_cards
            .iter()
            .find(|c| c.slug == "auth-tests")
            .expect("missing replacement card auth-tests");
        assert_eq!(first.state, "ready");
        assert_eq!(second.state, "waiting");
        let second_db_deps = read::card_dependencies(&c2, &second.id).unwrap();
        assert_eq!(second_db_deps, vec![first.id.clone()]);
        let mut first_card =
            crate::manager::codec::card_from_row(first).expect("first replacement must decode");
        let second_card =
            crate::manager::codec::card_from_row(second).expect("second replacement must decode");
        assert_eq!(first_card.spec.owns_paths, vec!["src/auth/**"]);
        assert_eq!(second_card.spec.owns_paths, vec!["src/auth/**"]);
        assert_eq!(first.lineage_id, second.lineage_id);
        let replan_lineage = read::get_lineage(&c2, &first.lineage_id).unwrap().unwrap();
        assert_eq!(replan_lineage.owns_paths, vec!["src/auth/**"]);
        assert_eq!(second_card.spec.depends_on, second_db_deps);
        assert!(
            !crate::manager::rules::deps_ready(
                &second_card,
                &[first_card.clone(), second_card.clone()],
            ),
            "dependent replacement card must wait while predecessor is ready"
        );
        first_card.state = orch_contract::CardState::Merged;
        assert!(
            crate::manager::rules::deps_ready(&second_card, &[first_card, second_card.clone()],),
            "dependent replacement card must become ready once predecessor is merged"
        );

        // 3. Skip card cancels card.
        let (_d3, mut c3) = setup_held_db();
        assert_eq!(
            skip_card(&mut c3, "C00014", NOW).unwrap(),
            HoldActionOutcome::Applied {
                card_id: "C00014".into(),
                lineage_id: "L1".into(),
                next_state: "cancelled".into(),
            }
        );
    }

    #[test]
    fn edit_card_validates_and_syncs_depends_on_and_rejects_missing_or_cyclic_deps() {
        let (_dir, mut conn) = setup_held_db();
        // Add two sibling cards in G1:
        // - C00015 ("downstream") depends on C00014 (so making C00014 depend on C00015 is a cycle)
        // - C00016 ("prereq") has no deps (valid prerequisite for C00014)
        orch_store::write(&mut conn, |tx| {
            work::insert_lineage(tx, "L2", "R1", &[], &[], NOW - 90.0)?;
            let spec_down = crate::manager::codec::spec_to_value(&crate::model::CardSpec::new(
                "downstream",
                crate::model::CardKind::Build,
                "Downstream",
                "Depends on C00014",
            ));
            let spec_pre = crate::manager::codec::spec_to_value(&crate::model::CardSpec::new(
                "prereq",
                crate::model::CardKind::Build,
                "Prereq",
                "Prerequisite card",
            ));
            work::insert_cards(
                tx,
                &[
                    work::NewCard {
                        id: "C00015",
                        goal_id: "G1",
                        repo_id: "R1",
                        lineage_id: "L2",
                        slug: "downstream",
                        kind: "build",
                        spec: &spec_down,
                        depends_on: &["C00014".to_owned()],
                        state: "waiting",
                        acceptance_ref: None,
                        acceptance_hashes: &[],
                        hold_reason: None,
                        hold_kind: None,
                        created_at: Some(NOW - 80.0),
                    },
                    work::NewCard {
                        id: "C00016",
                        goal_id: "G1",
                        repo_id: "R1",
                        lineage_id: "L2",
                        slug: "prereq",
                        kind: "build",
                        spec: &spec_pre,
                        depends_on: &[],
                        state: "ready",
                        acceptance_ref: None,
                        acceptance_hashes: &[],
                        hold_reason: None,
                        hold_kind: None,
                        created_at: Some(NOW - 80.0),
                    },
                ],
                NOW - 80.0,
            )
        })
        .unwrap();

        let original_spec = read::get_card(&conn, "C00014").unwrap().unwrap().spec;

        // 1. Unknown dependency is rejected while preserving hold, spec, lineage, and card_deps.
        let err_missing = edit_card(
            &mut conn,
            "C00014",
            r#"{"depends_on":["nonexistent"]}"#,
            false,
            NOW,
        );
        assert!(matches!(err_missing, Err(HoldActionError::Invalid(_))));
        let after_missing = read::get_card(&conn, "C00014").unwrap().unwrap();
        assert_eq!(after_missing.state, "held");
        assert_eq!(after_missing.spec, original_spec);
        assert!(read::card_dependencies(&conn, "C00014").unwrap().is_empty());

        // 2. Mutual dependency cycle (C00014 -> C00015 -> C00014) is rejected atomically.
        let err_cycle = edit_card(
            &mut conn,
            "C00014",
            r#"{"depends_on":["downstream"]}"#,
            false,
            NOW,
        );
        assert!(matches!(err_cycle, Err(HoldActionError::Invalid(_))));
        let after_cycle = read::get_card(&conn, "C00014").unwrap().unwrap();
        assert_eq!(after_cycle.state, "held");
        assert_eq!(after_cycle.spec, original_spec);
        assert!(read::card_dependencies(&conn, "C00014").unwrap().is_empty());
        let lin_l1 = read::list_lineages(&conn, "R1", None)
            .unwrap()
            .into_iter()
            .find(|l| l.id == "L1")
            .unwrap();
        assert!(lin_l1.held);
        assert_eq!(lin_l1.strikes, 3);

        // 3. Valid dependency update updates BOTH spec and card_deps in the same transaction.
        let ok = edit_card(
            &mut conn,
            "C00014",
            r#"{"depends_on":["prereq"]}"#,
            false,
            NOW + 1.0,
        )
        .unwrap();
        assert_eq!(
            ok,
            HoldActionOutcome::Applied {
                card_id: "C00014".into(),
                lineage_id: "L1".into(),
                next_state: "waiting".into(),
            }
        );
        let after_ok = read::get_card(&conn, "C00014").unwrap().unwrap();
        assert_eq!(after_ok.state, "waiting");
        assert_eq!(after_ok.spec["depends_on"], json!(["C00016"]));
        assert_eq!(
            read::card_dependencies(&conn, "C00014").unwrap(),
            vec!["C00016".to_owned()]
        );
        let decoded_target = crate::manager::codec::card_from_row(&after_ok).unwrap();
        let prereq_row = read::get_card(&conn, "C00016").unwrap().unwrap();
        let mut prereq_card = crate::manager::codec::card_from_row(&prereq_row).unwrap();
        assert!(!crate::manager::rules::deps_ready(
            &decoded_target,
            &[prereq_card.clone(), decoded_target.clone()]
        ));
        prereq_card.state = crate::model::CardState::Merged;
        assert!(crate::manager::rules::deps_ready(
            &decoded_target,
            &[prereq_card, decoded_target.clone()]
        ));
    }

    #[test]
    fn retry_with_route_clears_retry_backoff_and_rejects_disabled_or_stopped_routes() {
        let (dir, mut conn) = setup_held_db();
        // Seed a disabled offering and a stale CardRetry blocking `google` for 1 hour.
        let mut blocked_vendors = std::collections::BTreeSet::new();
        blocked_vendors.insert("google".to_owned());
        let mut avoid = std::collections::BTreeSet::new();
        avoid.insert("offering-b".to_owned());
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO offerings(id, harness, route, model_alias, model, model_vendor, \
                 limit_owner, in_config, disabled, updated_at) \
                 VALUES ('offering-disabled', 'agy', 'r', 'a', 'm', 'google', 'o', 1, 1, ?1)",
                [NOW - 50.0],
            )?;
            work::save_card_retry(
                tx,
                "C00014",
                &work::CardRetry {
                    not_before: NOW + 3_600.0,
                    blocked_vendors,
                    avoid,
                    ..work::CardRetry::default()
                },
                NOW - 10.0,
            )?;
            Ok(())
        })
        .unwrap();

        // 1. Disabled offering is rejected while preserving hold and CardRetry.
        assert!(matches!(
            retry_with_route(&mut conn, "C00014", "offering-disabled", NOW),
            Err(HoldActionError::Invalid(_))
        ));
        assert_eq!(
            read::get_card(&conn, "C00014").unwrap().unwrap().state,
            "held"
        );
        let retry_still = work::get_card_retry(&conn, "C00014").unwrap().unwrap();
        assert!(retry_still.not_before > NOW);
        assert!(retry_still.blocked_vendors.contains("google"));

        // 2. Vendor-stopped offering is rejected while preserving hold.
        orch_store::write(&mut conn, |tx| {
            orch_store::write::add_stop(
                tx,
                orch_store::write::StopScope::Vendor,
                Some("google"),
                NOW - 5.0,
            )
            .map(|_| ())
        })
        .unwrap();
        assert!(matches!(
            retry_with_route(&mut conn, "C00014", "offering-b", NOW),
            Err(HoldActionError::Invalid(_))
        ));
        assert_eq!(
            read::get_card(&conn, "C00014").unwrap().unwrap().state,
            "held"
        );

        // 3. Once vendor stop is cleared, retry_with_route succeeds AND clears CardRetry so
        //    `offering-b` (`google`) is immediately eligible for scheduler dispatch.
        orch_store::write(&mut conn, |tx| {
            orch_store::write::clear_stop(
                tx,
                orch_store::write::StopScope::Vendor,
                Some("google"),
                NOW,
            )
            .map(|_| ())
        })
        .unwrap();
        let out = retry_with_route(&mut conn, "C00014", "offering-b", NOW + 1.0).unwrap();
        assert_eq!(
            out,
            HoldActionOutcome::Applied {
                card_id: "C00014".into(),
                lineage_id: "L1".into(),
                next_state: "waiting".into(),
            }
        );
        let retry_after = work::get_card_retry(&conn, "C00014")
            .unwrap()
            .unwrap_or_default();
        assert!(
            retry_after.not_before <= NOW + 1.0,
            "stale not_before backoff must be cleared on explicit retry"
        );
        assert!(
            !retry_after.blocked_vendors.iter().any(|v| v == "google"),
            "stale blocked_vendors must be cleared on explicit route retry"
        );
        assert!(retry_after.avoid.is_empty());

        // 4. Verify the real scheduler (`Engine::route`) actually selects pinned `offering-b`
        //    over an alternative higher-priority offering once the card enters `ready`.
        orch_store::write(&mut conn, |tx| {
            tx.execute("UPDATE cards SET state = 'ready' WHERE id = 'C00014'", [])?;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            planned(&dir, &mut conn, NOW + 2.0).as_deref(),
            Some("offering-b")
        );
    }

    /// The route the scheduler gives C00014 at `now`, with `offering-a` ahead of `offering-b`.
    fn planned(dir: &tempfile::TempDir, conn: &mut Connection, now: f64) -> Option<String> {
        let git_runner = crate::gitops::Git::new(
            &dir.path().join("gitconfig"),
            crate::gitops::GitOptions::default(),
        )
        .unwrap();
        let git = crate::gitops::Canonical::new(git_runner, &dir.path().join("can.git"));
        let offering = |id: &str, vendor: &str| crate::router::Offering {
            id: id.into(),
            harness: "fake".into(),
            route: "sub".into(),
            model_alias: vendor.into(),
            model: format!("{vendor}-model"),
            effort: None,
            model_vendor: vendor.into(),
            limit_owner: id.into(),
        };
        let offerings = [
            offering("offering-a", "anthropic"),
            offering("offering-b", "google"),
        ];
        let row = read::get_card(conn, "C00014").unwrap().unwrap();
        let card = crate::manager::codec::card_from_row(&row).unwrap();
        let clock = FixedClock(now);
        let engine = crate::manager::Engine::for_phase_test(
            conn, "R1", &git, &offerings, &offerings, &clock,
        );
        let picked = engine
            .planned_route_for_test(std::slice::from_ref(&card), &card)
            .unwrap();
        picked.map(|(offering, _)| offering.id)
    }

    /// The scheduler keeps a build away from the author of its tests and from a route that
    /// just failed. Neither stands in the way of the route a person picked.
    #[test]
    fn a_picked_route_wins_over_the_tests_author_and_a_transient_failure() {
        let (dir, mut conn) = setup_held_db();
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
                 created_at, updated_at) \
                 SELECT 'C00013', goal_id, repo_id, lineage_id, 'test-401', 'test', '{}', \
                 'pinned', 1, 1 FROM cards WHERE id = 'C00014'",
                [],
            )?;
            tx.execute(
                "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, \
                 base_sha, start_tree, started_at, ended_at, outcome, result_tree) \
                 VALUES ('A00001', 'C00013', 'L1', 'test', 'offering-b', 'local', 'b', 's', 1, \
                 2, 'succeeded', 't')",
                [],
            )?;
            tx.execute(
                "UPDATE cards SET spec = json_set(spec, '$.acceptance', json( \
                 '{\"card\":\"C00013\",\"paths\":[\"tests/**\"],\"test_ids\":[\"test_401\"]}')) \
                 WHERE id = 'C00014'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let ready = |conn: &Connection| {
            conn.execute("UPDATE cards SET state = 'ready' WHERE id = 'C00014'", [])
                .unwrap()
        };
        retry_with_hint(&mut conn, "C00014", "Return 401", NOW).unwrap();
        ready(&conn);
        assert_eq!(
            planned(&dir, &mut conn, NOW).as_deref(),
            Some("offering-a"),
            "without a pick the author of the tests stays out"
        );

        conn.execute("UPDATE cards SET state = 'held' WHERE id = 'C00014'", [])
            .unwrap();
        retry_with_route(&mut conn, "C00014", "offering-b", NOW).unwrap();
        ready(&conn);
        assert_eq!(planned(&dir, &mut conn, NOW).as_deref(), Some("offering-b"));

        orch_store::write(&mut conn, |tx| {
            let retry = work::CardRetry {
                not_before: NOW + 30.0,
                avoid: ["offering-b".to_owned()].into(),
                ..work::CardRetry::default()
            };
            work::save_card_retry(tx, "C00014", &retry, NOW)
        })
        .unwrap();
        assert_eq!(planned(&dir, &mut conn, NOW), None);
        assert_eq!(
            planned(&dir, &mut conn, NOW + 30.0).as_deref(),
            Some("offering-b")
        );
    }

    struct FixedClock(f64);
    impl crate::manager::ports::Clock for FixedClock {
        fn now(&self) -> f64 {
            self.0
        }
    }

    fn insert_replan_test_blueprint(
        tx: &Transaction<'_>,
        goal_id: &str,
        version: i64,
        hash: &str,
        zones: Vec<(&str, Vec<&str>)>,
        confirmed_at: Option<f64>,
    ) -> Result<(), StoreError> {
        let work_plan = orch_contract::WorkPlan {
            zones: zones
                .into_iter()
                .map(|(zone_id, paths)| orch_contract::WorkZone {
                    zone_id: zone_id.to_owned(),
                    name: orch_contract::DisplayText::new(
                        zone_id,
                        orch_contract::TextOrigin::Model,
                    ),
                    owns_paths: paths.into_iter().map(str::to_owned).collect(),
                })
                .collect(),
            milestones: Vec::new(),
            landing: orch_contract::LandingPlan {
                target: orch_contract::LandingTarget::Branch,
                branch: format!("orch/{goal_id}"),
                remote: None,
                auto_apply: false,
                available: vec![orch_contract::LandingTarget::Branch],
                remote_public: None,
            },
            limits: orch_contract::LimitPlan {
                preset: orch_contract::LimitPreset::Reserve20,
                human_reserve_pct: 20,
                allow_api_fallback: false,
                time_box_min: None,
            },
        };
        orch_store::v4::insert_blueprint(
            tx,
            &orch_store::v4::BlueprintRow {
                goal_id: goal_id.to_owned(),
                version,
                hash: hash.to_owned(),
                form: "cli".to_owned(),
                form_label: None,
                approval_mode: "review_important".to_owned(),
                summary: json!({}),
                contracts: json!({ "work": serde_json::to_value(&work_plan).unwrap() }),
                skeleton: Vec::new(),
                field_origins: BTreeMap::new(),
                quality: json!({}),
                violations: Vec::new(),
                applied_skills: Vec::new(),
                origin: "ai".to_owned(),
                made_by: None,
                confirmed_at,
                confirmed_by: confirmed_at.map(|_| "human".to_owned()),
                created_at: confirmed_at.unwrap_or(NOW - 10.0),
            },
        )
    }

    #[test]
    fn accept_replan_enforces_confirmed_blueprint_zones_and_lineage_keys() {
        let sample_eta = orch_contract::EtaEstimate {
            stage: "replan".into(),
            elapsed_s: 0,
            min_s: Some(60),
            max_s: Some(120),
            tier: Some(orch_contract::EstimateTier::Short),
            provisional: true,
            overrun_reason: None,
            from_history: false,
        };
        let make_report = |cards: Vec<orch_contract::PlanCard>| -> String {
            serde_json::to_string(&PremiseReport {
                card_id: "C00014".into(),
                attempt_id: "A00001".into(),
                premise: orch_contract::DisplayText::new(
                    "Split held card",
                    orch_contract::TextOrigin::Model,
                ),
                evidence: orch_contract::DisplayText::new(
                    "Repeated failure",
                    orch_contract::TextOrigin::Model,
                ),
                proposal: orch_contract::DisplayText::new(
                    "Replace with scoped cards",
                    orch_contract::TextOrigin::Model,
                ),
                reviewer: None,
                replan: Some(PlanPreview {
                    cards,
                    review_rounds: 1,
                    violations: Vec::new(),
                    m1_eta: sample_eta.clone(),
                    total_eta: sample_eta.clone(),
                    limit_safety: orch_contract::LimitSafety::Ok,
                    one_way: None,
                }),
                weakens_acceptance: false,
            })
            .unwrap()
        };
        let make_card = |slug: &str, zone_id: Option<&str>| orch_contract::PlanCard {
            card_id: None,
            slug: slug.to_owned(),
            title: orch_contract::DisplayText::new(slug, orch_contract::TextOrigin::Model),
            kind: crate::model::CardKind::Build,
            milestone: orch_contract::Milestone::M1,
            zone_id: zone_id.map(str::to_owned),
            depends_on: Vec::new(),
            playbook: orch_contract::PlaybookKind::Feature,
            arena: false,
            requirement_ids: None,
            difficulty: None,
            route: None,
            model: None,
            skills: None,
            notes: None,
        };

        // 1. Unknown zone_id must reject without cancelling C00014 or creating replacement cards.
        let (_dir1, mut conn1) = setup_held_db();
        let unknown_json = make_report(vec![make_card("bad-zone", Some("z9"))]);
        orch_store::write(&mut conn1, |tx| {
            insert_replan_test_blueprint(
                tx,
                "G1",
                1,
                "sha256:bp-replan-known",
                vec![("z1", vec!["src/**"])],
                Some(NOW - 50.0),
            )?;
            tx.execute(
                "INSERT INTO attempts \
                 (id, card_id, lineage_id, role, offering_id, host_id, base_sha, start_tree, \
                  started_at, mode, premise_json) \
                 VALUES ('A00001', 'C00014', 'L1', 'build', 'offering-b', 'local', \
                         '1111111111111111111111111111111111111111', \
                         '2222222222222222222222222222222222222222', ?1, 'premise_review', ?2)",
                (NOW - 5.0, &unknown_json),
            )?;
            Ok(())
        })
        .unwrap();
        assert!(matches!(
            accept_replan(&mut conn1, "C00014", NOW),
            Err(HoldActionError::Invalid(_))
        ));
        assert_eq!(
            read::get_card(&conn1, "C00014").unwrap().unwrap().state,
            "held"
        );
        assert_eq!(
            read::list_cards(
                &conn1,
                read::CardFilter {
                    goal_id: Some("G1"),
                    ..read::CardFilter::default()
                },
            )
            .unwrap()
            .len(),
            1
        );

        // 2. Confirmed v1 (`z1: src/**`, `slug:free: lib/**`) + later unconfirmed v2 (`z1: docs/**`):
        //    replacement cards must inherit v1's owns_paths (never v2) and separate
        //    Zone("slug:free") from unzoned CardSlug("free").
        let (_dir2, mut conn2) = setup_held_db();
        let valid_json = make_report(vec![
            make_card("replan-z1", Some("z1")),
            make_card("replan-zslug", Some("slug:free")),
            make_card("free", None),
        ]);
        orch_store::write(&mut conn2, |tx| {
            insert_replan_test_blueprint(
                tx,
                "G1",
                1,
                "sha256:bp-replan-v1",
                vec![("z1", vec!["src/**"]), ("slug:free", vec!["lib/**"])],
                Some(NOW - 50.0),
            )?;
            insert_replan_test_blueprint(
                tx,
                "G1",
                2,
                "sha256:bp-replan-v2-unconfirmed",
                vec![("z1", vec!["docs/**"]), ("slug:free", vec!["other/**"])],
                None,
            )?;
            tx.execute(
                "INSERT INTO attempts \
                 (id, card_id, lineage_id, role, offering_id, host_id, base_sha, start_tree, \
                  started_at, mode, premise_json) \
                 VALUES ('A00001', 'C00014', 'L1', 'build', 'offering-b', 'local', \
                         '1111111111111111111111111111111111111111', \
                         '2222222222222222222222222222222222222222', ?1, 'premise_review', ?2)",
                (NOW - 5.0, &valid_json),
            )?;
            Ok(())
        })
        .unwrap();
        assert!(matches!(
            accept_replan(&mut conn2, "C00014", NOW).unwrap(),
            HoldActionOutcome::Applied { .. }
        ));
        let active: Vec<_> = read::list_cards(
            &conn2,
            read::CardFilter {
                goal_id: Some("G1"),
                ..read::CardFilter::default()
            },
        )
        .unwrap()
        .into_iter()
        .filter(|c| c.state != "cancelled")
        .collect();
        assert_eq!(active.len(), 3);
        let z1_row = active.iter().find(|c| c.slug == "replan-z1").unwrap();
        let zslug_row = active.iter().find(|c| c.slug == "replan-zslug").unwrap();
        let free_row = active.iter().find(|c| c.slug == "free").unwrap();

        assert_eq!(
            crate::manager::codec::spec_from_value(&z1_row.spec)
                .unwrap()
                .owns_paths,
            vec!["src/**"]
        );
        assert_eq!(
            read::get_lineage(&conn2, &z1_row.lineage_id)
                .unwrap()
                .unwrap()
                .owns_paths,
            vec!["src/**"]
        );
        assert_ne!(zslug_row.lineage_id, free_row.lineage_id);
        assert_eq!(
            crate::manager::codec::spec_from_value(&zslug_row.spec)
                .unwrap()
                .owns_paths,
            vec!["lib/**"]
        );
        assert_eq!(
            read::get_lineage(&conn2, &zslug_row.lineage_id)
                .unwrap()
                .unwrap()
                .owns_paths,
            vec!["lib/**"]
        );
        assert!(
            crate::manager::codec::spec_from_value(&free_row.spec)
                .unwrap()
                .owns_paths
                .is_empty()
        );
        assert!(
            read::get_lineage(&conn2, &free_row.lineage_id)
                .unwrap()
                .unwrap()
                .owns_paths
                .is_empty()
        );
    }
}

#[cfg(test)]
mod offering_tests {
    use super::*;

    #[test]
    fn a_new_cli_version_does_not_turn_on_an_offering_off_after_a_leak() {
        const LEAKED: &str = "claude.claude_plan.leaked.default";
        const PLAIN: &str = "claude.claude_plan.plain.default";
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("cli/claude");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("state.json"), r#"{"current":"2.0.0"}"#).unwrap();
        let mut db = Connection::open_in_memory().unwrap();
        orch_store::migrate(&mut db).unwrap();
        orch_store::write(&mut db, |tx| {
            for id in [LEAKED, PLAIN] {
                orch_store::routes::disable(
                    tx,
                    &orch_store::routes::Offering {
                        id,
                        harness: "claude",
                        route: "claude_plan",
                        model_alias: id,
                        model: id,
                        effort: None,
                        model_vendor: "anthropic",
                        limit_owner: "anthropic:subscription",
                    },
                    &format!("{DRIFT_REASON} (cli 1.0.0)"),
                    1.0,
                )?;
            }
            events::emit(
                tx,
                "leak_detected",
                Level::High,
                &BTreeMap::from([("offering".to_owned(), LEAKED.to_owned())]),
                &Map::from_iter([("registered".to_owned(), Value::from(true))]),
                1.0,
            )
            .map_err(|_| StoreError::Invalid("leak event"))?;
            Ok(())
        })
        .unwrap();
        assert!(follow_drift(&mut db, root.path(), 2.0).unwrap());
        assert_eq!(disabled_reason(&db, PLAIN).unwrap(), Some(None));
        assert!(matches!(disabled_reason(&db, LEAKED), Ok(Some(Some(_)))));
        assert_eq!(
            enable_offering(&mut db, LEAKED, 3.0).unwrap(),
            EnableOutcome::Leaked
        );
    }
}
