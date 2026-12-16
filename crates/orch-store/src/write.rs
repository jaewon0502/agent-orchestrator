//! Write queries the human socket's stop and pause need: id counters, events, stops and
//! `kv` (ports of `store.repo.next_number`, `add_stop`, `clear_stop`, `kv_set` and the
//! insert in `events.emit`).
//!
//! Each takes the caller's `BEGIN IMMEDIATE` transaction ([`crate::write`]), so a state
//! change and its event commit together (PORTING.md R6).

use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, Transaction};
use serde_json::Value;

use crate::canon::dumps;
use crate::error::StoreError;
use crate::read::LEVELS;

/// The kinds of manager-issued id (`ids.Kind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IdKind {
    Repo,
    Goal,
    Card,
    Lineage,
    Attempt,
    Verdict,
    Merge,
    Event,
}

impl IdKind {
    /// The id's letter, also the `id_counters.kind` value.
    #[must_use]
    pub const fn prefix(self) -> &'static str {
        match self {
            Self::Repo => "R",
            Self::Goal => "G",
            Self::Card => "C",
            Self::Lineage => "L",
            Self::Attempt => "A",
            Self::Verdict => "V",
            Self::Merge => "M",
            Self::Event => "E",
        }
    }

    /// Zero padding of the number: cards are "C00123" (DESIGN §3.1).
    const fn width(self) -> usize {
        match self {
            Self::Card => 5,
            _ => 0,
        }
    }
}

/// `ids.format_id`: the id of number `n` (from 1).
///
/// # Errors
/// [`StoreError::Invalid`] for `n` below 1.
pub fn format_id(kind: IdKind, n: i64) -> Result<String, StoreError> {
    if n < 1 {
        return Err(StoreError::Invalid("ids start at 1"));
    }
    Ok(format!(
        "{}{n:0width$}",
        kind.prefix(),
        width = kind.width()
    ))
}

/// The next number of `kind`. Numbers never repeat: the counter moves in the caller's
/// transaction.
///
/// # Errors
/// A database failure.
pub fn next_number(tx: &Transaction<'_>, kind: IdKind) -> Result<i64, StoreError> {
    tx.execute(
        "INSERT INTO id_counters(kind, last) VALUES (?, 1) \
         ON CONFLICT(kind) DO UPDATE SET last = last + 1",
        [kind.prefix()],
    )?;
    Ok(tx.query_row(
        "SELECT last FROM id_counters WHERE kind = ?",
        [kind.prefix()],
        |r| r.get(0),
    )?)
}

/// One event to store. The caller has checked the subjects and cleaned the payload
/// (secrets masked, strings cut), as `events.emit` does before its insert.
#[derive(Clone, Debug)]
pub struct NewEvent<'a> {
    pub kind: &'a str,
    /// One of [`LEVELS`].
    pub level: &'a str,
    pub subject_ids: &'a BTreeMap<String, String>,
    /// A JSON object.
    pub payload: &'a Value,
    pub ts: f64,
}

/// Store one event and return its id ("E1", ...).
///
/// # Errors
/// [`StoreError::Invalid`] for an unknown level or a payload that is not an object; a
/// database failure.
pub fn insert_event(tx: &Transaction<'_>, event: &NewEvent<'_>) -> Result<String, StoreError> {
    if !LEVELS.contains(&event.level) {
        return Err(StoreError::Invalid("unknown event level"));
    }
    if !event.payload.is_object() {
        return Err(StoreError::Invalid("an event payload is a JSON object"));
    }
    let n = next_number(tx, IdKind::Event)?;
    let id = format_id(IdKind::Event, n)?;
    let subjects: serde_json::Map<String, Value> = event
        .subject_ids
        .iter()
        .map(|(k, v)| (k.clone(), Value::String(v.clone())))
        .collect();
    tx.execute(
        "INSERT INTO events(n, id, ts, kind, level, subject_ids, payload) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
        rusqlite::params![
            n,
            id,
            event.ts,
            event.kind,
            event.level,
            dumps(&Value::Object(subjects)),
            dumps(event.payload)
        ],
    )?;
    Ok(id)
}

/// What a stop covers (`store.repo.StopScope`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopScope {
    All,
    Card,
    Offering,
    Vendor,
}

impl StopScope {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Card => "card",
            Self::Offering => "offering",
            Self::Vendor => "vendor",
        }
    }

    /// The scope named `text`, if any.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        [Self::All, Self::Card, Self::Offering, Self::Vendor]
            .into_iter()
            .find(|s| s.as_str() == text)
    }
}

fn stop_args(scope: StopScope, target: Option<&str>) -> Result<(), StoreError> {
    if (scope == StopScope::All) == target.is_none() {
        Ok(())
    } else {
        Err(StoreError::Invalid(
            "a full stop has no target; a partial stop needs one",
        ))
    }
}

/// Record a stop and return its id. An identical active stop is reused.
///
/// # Errors
/// [`StoreError::Invalid`] for a full stop with a target or a partial stop without one; a
/// database failure.
pub fn add_stop(
    tx: &Transaction<'_>,
    scope: StopScope,
    target: Option<&str>,
    now: f64,
) -> Result<i64, StoreError> {
    stop_args(scope, target)?;
    let found: Option<i64> = tx
        .query_row(
            "SELECT id FROM stops WHERE scope = ? AND target IS ? AND cleared_at IS NULL",
            rusqlite::params![scope.as_str(), target],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(id) = found {
        return Ok(id);
    }
    tx.execute(
        "INSERT INTO stops(scope, target, created_at) VALUES (?, ?, ?)",
        rusqlite::params![scope.as_str(), target, now],
    )?;
    Ok(tx.last_insert_rowid())
}

/// Clear the active stops of this scope and target; returns how many.
///
/// # Errors
/// As [`add_stop`].
pub fn clear_stop(
    tx: &Transaction<'_>,
    scope: StopScope,
    target: Option<&str>,
    now: f64,
) -> Result<usize, StoreError> {
    stop_args(scope, target)?;
    Ok(tx.execute(
        "UPDATE stops SET cleared_at = ? WHERE scope = ? AND target IS ? AND cleared_at IS NULL",
        rusqlite::params![now, scope.as_str(), target],
    )?)
}

/// Set a `kv` value (stored as canonical JSON).
///
/// # Errors
/// A database failure.
pub fn kv_set(tx: &Transaction<'_>, key: &str, value: &Value, now: f64) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO kv(key, value, updated_at) VALUES (?, ?, ?) ON CONFLICT(key) DO UPDATE SET \
         value = excluded.value, updated_at = excluded.updated_at",
        rusqlite::params![key, dumps(value), now],
    )?;
    Ok(())
}
