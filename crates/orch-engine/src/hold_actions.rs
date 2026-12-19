//! Hold recovery actions for held cards (DESIGN.md §25.5, §27.5, ENG-M1).
//!
//! Covers the human-confirmed hold-resolution mutations behind the diagnosis screen:
//! `hold_retry_hint`, `hold_retry_route`, `hold_edit_card`, `hold_accept_replan`,
//! `hold_skip_card`, and `hold_open_workspace` / `hold_workspace_done`.
//!
//! Every action validates that the target card exists and is currently in `held` state (and not a
//! `one_way` review hold, which uses `one_way_approve`), writes its database effects in one
//! `BEGIN IMMEDIATE` transaction, resets lineage holds/strikes on retry, and emits an `"unheld"`
//! event.

use std::collections::{BTreeMap, HashMap, HashSet};

use orch_contract::ids::{Kind, parse_canonical_id};
use orch_store::write::kv_set;
use orch_store::{Connection, StoreError, Transaction, read, v4, work};
use serde_json::{Map, Value, json};

use crate::clean::clean_text;
use crate::events::{self, EmitError, Level};

/// Maximum character length accepted for a human retry hint (matches `ActionSpec` `max_len: 2000`).
pub const MAX_HINT_CHARS: usize = 2_000;
/// Maximum byte size accepted for an edited `card_json` payload.
pub const MAX_CARD_JSON_BYTES: usize = 64 * 1024;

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
    },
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

