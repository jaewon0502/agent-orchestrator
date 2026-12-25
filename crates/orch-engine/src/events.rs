//! The event log (DESIGN §16.5; port of the v4 reference `src/orch/events.py`, `emit` and its
//! checks).
//!
//! An event is one summary line: a kind, a level, subject ids and a small payload. Its
//! payload is cleaned before it is stored, as the reference cleans it (`session.clean_text`)
//! for text in any script, Korean included: secrets masked (`redact`), ANSI sequences and
//! control, format and private-use characters dropped, NFKC applied, `<` and `>` turned
//! into `‹` and `›`, and each string cut to [`PAYLOAD_STR_MAX`] characters. Subject ids are
//! read with ASCII digits only, where the reference's `\d` also takes other scripts' digits.
//!
//! Two keys of one payload object can be stored as the same key once they are masked and
//! cleaned (`"k\u{1}"` and `"k"`, `"key"` and `"\u{ff4b}\u{ff45}\u{ff59}"`, two different
//! tokens, two long keys cut alike). The reference then keeps the value of whichever comes
//! later in its dict's order, so what it stores depends on the order the caller built the
//! payload in, which a [`Map`] here does not keep. [`emit`] refuses such a payload
//! ([`EmitError::KeyCollision`]) rather than store a value the reference might not have.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use orch_store::Transaction;
use orch_store::write::{self, IdKind, NewEvent};
use orch_store::{Connection, StoreError};
use serde_json::{Map, Value};

use crate::clean::clean_text;
use crate::redact;

/// One payload string is cut to this many characters (P1a-DEFAULT: details live in logs).
pub const PAYLOAD_STR_MAX: usize = 1000;

/// Event levels, lowest first (§16.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Info,
    Warn,
    High,
}

impl Level {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::High => "high",
        }
    }

    /// The level named `text`, if any.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        [Self::Info, Self::Warn, Self::High]
            .into_iter()
            .find(|l| l.as_str() == text)
    }
}

/// Every event kind of the reference (`events.Kind`), in its order. New kinds are added
/// to [`LATER_KINDS`], never made up at a call site.
pub const KINDS: &[&str] = &[
    "goal_added",
    "card_added",
    "card_state",
    "attempt_started",
    "attempt_finished",
    "check_failed",
    "verdict",
    "merged",
    "merge_conflict",
    "held",
    "unheld",
    "paused",
    "resumed",
    "stopped",
    "offering_disabled",
    "offering_exhausted",
    "admission_blocked",
    "shed",
    "policy_applied",
    "leak_detected",
    "manager_started",
    "goal_state",
    "cred_added",
    "offering_enabled",
    "integrity",
    "r2_unavailable",
    "r2_cleanup",
    "peer_refused",
    "cli_version",
    "agy_login",
    "scope_violation",
    "uncollected_files",
    "recheck_reused",
    "baseline",
    "r2_preflight",
    "r2_place",
    "r2_image_probe",
    "source_repo",
    "cred_expiring",
    "permissions",
];

/// The kinds the reference does not have.
pub const LATER_KINDS: &[&str] = &["card_cost"];

/// Subject keys holding a manager id, with the id's kind.
pub const ID_SUBJECTS: &[(&str, IdKind)] = &[
    ("repo", IdKind::Repo),
    ("goal", IdKind::Goal),
    ("card", IdKind::Card),
    ("lineage", IdKind::Lineage),
    ("attempt", IdKind::Attempt),
    ("verdict", IdKind::Verdict),
    ("merge", IdKind::Merge),
];

/// Subject keys holding a config name: offering id, host id, vendor, limit owner, stop scope.
pub const NAME_SUBJECTS: &[&str] = &["offering", "host", "vendor", "limit_owner", "scope"];

/// Why an event was not stored.
#[derive(Debug)]
pub enum EmitError {
    UnknownKind(String),
    /// A subject key outside [`ID_SUBJECTS`] and [`NAME_SUBJECTS`], or a value of the wrong
    /// shape for its key (the key is named; the value is not).
    BadSubject(String),
    /// Two keys of one payload object that are stored as the same key (see the module notes).
    KeyCollision,
    Store(StoreError),
}

