//! Read-only view of single-turn installations without a resident manager.
mod lease;
#[cfg(test)]
mod tests;
pub use lease::observe_worker;
use orch_contract::ids::{self, Kind};
use std::{fs::Metadata, os::unix::fs::MetadataExt};

use crate::ClientError;
use orch_contract::{CardState, DisplayText, HoldKind, TextOrigin};
use orch_store::{Connection, read};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Minimal read model for the single-turn manager. There is no socket
/// Snapshot between turns. Do not invent approvals, host counters or PGIDs.
#[derive(Debug)]
pub struct Status {
    pub installation: (u64, u64),
    pub cards: Vec<Card>,
    pub paused: bool,
    pub stopped_vendors: usize,
    pub stopped_offerings: usize,
    pub stopped: bool,
    pub last_denial: Option<Denial>,
}

#[derive(Debug)]
pub struct Card {
    pub id: String,
    pub repo: String,
    pub goal: String,
    pub title: String,
    pub state: CardState,
    pub kind: String,
    pub hold: Option<HoldKind>,
    pub blocked: Option<String>,
    pub worker: Option<Worker>,
}

#[derive(Debug)]
pub struct Worker {
    pub attempt: String,
    pub seconds: u64,
    pub bytes: Option<u64>,
}

#[derive(Debug)]
pub struct Denial {
    pub seconds: u64,
    pub reasons: Vec<String>,
}

fn valid(id: &str, kind: Kind) -> bool {
    ids::parse_id(id, Some(kind)).is_ok()
}

fn private(meta: &Metadata, dir: bool) -> bool {
    meta.uid() == rustix::process::getuid().as_raw()
        && meta.mode() & 0o077 == 0
        && if dir {
            meta.is_dir()
        } else {
            meta.is_file() && meta.nlink() == 1
        }
}

fn bad() -> ClientError {
    ClientError::Protocol("invalid local manager state".into())
}
fn missing() -> ClientError {
    ClientError::Offline("private manager state not available".into())
}

fn inspect<T, E>(value: Result<T, E>) -> Result<T, ClientError> {
    value.map_err(|_| bad())
}

/// Read one consistent transaction from an existing private installation.
/// Only use this for S5a installations with no human socket. A server refusal
/// or failed handshake must never fall through to a local status read.
pub fn read(root: &Path) -> Result<Status, ClientError> {
    if !root.is_absolute() || !root.symlink_metadata().is_ok_and(|m| private(&m, true)) {
        return Err(missing());
    }
    let db = root.join("orch.db");
    let meta = db.symlink_metadata().map_err(|_| missing())?;
    if !private(&meta, false) {
        return Err(missing());
    }
    let mut conn = inspect(orch_store::open_read_only(&db))?;
    inspect(conn.busy_timeout(Duration::from_millis(100)))?;
    let tx = inspect(conn.transaction())?;
    if inspect(orch_store::user_version(&tx))? != orch_store::SCHEMA_VERSION {
        return Err(bad());
    }
    let now = inspect(SystemTime::now().duration_since(UNIX_EPOCH))?.as_secs_f64();
    let status = project(&tx, root, now, (meta.dev(), meta.ino()))?;
    inspect(tx.commit())?;
    let after = db.symlink_metadata().map_err(|_| missing())?;
    if !private(&after, false) || (after.dev(), after.ino()) != status.installation {
        return Err(bad());
    }
    Ok(status)
}

