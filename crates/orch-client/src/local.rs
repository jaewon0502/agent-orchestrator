//! Read-only local views. Resident managers authorize their own socket views.
//! Only an installation without a socket can use the single-transaction reader.
mod lease;
mod manager;
pub use manager::{has_p0_worker, read_p0};
#[cfg(test)]
mod tests;
pub use lease::{observe_agent, observe_worker};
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

/// Sample the manager's live launcher registrations in one pass without
/// reading card rows or opening the state database. Each key is the claimed
/// (card, attempt, harness). A missing or ambiguous pin stays unknown.
#[must_use]
pub fn registered_memory(root: &Path, keys: &[(&str, &str, &str)]) -> Vec<Option<u64>> {
    let mut bytes = vec![None; keys.len()];
    if keys.is_empty() || lease::manager(root) != Some(std::process::id()) {
        return bytes;
    }
    let targets: Vec<_> = keys
        .iter()
        .enumerate()
        .map(|(index, &(card, id, harness))| {
            manager::Target::new(index, card, id, harness, manager::Source::Registered)
        })
        .collect();
    for (index, value) in manager::measure(root, &targets) {
        bytes[index] = Some(value);
    }
    bytes
}

/// Minimal read model for the single-turn manager. There is no socket
/// Snapshot between turns. Do not invent approvals, host counters or PGIDs.
#[derive(Debug)]
pub struct Status {
    pub p0: Option<ManagerSummary>,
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
    pub harness: Option<String>,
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
pub struct ManagerSummary {
    pub merged: i64,
    pub queued: i64,
    pub judging: i64,
    pub host_pressure: bool,
    pub agy_login: bool,
    pub held_lineages: usize,
}

#[derive(Debug)]
pub struct Denial {
    pub seconds: u64,
    pub reasons: Vec<String>,
}

// Offering.make_id uses a fixed harness and route followed by alias and effort.
// Never display an arbitrary prefix from the store or a manager response.
fn harness(offering: &str) -> Option<&'static str> {
    let mut parts = offering.split('.');
    let vendor = match (parts.next()?, parts.next()?) {
        ("claude", "claude_plan") => "claude",
        ("agy", "google_plan") => "agy",
        ("codex", "codex_chatgpt") => "codex",
        _ => return None,
    };
    let alias = parts.next()?;
    let effort = parts.next()?;
    (!alias.is_empty() && !effort.is_empty() && parts.all(|part| !part.is_empty()))
        .then_some(vendor)
}

fn blocked(reason: Option<&str>) -> Option<String> {
    reason?
        .strip_prefix("blocked: ")
        .filter(|v| {
            matches!(
                *v,
                "spec_conflict"
                    | "needs_contract_change"
                    | "missing_env"
                    | "missing_dependency"
                    | "missing_subtask"
            )
        })
        .map(str::to_owned)
}

fn valid(id: &str, kind: Kind) -> bool {
    ids::parse_id(id, Some(kind)).is_ok()
}

pub(crate) fn private(meta: &Metadata, dir: bool) -> bool {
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
    read_transaction(root, |tx, installation| {
        let now = inspect(SystemTime::now().duration_since(UNIX_EPOCH))?.as_secs_f64();
        project(tx, root, now, installation)
    })
}