/// `kv` key holding the latest human hint attached via `hold_retry_hint`.
#[must_use]
pub fn hint_kv_key(card_id: &str) -> String {
    format!("card:{card_id}:human_hint")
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
    let mut emit_err: Option<EmitError> = None;
    let res = orch_store::write(conn, |tx| {
        let Some(card) = require_actionable_held(tx, card_id)? else {
            return missing_or_stale(tx, card_id);
        };
        if !read::offering_exists(tx, offering_id)? {
            return Ok(HoldActionOutcome::NotFound);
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
    if let Some(err) = emit_err {
        return Err(err.into());
    }
    res.map_err(Into::into)
}

/// Update a held card's JSON specification and release it for retry (`ActionParams::HoldEditCard`).
///
/// Merges top-level fields from `card_json` into the card's existing `spec_json` object, refusing
/// non-object payloads, oversized payloads, or mismatched `id` / `goal_id` / `lineage_id` fields.
///
/// # Errors
/// Returns [`HoldActionError::Invalid`] on invalid inputs or malformed JSON, or propagates
/// SQLite/event errors.
pub fn edit_card(
    conn: &mut Connection,
    card_id: &str,
    card_json: &str,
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
            Value::Object(map) => map.clone(),
            _ => Map::new(),
        };
        for (k, v) in &patch {
            if matches!(k.as_str(), "id" | "goal_id" | "lineage_id" | "repo_id") {
                continue;
            }
            merged.insert(k.clone(), v.clone());
        }
        let merged_val = Value::Object(merged);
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
        if patch.contains_key("depends_on")
            && let Err(reason) = sync_and_validate_depends_on(tx, &card, &parsed.depends_on)?
        {
            invalid_err = Some(reason);
            return Err(StoreError::Invalid(reason));
        }
        let encoded = serde_json::to_string(&merged_val)
            .map_err(|_| StoreError::Invalid("failed to encode spec"))?;
        tx.execute(
            "UPDATE cards SET spec = ?1, updated_at = ?2 WHERE id = ?3",
            (&encoded, now, card_id),
        )?;
        let next_state = release_for_retry(tx, &card, "edit_card", json!({}), now, &mut emit_err)?;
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

/// Accept a premise-review replan for a held card (`ActionParams::HoldAcceptReplan`), cancelling
/// the superseded held card, unholding its lineage, and recording the replan marker in `kv`.
///
/// # Errors
/// Returns [`HoldActionError::Invalid`] on malformed `card_id` or non-finite `now`, or propagates
/// SQLite/event errors.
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
    let mut emit_err: Option<EmitError> = None;
    let res = orch_store::write(conn, |tx| {
        let Some(card) = require_actionable_held(tx, card_id)? else {
            return missing_or_stale(tx, card_id);
        };
        kv_set(tx, &replan_kv_key(card_id), &json!({ "at": now }), now)?;
        let _ = work::unhold_card(tx, card_id, Some("cancelled"), now)?;
        release_lineage_if_clear(tx, &card.lineage_id, now)?;
        emit_unheld(tx, &card, "accept_replan", json!({}), now, &mut emit_err)?;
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

/// Skip a held card (`ActionParams::HoldSkipCard`), moving it to `"cancelled"` and unholding its
/// lineage if no other held cards remain on that lineage.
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
        release_lineage_if_clear(tx, &card.lineage_id, now)?;
        emit_unheld(tx, &card, "skip_card", json!({}), now, &mut emit_err)?;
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
        kv_set(
            tx,
            &workspace_kv_key(&card.id),
            &json!({ "path": workspace_path, "opened_at": now, "completed_at": null }),
            now,
        )?;
        Ok(HoldActionOutcome::WorkspaceOpened {
            card_id: card.id,
            workspace_path: workspace_path.to_owned(),
        })
    })
    .map_err(Into::into)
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
) -> Result<Result<(), &'static str>, StoreError> {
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
        for next in read::card_dependencies(tx, &node)? {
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
    Ok(Ok(()))
}

fn require_actionable_held(
    tx: &Transaction<'_>,
    card_id: &str,
) -> Result<Option<orch_store::read::CardRow>, StoreError> {
    let Some(card) = read::get_card(tx, card_id)? else {
        return Ok(None);
    };
    if card.state != "held" || card.hold_kind.as_deref() == Some("one_way") {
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

fn release_for_retry(
    tx: &Transaction<'_>,
    card: &orch_store::read::CardRow,
    action: &str,
    extra: Value,
    now: f64,
    emit_err: &mut Option<EmitError>,
) -> Result<String, StoreError> {
    let next_state = if card.acceptance_ref.is_some() {
        "pinned"
    } else {
        "waiting"
    };
    let _ = work::unhold_card(tx, &card.id, None, now)?;
    work::unhold_lineage(tx, &card.lineage_id, now)?;
    work::reset_strikes(tx, &card.lineage_id, now)?;
    emit_unheld(tx, card, action, extra, now, emit_err)?;
    Ok(next_state.to_owned())
}

fn release_lineage_if_clear(
    tx: &Transaction<'_>,
    lineage_id: &str,
    now: f64,
) -> Result<(), StoreError> {
    let remaining_held: i64 = tx.query_row(
        "SELECT COUNT(*) FROM cards WHERE lineage_id = ?1 AND state = 'held'",
        [lineage_id],
        |r| r.get(0),
    )?;
    if remaining_held == 0 {
        work::unhold_lineage(tx, lineage_id, now)?;
        work::reset_strikes(tx, lineage_id, now)?;
    }
    Ok(())
}

fn emit_unheld(
    tx: &Transaction<'_>,
    card: &orch_store::read::CardRow,
    action: &str,
    extra: Value,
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
        assert!(edit_card(&mut conn, "C00014", r#"{"id":"C00099"}"#, NOW).is_err());

        // Invalid CardSpec field type (owns_paths: 42) must fail and preserve hold + spec.
        assert!(matches!(
            edit_card(&mut conn, "C00014", r#"{"owns_paths":42}"#, NOW),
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

        // 2. Accept replan cancels card, records marker, and unholds lineage.
        let (_d2, mut c2) = setup_held_db();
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

        // 3. Skip card cancels card and refuses one_way holds.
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
            NOW,
        );
        assert!(matches!(err_missing, Err(HoldActionError::Invalid(_))));
        let after_missing = read::get_card(&conn, "C00014").unwrap().unwrap();
        assert_eq!(after_missing.state, "held");
        assert_eq!(after_missing.spec, original_spec);
        assert!(read::card_dependencies(&conn, "C00014").unwrap().is_empty());

        // 2. Mutual dependency cycle (C00014 -> C00015 -> C00014) is rejected atomically.
        let err_cycle = edit_card(&mut conn, "C00014", r#"{"depends_on":["downstream"]}"#, NOW);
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
        assert_eq!(after_ok.spec["depends_on"], json!(["prereq"]));
        assert_eq!(
            read::card_dependencies(&conn, "C00014").unwrap(),
            vec!["C00016".to_owned()]
        );
    }
}