fn project(
    conn: &Connection,
    root: &Path,
    now: f64,
    installation: (u64, u64),
) -> Result<Status, ClientError> {
    let pending = inspect(read::active_stops(conn))?;
    let stopped = pending.iter().any(|s| s.scope == "all")
        || !matches!(root.join("stop-request").symlink_metadata(), Err(e) if e.kind()==std::io::ErrorKind::NotFound);
    let paused = match inspect(read::kv_get(conn, "paused"))? {
        None | Some(Value::Null) => false,
        Some(Value::Object(v)) => !v.is_empty(),
        Some(Value::Array(v)) => !v.is_empty(),
        Some(Value::Bool(v)) => v,
        Some(Value::Number(v)) => v.as_f64() != Some(0.0),
        Some(Value::String(v)) => !v.is_empty(),
    };
    let mut attempts = HashMap::new();
    for attempt in inspect(read::list_running_attempts(conn))? {
        if attempt.host_id != "local" || attempt.ended_at.is_some() || attempt.outcome.is_some() {
            continue;
        }
        if !valid(&attempt.id, Kind::Attempt)
            || attempts.insert(attempt.card_id.clone(), attempt).is_some()
        {
            return Err(bad());
        }
    }
    let mut cards = Vec::new();
    let mut oldest_ready: Option<f64> = None;
    for row in inspect(read::list_cards(conn, read::CardFilter::default()))? {
        if !valid(&row.id, Kind::Card)
            || !valid(&row.repo_id, Kind::Repo)
            || !valid(&row.goal_id, Kind::Goal)
        {
            return Err(bad());
        }
        let mut state: CardState = inspect(serde_json::from_value(Value::String(row.state)))?;
        if !matches!(
            state,
            CardState::Merged | CardState::Cancelled | CardState::Pinned
        ) && pending
            .iter()
            .any(|s| s.scope == "card" && s.target.as_deref() == Some(&row.id))
        {
            state = CardState::Stopped;
        }
        if state == CardState::Ready {
            oldest_ready = Some(oldest_ready.map_or(row.updated_at, |t| t.min(row.updated_at)));
        }
        let worker = if state == CardState::Running
            && let Some(a) = attempts.remove(&row.id)
        {
            let bytes = lease::sample(root, &row.id, &a.id);
            Some(Worker {
                attempt: a.id,
                seconds: (now - a.started_at).max(0.) as u64,
                bytes,
            })
        } else {
            None
        };
        let title = row
            .spec
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(&row.slug);
        cards.push(Card {
            id: row.id,
            goal: row.goal_id,
            repo: row.repo_id,
            kind: row.kind,
            title: DisplayText::new(title.to_owned(), TextOrigin::External).text,
            state,
            blocked: row
                .hold_reason
                .as_deref()
                .and_then(|s| s.strip_prefix("blocked: "))
                .filter(|v| {
                    matches!(
                        *v,
                        "spec_conflict"
                            | "needs_contract_change"
                            | "missing_env"
                            | "missing_subtask"
                    )
                })
                .map(str::to_owned),
            hold: row
                .hold_kind
                .and_then(|v| serde_json::from_value(Value::String(v)).ok()),
            worker,
        });
    }
    // An admission refusal is a historical host decision, not a current
    // measurement or a card-level cause. A later start supersedes it.
    let last_denial = if !stopped
        && !paused
        && let Some(ready_since) = oldest_ready
    {
        inspect(read::list_events(conn, None, None, 128))?
            .into_iter()
            .rev()
            .find(|e| matches!(e.kind.as_str(), "attempt_started" | "admission_blocked"))
            .filter(|e| e.kind == "admission_blocked" && e.ts >= ready_since && e.ts <= now)
            .map(|e| Denial {
                seconds: (now - e.ts) as u64,
                reasons: e
                    .payload
                    .get("reasons")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .take(5)
                    .map(str::to_owned)
                    .collect(),
            })
    } else {
        None
    };
    let count_stops = |scope: &str| {
        pending
            .iter()
            .filter(|s| s.scope == scope)
            .filter_map(|s| s.target.as_deref())
            .collect::<HashSet<_>>()
            .len()
    };
    Ok(Status {
        installation,
        stopped_vendors: count_stops("vendor"),
        stopped_offerings: count_stops("offering"),
        cards,
        paused,
        stopped,
        last_denial,
    })
}

/// A compatible resident snapshot can name an active local Codex attempt.
/// Read only that launcher's locked registration. Never open the store or
/// accept a PID from the socket. A duplicate identity invalidates the join.
#[must_use]
pub fn registered(root: &Path, snapshot: &orch_contract::Snapshot) -> Vec<(String, String, u64)> {
    if !root.symlink_metadata().is_ok_and(|m| private(&m, true))
        || snapshot.run_id.is_empty()
        || snapshot.run_id != snapshot.engine.run_id
        || snapshot.engine.state == orch_contract::EngineState::Offline
        || !crate::same_major(&snapshot.contract_version, orch_contract::CONTRACT_VERSION)
    {
        return Vec::new();
    }
    let mut cards = HashSet::new();
    let mut attempts = HashSet::new();
    let mut live = Vec::new();
    for c in &snapshot.cards {
        if !cards.insert(&c.card_id) {
            return Vec::new();
        }
        let Some(id) = c.attempt_id.as_ref() else {
            continue;
        };
        if !attempts.insert(id) {
            return Vec::new();
        }
        if c.state == CardState::Running
            && c.place.as_deref() == Some("local")
            && c.model.as_ref().is_some_and(|m| m.harness == "codex")
            && valid(&c.card_id, Kind::Card)
            && valid(id, Kind::Attempt)
        {
            live.push((&c.card_id, id));
        }
    }
    live.into_iter()
        .filter_map(|(card, id)| {
            lease::sample(root, card, id).map(|bytes| (card.clone(), id.clone(), bytes))
        })
        .collect()
}