// Keep status and the local screen on the same private, read-only path.
// Each projects only the data it needs from one consistent transaction.
pub(crate) fn read_transaction<T>(
    root: &Path,
    projection: impl FnOnce(&Connection, (u64, u64)) -> Result<T, ClientError>,
) -> Result<T, ClientError> {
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
    let version = inspect(orch_store::user_version(&tx))?;
    if !(orch_store::MIN_READ_VERSION..=orch_store::SCHEMA_VERSION).contains(&version) {
        return Err(bad());
    }
    let installation = (meta.dev(), meta.ino());
    let status = projection(&tx, installation)?;
    inspect(tx.commit())?;
    let after = db.symlink_metadata().map_err(|_| missing())?;
    if !private(&after, false) || (after.dev(), after.ino()) != installation {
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
    // Nothing starts under either.
    let paused = paused(conn)? || repository_stop(conn)?.is_some();
    let mut attempts = HashMap::new();
    for attempt in inspect(read::list_running_attempts(conn))? {
        if !matches!(attempt.host_id.as_str(), "local" | "mac")
            || attempt.ended_at.is_some()
            || attempt.outcome.is_some()
        {
            continue;
        }
        if !valid(&attempt.id, Kind::Attempt)
            || attempts.insert(attempt.card_id.clone(), attempt).is_some()
        {
            return Err(bad());
        }
    }
    let mut cards = Vec::new();
    let mut targets = Vec::new();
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
        let mut vendor = None;
        let worker = if state == CardState::Running
            && let Some(a) = attempts.remove(&row.id)
        {
            vendor = harness(&a.offering_id);
            if let Some(h) = vendor {
                let source = if a.host_id == "mac" {
                    manager::Source::P0Store(a.pgid)
                } else if let Some(group) = a.pgid {
                    manager::Source::Persisted(group)
                } else {
                    manager::Source::Registered
                };
                targets.push(manager::Target::new(cards.len(), &row.id, &a.id, h, source));
            }
            Some(Worker {
                attempt: a.id,
                seconds: (now - a.started_at).max(0.) as u64,
                bytes: None,
            })
        } else {
            None
        };
        if matches!(
            state,
            CardState::Held | CardState::Stopped | CardState::WaitingEnv
        ) {
            let last = inspect(conn.query_row(
                "SELECT (SELECT offering_id FROM attempts WHERE card_id=?1 \
                 ORDER BY started_at DESC, rowid DESC LIMIT 1)",
                [&row.id],
                |r| r.get::<_, Option<String>>(0),
            ))?;
            vendor = last.as_deref().and_then(harness);
        }
        let title = row
            .spec
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(&row.slug);
        cards.push(Card {
            harness: vendor.map(str::to_owned),
            id: row.id,
            goal: row.goal_id,
            repo: row.repo_id,
            kind: row.kind,
            title: DisplayText::new(title.to_owned(), TextOrigin::External).text,
            state,
            blocked: blocked(row.hold_reason.as_deref()),
            hold: row
                .hold_kind
                .and_then(|v| serde_json::from_value(Value::String(v)).ok()),
            worker,
        });
    }
    for (i, bytes) in manager::measure(root, &targets) {
        if let Some(worker) = &mut cards[i].worker {
            worker.bytes = Some(bytes);
        }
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
        p0: None,
        installation,
        stopped_vendors: count_stops("vendor"),
        stopped_offerings: count_stops("offering"),
        cards,
        paused,
        stopped,
        last_denial,
    })
}

/// The repository that changed outside orch, and since when it stands for that (§27.3 `repo`).
pub(crate) fn repository_stop(conn: &Connection) -> Result<Option<(String, f64)>, ClientError> {
    let stop = inspect(read::kv_get(conn, "repository_stop"))?;
    Ok(stop.and_then(|v| Some((v["repo"].as_str()?.to_owned(), v["since"].as_f64()?))))
}

pub(crate) fn paused(conn: &Connection) -> Result<bool, ClientError> {
    Ok(match inspect(read::kv_get(conn, "paused"))? {
        None | Some(Value::Null) => false,
        Some(Value::Object(v)) => !v.is_empty(),
        Some(Value::Array(v)) => !v.is_empty(),
        Some(Value::Bool(v)) => v,
        Some(Value::Number(v)) => v.as_f64() != Some(0.0),
        Some(Value::String(v)) => !v.is_empty(),
    })
}

/// Why the queue is paused, as a live view names it: `lease_lost` once the screen was gone, else
/// `human`. `None` when it is not.
pub(crate) fn pause_reason(conn: &Connection) -> Result<Option<&'static str>, ClientError> {
    if !paused(conn)? {
        return Ok(None);
    }
    let value = inspect(read::kv_get(conn, "paused"))?;
    let lost = value.is_some_and(|v| v["reason"] == "lease_lost");
    Ok(Some(if lost { "lease_lost" } else { "human" }))
}

/// One card-scoped reading. A missing value retains the denominator without
/// inventing a zero or showing the previous worker's reading.
#[derive(Debug)]
pub struct Reading {
    pub card: String,
    pub attempt: String,
    pub harness: String,
    pub bytes: Option<u64>,
}

/// A compatible resident snapshot can name an active local attempt.
/// Read only that launcher's locked registration. Never open the store or
/// accept a PID from the socket. A duplicate identity invalidates the join.
#[must_use]
pub fn registered(root: &Path, snapshot: &orch_contract::Snapshot) -> Vec<Reading> {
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
            && matches!(c.place.as_deref(), Some("local" | "mac"))
            && let Some(model) = &c.model
            && matches!(model.harness.as_str(), "codex" | "claude" | "agy")
            && valid(&c.card_id, Kind::Card)
            && valid(id, Kind::Attempt)
        {
            live.push(manager::Target::new(
                live.len(),
                &c.card_id,
                id,
                &model.harness,
                manager::Source::Registered,
            ));
        }
    }
    let mut result = vec![None; live.len()];
    for (index, bytes) in manager::measure(root, &live) {
        result[index] = Some(bytes);
    }
    live.into_iter()
        .zip(result)
        .map(|(t, bytes)| Reading {
            card: t.card,
            attempt: t.id,
            harness: t.harness,
            bytes,
        })
        .collect()
}