impl fmt::Display for EmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownKind(k) => write!(f, "unknown event kind {k:?}"),
            Self::BadSubject(k) => write!(f, "bad event subject {k:?}"),
            Self::KeyCollision => f.write_str("two event payload keys clean to the same key"),
            Self::Store(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for EmitError {}

impl From<StoreError> for EmitError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

/// Python's `$` also matches before one final newline.
fn without_final_newline(text: &str) -> &str {
    text.strip_suffix('\n').unwrap_or(text)
}

/// `ids.is_id(text, kind)` for ASCII digits: the kind's letter, then a number from 1, cards
/// with at least five digits.
fn is_id(text: &str, kind: IdKind) -> bool {
    let Some(digits) = without_final_newline(text).strip_prefix(kind.prefix()) else {
        return false;
    };
    !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && digits.bytes().any(|b| b != b'0')
        && (kind != IdKind::Card || digits.len() >= 5)
}

/// `^[A-Za-z0-9_.:\-]{1,128}$`.
fn is_config_name(text: &str) -> bool {
    let t = without_final_newline(text);
    (1..=128).contains(&t.len())
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

/// Whether an event may name `value` as its subject `key`: an id of the key's kind, or a
/// config name for a [`NAME_SUBJECTS`] key.
pub(crate) fn subject_ok(key: &str, value: &str) -> bool {
    if let Some((_, kind)) = ID_SUBJECTS.iter().find(|(k, _)| *k == key) {
        is_id(value, *kind)
    } else if NAME_SUBJECTS.contains(&key) {
        is_config_name(value)
    } else {
        false
    }
}

fn check_subjects(subjects: &BTreeMap<String, String>) -> Result<(), EmitError> {
    for (key, value) in subjects {
        if !subject_ok(key, value) {
            return Err(EmitError::BadSubject(key.clone()));
        }
    }
    Ok(())
}

fn clean_string(text: &str) -> String {
    let mut text = clean_text(text);
    if text.chars().count() > PAYLOAD_STR_MAX {
        text = crate::pystr::py_prefix(&text, PAYLOAD_STR_MAX).to_owned();
        text.push('\u{2026}');
    }
    text
}

/// `events._clean` (strings and keys cleaned and cut). [`clean_payload`] has already refused
/// a payload with two keys that clean to the same text.
fn clean(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(clean_string(s)),
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                out.insert(clean_string(k), clean(v));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(clean).collect()),
        other => other.clone(),
    }
}

/// Refuse a value in which two keys of one object are stored as the same key: masked, then
/// cleaned and cut, as [`clean_payload`] stores keys.
fn check_keys(value: &Value) -> Result<(), EmitError> {
    match value {
        Value::Object(map) => {
            let mut stored = HashSet::with_capacity(map.len());
            for (k, v) in map {
                if !stored.insert(clean_string(&redact::redact(k))) {
                    return Err(EmitError::KeyCollision);
                }
                check_keys(v)?;
            }
            Ok(())
        }
        Value::Array(items) => items.iter().try_for_each(check_keys),
        _ => Ok(()),
    }
}

/// The payload as [`emit`] stores it: secrets masked, then every string cleaned and cut.
///
/// # Errors
/// [`EmitError::KeyCollision`] for a payload with two keys stored as the same key.
pub fn clean_payload(payload: &Map<String, Value>) -> Result<Value, EmitError> {
    let payload = Value::Object(payload.clone());
    check_keys(&payload)?;
    Ok(clean(&redact::redact_obj(&payload)))
}

/// Store one event in the caller's transaction and return its id ("E1", ...), so a state
/// change and its event commit together. Nothing is stored, and no event number is used,
/// when the kind or a subject is refused.
///
/// # Errors
/// [`EmitError`].
pub fn emit(
    tx: &Transaction<'_>,
    kind: &str,
    level: Level,
    subjects: &BTreeMap<String, String>,
    payload: &Map<String, Value>,
    now: f64,
) -> Result<String, EmitError> {
    if !KINDS.contains(&kind) && !LATER_KINDS.contains(&kind) {
        return Err(EmitError::UnknownKind(kind.to_string()));
    }
    check_subjects(subjects)?;
    let body = clean_payload(payload)?;
    Ok(write::insert_event(
        tx,
        &NewEvent {
            kind,
            level: level.as_str(),
            subject_ids: subjects,
            payload: &body,
            ts: now,
        },
    )?)
}

/// When each held card's hold began: the time of its first `held` event since the last
/// `unheld` one. A lineage hold lists its cards in the payload. A card absent here was held
/// without an event.
///
/// # Errors
/// A database failure or an unreadable event.
pub fn held_since(conn: &Connection) -> Result<HashMap<String, f64>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT kind, ts, subject_ids, payload FROM events \
         WHERE kind IN ('held', 'unheld') ORDER BY n",
    )?;
    let mut rows = stmt.query([])?;
    let mut since = HashMap::new();
    while let Some(row) = rows.next()? {
        let held = row.get::<_, String>(0)? == "held";
        let at: f64 = row.get(1)?;
        let read = |column| -> Result<Value, StoreError> {
            serde_json::from_str(&row.get::<_, String>(column)?)
                .map_err(|_| StoreError::Invalid("an event is not JSON"))
        };
        let (subjects, payload) = (read(2)?, read(3)?);
        let listed = payload["cards"].as_array().into_iter().flatten();
        for card in listed
            .chain(std::iter::once(&subjects["card"]))
            .filter_map(Value::as_str)
        {
            if held {
                since.entry(card.to_owned()).or_insert(at);
            } else {
                since.remove(card);
            }
        }
    }
    Ok(since)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subjects_follow_the_reference_shapes() {
        assert!(is_id("C00012", IdKind::Card));
        assert!(is_id("C00012\n", IdKind::Card));
        assert!(!is_id("C0012", IdKind::Card));
        assert!(!is_id("E0", IdKind::Event));
        assert!(is_id("E000001", IdKind::Event));
        assert!(!is_id("E1\n\n", IdKind::Event));
        assert!(is_config_name("claude.opus:1"));
        assert!(!is_config_name(""));
        assert!(!is_config_name("a b"));
    }
}
