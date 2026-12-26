//! Read queries the human socket and `orch status` need first: goals, cards and their
//! holds, lineages, attempts, events and stops (Python reference `src/orch/store/repo.py`
//! and `src/orch/events.py`).
//!
//! Rows come back as this crate's own structs with raw values: states and kinds are the
//! text the database holds, JSON columns are parsed but not typed. Turning them into
//! `orch_contract` types is the engine's and the client's job (`orch-store` does not depend
//! on `orch-contract`). The order of every list is the reference's.

use rusqlite::types::{FromSql, ValueRef};
use rusqlite::{Connection, Row, ToSql, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::StoreError;

/// A column added by a later schema version: `None` on an older database, as the
/// reference's `_col`.
pub(crate) fn opt_col<T: FromSql>(row: &Row<'_>, name: &str) -> rusqlite::Result<Option<T>> {
    match row.as_ref().column_index(name) {
        Ok(i) => row.get(i),
        Err(rusqlite::Error::InvalidColumnName(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

pub(crate) fn json<T: serde::de::DeserializeOwned>(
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

/// A JSON column the reference reads leniently (`_json_or_none`): bad text is `None`.
fn json_or_none(text: Option<String>) -> Option<Value> {
    text.and_then(|t| serde_json::from_str(&t).ok())
}

pub(crate) fn placeholders(n: usize) -> String {
    let mut s = String::from("(");
    for i in 0..n {
        if i > 0 {
            s.push(',');
        }
        s.push('?');
    }
    s.push(')');
    s
}

pub(crate) fn query<T>(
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

pub(crate) fn query_one<T>(
    conn: &Connection,
    sql: &str,
    args: &[&dyn ToSql],
    f: impl Fn(&Row<'_>) -> Result<T, StoreError>,
) -> Result<Option<T>, StoreError> {
    Ok(query(conn, sql, args, f)?.into_iter().next())
}

// ------------------------------------------------------------------------------------- goals

/// One `goals` row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GoalRow {
    pub id: String,
    pub repo_id: String,
    pub prompt: String,
    /// `GoalState` text.
    pub state: String,
    pub milestone: Option<String>,
    /// `Effect` texts.
    pub allowed_effects: Vec<String>,
    pub created_at: f64,
    pub updated_at: f64,
}

fn goal(row: &Row<'_>) -> Result<GoalRow, StoreError> {
    let id: String = row.get("id")?;
    let effects: String = row.get("allowed_effects")?;
    Ok(GoalRow {
        allowed_effects: json(&effects, "goals", "allowed_effects", &id)?,
        repo_id: row.get("repo_id")?,
        prompt: row.get("prompt")?,
        state: row.get("state")?,
        milestone: row.get("milestone")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        id,
    })
}

pub fn get_goal(conn: &Connection, goal_id: &str) -> Result<Option<GoalRow>, StoreError> {
    query_one(conn, "SELECT * FROM goals WHERE id = ?", &[&goal_id], goal)
}

/// The finished goal that `goal_id` continues (`goals.follows_goal`, version 5). A file that
/// `orch status` reads without upgrading it may not have the column yet: `None`.
pub fn follows_goal(conn: &Connection, goal_id: &str) -> Result<Option<String>, StoreError> {
    if crate::user_version(conn)? < 5 {
        return Ok(None);
    }
    let sql = "SELECT follows_goal FROM goals WHERE id = ?";
    let row = query_one(conn, sql, &[&goal_id], |r| Ok(r.get(0)?))?;
    Ok(row.flatten())
}

/// Goals in insertion order, optionally of one repo and in some states.
pub fn list_goals(
    conn: &Connection,
    repo_id: Option<&str>,
    states: Option<&[&str]>,
) -> Result<Vec<GoalRow>, StoreError> {
    let mut sql = String::from("SELECT * FROM goals WHERE 1=1");
    let mut args: Vec<&dyn ToSql> = Vec::new();
    if let Some(r) = &repo_id {
        sql.push_str(" AND repo_id = ?");
        args.push(r);
    }
    if let Some(states) = states {
        sql.push_str(" AND state IN ");
        sql.push_str(&placeholders(states.len()));
        args.extend(states.iter().map(|s| s as &dyn ToSql));
    }
    sql.push_str(" ORDER BY rowid");
    query(conn, &sql, &args, goal)
}

// ------------------------------------------------------------------------------------- cards

/// One `cards` row. `hold_*` are schema 3 columns: `None` before it, and on a row held
/// before them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CardRow {
    pub id: String,
    pub goal_id: String,
    pub repo_id: String,
    pub lineage_id: String,
    pub slug: String,
    /// `CardKind` text.
    pub kind: String,
    /// The card spec as the reference stored it (`spec_to_json`).
    pub spec: Value,
    /// `CardState` text.
    pub state: String,
    pub acceptance_ref: Option<String>,
    /// (path, sha256) pairs.
    pub acceptance_hashes: Vec<(String, String)>,
    pub hold_reason: Option<String>,
    pub created_at: f64,
    pub updated_at: f64,
    /// `HoldKind` text, possibly one this program does not know.
    pub hold_kind: Option<String>,
}

fn card(row: &Row<'_>) -> Result<CardRow, StoreError> {
    let id: String = row.get("id")?;
    let spec: String = row.get("spec")?;
    let hashes: String = row.get("acceptance_hashes")?;
    Ok(CardRow {
        spec: json(&spec, "cards", "spec", &id)?,
        acceptance_hashes: json(&hashes, "cards", "acceptance_hashes", &id)?,
        goal_id: row.get("goal_id")?,
        repo_id: row.get("repo_id")?,
        lineage_id: row.get("lineage_id")?,
        slug: row.get("slug")?,
        kind: row.get("kind")?,
        state: row.get("state")?,
        acceptance_ref: row.get("acceptance_ref")?,
        hold_reason: row.get("hold_reason")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        hold_kind: opt_col(row, "hold_kind")?,
        id,
    })
}

/// Filters of [`list_cards`]; `None` means any.
#[derive(Clone, Copy, Debug, Default)]
pub struct CardFilter<'a> {
    pub goal_id: Option<&'a str>,
    pub repo_id: Option<&'a str>,
    pub lineage_id: Option<&'a str>,
    pub states: Option<&'a [&'a str]>,
}

pub fn get_card(conn: &Connection, card_id: &str) -> Result<Option<CardRow>, StoreError> {
    query_one(conn, "SELECT * FROM cards WHERE id = ?", &[&card_id], card)
}

/// Cards in insertion order.
pub fn list_cards(conn: &Connection, filter: CardFilter<'_>) -> Result<Vec<CardRow>, StoreError> {
    let mut sql = String::from("SELECT * FROM cards WHERE 1=1");
    let mut args: Vec<&dyn ToSql> = Vec::new();
    for (col, val) in [
        ("goal_id", &filter.goal_id),
        ("repo_id", &filter.repo_id),
        ("lineage_id", &filter.lineage_id),
    ] {
        if let Some(v) = val {
            sql.push_str(&format!(" AND {col} = ?"));
            args.push(v);
        }
    }
    if let Some(states) = filter.states {
        sql.push_str(" AND state IN ");
        sql.push_str(&placeholders(states.len()));
        args.extend(states.iter().map(|s| s as &dyn ToSql));
    }
    sql.push_str(" ORDER BY rowid");
    query(conn, &sql, &args, card)
}

/// What counting cards and choosing the ones to show need of a `cards` row: [`CardRow`]
/// without the spec and the acceptance fields, so no JSON is read or parsed.
#[derive(Clone, Debug, PartialEq)]
pub struct CardHead {
    pub id: String,
    pub goal_id: String,
    /// `CardKind` text.
    pub kind: String,
    /// `CardState` text.
    pub state: String,
    pub updated_at: f64,
}

/// Every card's [`CardHead`], in insertion order as [`list_cards`]. A row whose head does not
/// decode fails the read with the error [`list_cards`] gives for that row.
pub fn list_card_heads(conn: &Connection) -> Result<Vec<CardHead>, StoreError> {
    let mut stmt = conn
        .prepare("SELECT rowid, id, goal_id, kind, state, updated_at FROM cards ORDER BY rowid")?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let head = (|| {
            Ok::<_, rusqlite::Error>(CardHead {
                id: row.get(1)?,
                goal_id: row.get(2)?,
                kind: row.get(3)?,
                state: row.get(4)?,
                updated_at: row.get(5)?,
            })
        })();
        match head {
            Ok(head) => out.push(head),
            Err(e) => {
                let rowid: i64 = row.get(0)?;
                query_one(conn, "SELECT * FROM cards WHERE rowid = ?", &[&rowid], card)?;
                return Err(e.into());
            }
        }
    }
    Ok(out)
}

/// Every card's id and goal id, where both are valid UTF-8 text, in insertion order. No
/// other value is decoded, so no row can fail the read: what a join of a card on its text
/// id, or of its goal on a text id, matches.
pub fn list_card_goal_ids(conn: &Connection) -> Result<Vec<(String, String)>, StoreError> {
    let text = |value: ValueRef<'_>| match value {
        ValueRef::Text(t) => std::str::from_utf8(t).ok().map(str::to_owned),
        _ => None,
    };
    let mut stmt = conn.prepare("SELECT id, goal_id FROM cards ORDER BY rowid")?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        if let (Some(id), Some(goal_id)) = (text(row.get_ref(0)?), text(row.get_ref(1)?)) {
            out.push((id, goal_id));
        }
    }
    Ok(out)
}

/// The cards with these ids as [`list_cards`] reads them, in insertion order. An id no card
/// has is left out; one given twice is read once.
pub fn list_cards_by_id(conn: &Connection, ids: &[&str]) -> Result<Vec<CardRow>, StoreError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // One JSON array parameter rather than one placeholder per id, so no count of ids can
    // reach SQLite's limit on host parameters.
    let ids = serde_json::to_string(ids).map_err(|_| StoreError::Invalid("card ids"))?;
    query(
        conn,
        "SELECT * FROM cards WHERE id IN (SELECT value FROM json_each(?)) ORDER BY rowid",
        &[&ids],
        card,
    )
}

/// Card ids `card_id` waits for.
pub fn card_dependencies(conn: &Connection, card_id: &str) -> Result<Vec<String>, StoreError> {
    query(
        conn,
        "SELECT depends_on FROM card_deps WHERE card_id = ? ORDER BY rowid",
        &[&card_id],
        |r| Ok(r.get(0)?),
    )
}

/// Card ids that wait for `card_id`.
pub fn card_dependents(conn: &Connection, card_id: &str) -> Result<Vec<String>, StoreError> {
    query(
        conn,
        "SELECT card_id FROM card_deps WHERE depends_on = ? ORDER BY rowid",
        &[&card_id],
        |r| Ok(r.get(0)?),
    )
}

/// The hold of a held card.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CardHoldRow {
    pub card_id: String,
    pub reason: Option<String>,
    pub kind: Option<String>,
    /// The hold fingerprint object, `None` when absent or unreadable.
    pub fingerprint: Option<Value>,
    /// The hold facts object, `None` when absent, unreadable or not an object.
    pub facts: Option<serde_json::Map<String, Value>>,
}

/// The hold of `card_id`, or `None` when the card is missing or not `held`.
pub fn card_hold(conn: &Connection, card_id: &str) -> Result<Option<CardHoldRow>, StoreError> {
    let hold = query_one(
        conn,
        "SELECT * FROM cards WHERE id = ?",
        &[&card_id],
        |row| {
            let state: String = row.get("state")?;
            if state != "held" {
                return Ok(None);
            }
            let facts = match json_or_none(opt_col(row, "hold_facts")?) {
                Some(Value::Object(m)) => Some(m),
                _ => None,
            };
            let fingerprint = match json_or_none(opt_col(row, "hold_fingerprint")?) {
                Some(Value::Object(m)) => Some(Value::Object(m)),
                _ => None,
            };
            Ok(Some(CardHoldRow {
                card_id: row.get("id")?,
                reason: row.get("hold_reason")?,
                kind: opt_col(row, "hold_kind")?,
                fingerprint,
                facts,
            }))
        },
    )?;
    Ok(hold.flatten())
}

// ---------------------------------------------------------------------------------- lineages

/// One `lineages` row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LineageRow {
    pub id: String,
    pub repo_id: String,
    pub owns_paths: Vec<String>,
    pub test_ids: Vec<String>,
    pub strikes: i64,
    pub superseded_streak: i64,
    pub held: bool,
    pub hold_reason: Option<String>,
    pub created_at: f64,
    pub updated_at: f64,
}

pub(crate) fn lineage(row: &Row<'_>) -> Result<LineageRow, StoreError> {
    let id: String = row.get("id")?;
    let owns: String = row.get("owns_paths")?;
    let tests: String = row.get("test_ids")?;
    Ok(LineageRow {
        owns_paths: json(&owns, "lineages", "owns_paths", &id)?,
        test_ids: json(&tests, "lineages", "test_ids", &id)?,
        repo_id: row.get("repo_id")?,
        strikes: row.get("strikes")?,
        superseded_streak: row.get("superseded_streak")?,
        held: row.get::<_, i64>("held")? != 0,
        hold_reason: row.get("hold_reason")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        id,
    })
}

pub fn get_lineage(conn: &Connection, lineage_id: &str) -> Result<Option<LineageRow>, StoreError> {
    query_one(
        conn,
        "SELECT * FROM lineages WHERE id = ?",
        &[&lineage_id],
        lineage,
    )
}

/// Lineages of a repo in insertion order; `held` keeps only held (or only free) ones.
pub fn list_lineages(
    conn: &Connection,
    repo_id: &str,
    held: Option<bool>,
) -> Result<Vec<LineageRow>, StoreError> {
    match held {
        None => query(
            conn,
            "SELECT * FROM lineages WHERE repo_id = ? ORDER BY rowid",
            &[&repo_id],
            lineage,
        ),
        Some(h) => query(
            conn,
            "SELECT * FROM lineages WHERE repo_id = ? AND held = ? ORDER BY rowid",
            &[&repo_id, &i64::from(h)],
            lineage,
        ),
    }
}

// ---------------------------------------------------------------------------------- attempts

/// One `attempts` row. The scope facts and end mark columns are read with the manager loop
/// (S5a), not here.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AttemptRow {
    pub id: String,
    pub card_id: String,
    pub lineage_id: String,
    /// `RoleName` text.
    pub role: String,
    pub offering_id: String,
    pub host_id: String,
    pub base_sha: String,
    pub start_tree: String,
    pub started_at: f64,
    pub ended_at: Option<f64>,
    /// `Outcome` text; `None` while running.
    pub outcome: Option<String>,
    pub reason: Option<String>,
    pub result_tree: Option<String>,
    pub pgid: Option<i64>,
    pub counts_as_failure: bool,
    pub served_model: Option<String>,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub usd_est: Option<f64>,
    pub content_id: Option<String>,
    /// `Size` text.
    pub size_actual: Option<String>,
    /// agy 429 with quota left (true), spent (false) or not known.
    pub agy_429_quota_left: Option<bool>,
}

fn attempt(row: &Row<'_>) -> Result<AttemptRow, StoreError> {
    let n =
        |name: &str| -> rusqlite::Result<i64> { Ok(row.get::<_, Option<i64>>(name)?.unwrap_or(0)) };
    Ok(AttemptRow {
        id: row.get("id")?,
        card_id: row.get("card_id")?,
        lineage_id: row.get("lineage_id")?,
        role: row.get("role")?,
        offering_id: row.get("offering_id")?,
        host_id: row.get("host_id")?,
        base_sha: row.get("base_sha")?,
        start_tree: row.get("start_tree")?,
        started_at: row.get("started_at")?,
        ended_at: row.get("ended_at")?,
        outcome: row.get("outcome")?,
        reason: row.get("reason")?,
        result_tree: row.get("result_tree")?,
        pgid: row.get("pgid")?,
        counts_as_failure: row.get::<_, i64>("counts_as_failure")? != 0,
        served_model: row.get("served_model")?,
        tokens_in: n("tokens_in")?,
        tokens_out: n("tokens_out")?,
        cache_read_tokens: n("cache_read_tokens")?,
        cache_write_tokens: n("cache_write_tokens")?,
        usd_est: row.get("usd_est")?,
        content_id: opt_col(row, "content_id")?,
        size_actual: opt_col(row, "size_actual")?,
        agy_429_quota_left: opt_col::<i64>(row, "agy_429_quota_left")?.map(|v| v != 0),
    })
}

pub fn get_attempt(conn: &Connection, attempt_id: &str) -> Result<Option<AttemptRow>, StoreError> {
    query_one(
        conn,
        "SELECT * FROM attempts WHERE id = ?",
        &[&attempt_id],
        attempt,
    )
}

/// Attempts not ended yet, oldest first.
pub fn list_running_attempts(conn: &Connection) -> Result<Vec<AttemptRow>, StoreError> {
    query(
        conn,
        "SELECT * FROM attempts WHERE ended_at IS NULL ORDER BY started_at, rowid",
        &[],
        attempt,
    )
}

/// A card's attempts, oldest first.
pub fn list_attempts_for_card(
    conn: &Connection,
    card_id: &str,
) -> Result<Vec<AttemptRow>, StoreError> {
    query(
        conn,
        "SELECT * FROM attempts WHERE card_id = ? ORDER BY started_at, rowid",
        &[&card_id],
        attempt,
    )
}

// ------------------------------------------------------------------------------------ events

/// Event levels, lowest first (`orch.events._LEVEL_ORDER`).
pub const LEVELS: &[&str] = &["info", "warn", "high"];

/// One `events` row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventRow {
    pub n: i64,
    pub id: String,
    pub ts: f64,
    pub kind: String,
    pub level: String,
    pub subject_ids: Value,
    pub payload: Value,
}

fn event(row: &Row<'_>) -> Result<EventRow, StoreError> {
    let id: String = row.get("id")?;
    let subjects: String = row.get("subject_ids")?;
    let payload: String = row.get("payload")?;
    Ok(EventRow {
        n: row.get("n")?,
        subject_ids: json(&subjects, "events", "subject_ids", &id)?,
        payload: json(&payload, "events", "payload", &id)?,
        ts: row.get("ts")?,
        kind: row.get("kind")?,
        level: row.get("level")?,
        id,
    })
}

/// The number of an event id such as "E42" (ASCII digits, at least 1).
pub fn event_number(id: &str) -> Option<i64> {
    let digits = id.strip_prefix('E')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|&n| n >= 1)
}

/// Events in id order (`orch events`). `since_id`: only events after it, oldest first, at
/// most `limit`. Without it, the latest `limit` events. `level`: that level and above.
pub fn list_events(
    conn: &Connection,
    since_id: Option<&str>,
    level: Option<&str>,
    limit: u32,
) -> Result<Vec<EventRow>, StoreError> {
    let mut cond = String::from("1=1");
    let mut args: Vec<Box<dyn ToSql>> = Vec::new();
    if let Some(since) = since_id {
        let n = event_number(since).ok_or_else(|| StoreError::BadId(since.to_string()))?;
        cond.push_str(" AND n > ?");
        args.push(Box::new(n));
    }
    if let Some(level) = level {
        let rank = LEVELS
            .iter()
            .position(|l| *l == level)
            .ok_or_else(|| StoreError::BadId(level.to_string()))?;
        let allowed = &LEVELS[rank..];
        cond.push_str(" AND level IN ");
        cond.push_str(&placeholders(allowed.len()));
        args.extend(allowed.iter().map(|l| Box::new(*l) as Box<dyn ToSql>));
    }
    args.push(Box::new(i64::from(limit)));
    let sql = if since_id.is_some() {
        format!("SELECT * FROM events WHERE {cond} ORDER BY n ASC LIMIT ?")
    } else {
        format!(
            "SELECT * FROM (SELECT * FROM events WHERE {cond} ORDER BY n DESC LIMIT ?) ORDER BY n ASC"
        )
    };
    let refs: Vec<&dyn ToSql> = args.iter().map(|a| a.as_ref()).collect();
    query(conn, &sql, &refs, event)
}

/// Which rows of the event log [`events_before`] reads.
#[derive(Clone, Copy, Debug, Default)]
pub struct EventFilter<'a> {
    /// The goal's own events and those of its cards.
    pub goal_id: Option<&'a str>,
    pub card_id: Option<&'a str>,
    /// That level and above.
    pub level: Option<&'a str>,
    /// Only events before this number.
    pub before: Option<i64>,
}

/// The latest `limit` events that `filter` lets through, oldest first.
///
/// # Errors
/// [`StoreError::BadId`] for an unknown level; a database failure or an unreadable row.
pub fn events_before(
    conn: &Connection,
    filter: EventFilter<'_>,
    limit: usize,
) -> Result<Vec<EventRow>, StoreError> {
    let rank = match filter.level {
        None => 0,
        Some(level) => LEVELS
            .iter()
            .position(|l| *l == level)
            .ok_or_else(|| StoreError::BadId(level.to_string()))?,
    };
    let mut cond = format!("level IN {}", placeholders(LEVELS.len() - rank));
    let mut args: Vec<&dyn ToSql> = LEVELS[rank..].iter().map(|l| l as &dyn ToSql).collect();
    if let Some(goal) = &filter.goal_id {
        cond.push_str(
            " AND (json_extract(subject_ids, '$.goal') = ? OR json_extract(subject_ids, '$.card') \
             IN (SELECT id FROM cards WHERE goal_id = ?))",
        );
        args.extend([goal as &dyn ToSql; 2]);
    }
    if let Some(card) = &filter.card_id {
        cond.push_str(" AND json_extract(subject_ids, '$.card') = ?");
        args.push(card);
    }
    if let Some(before) = &filter.before {
        cond.push_str(" AND n < ?");
        args.push(before);
    }
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    args.push(&limit);
    let sql = format!("SELECT * FROM events WHERE {cond} ORDER BY n DESC LIMIT ?");
    let mut rows = query(conn, &sql, &args, event)?;
    rows.reverse();
    Ok(rows)
}

// ------------------------------------------------------------------------------------ merges

/// Merges that reached main at or after `since` and still stand (`Counters.merged_today`,
/// DESIGN.md §27.3): an undone merge does not count, and neither does its undo.
///
/// # Errors
/// A database failure.
pub fn merged_since(conn: &Connection, since: f64) -> Result<i64, StoreError> {
    // Older databases have no undo.
    let sql = if crate::user_version(conn)? >= 4 {
        "SELECT COUNT(*) FROM merges m WHERE status = 'merged' AND merged_at >= ? \
         AND revert_of IS NULL AND NOT EXISTS \
         (SELECT 1 FROM merges r WHERE r.revert_of = m.id AND r.status = 'merged')"
    } else {
        "SELECT COUNT(*) FROM merges WHERE status = 'merged' AND merged_at >= ?"
    };
    let n = query_one(conn, sql, &[&since], |row| Ok(row.get::<_, i64>(0)?))?;
    Ok(n.unwrap_or(0))
}

// ------------------------------------------------------------------------------------- stops

/// One `stops` row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StopRow {
    pub id: i64,
    /// `StopScope` text: "all", or a scope with a target.
    pub scope: String,
    pub target: Option<String>,
    pub created_at: f64,
    pub cleared_at: Option<f64>,
}

/// An offering with this id is on record (`SELECT * FROM offerings WHERE id = ?` in the
/// reference's `get_offering`, which the stop op uses only for this).
pub fn offering_exists(conn: &Connection, offering_id: &str) -> Result<bool, StoreError> {
    Ok(query_one(
        conn,
        "SELECT 1 FROM offerings WHERE id = ?",
        &[&offering_id],
        |_| Ok(()),
    )?
    .is_some())
}

/// Stops not cleared yet, oldest first.
pub fn active_stops(conn: &Connection) -> Result<Vec<StopRow>, StoreError> {
    query(
        conn,
        "SELECT * FROM stops WHERE cleared_at IS NULL ORDER BY id",
        &[],
        |row| {
            Ok(StopRow {
                id: row.get("id")?,
                scope: row.get("scope")?,
                target: row.get("target")?,
                created_at: row.get("created_at")?,
                cleared_at: row.get("cleared_at")?,
            })
        },
    )
}

/// The vendors and offerings with a stop that was lifted, the last one first.
pub fn past_stops(conn: &Connection) -> Result<Vec<String>, StoreError> {
    query(
        conn,
        "SELECT target FROM stops WHERE cleared_at IS NOT NULL \
         AND scope IN ('vendor', 'offering') GROUP BY target ORDER BY MAX(id) DESC",
        &[],
        |row| Ok(row.get("target")?),
    )
}

/// A `kv` value, parsed, or `None` when the key is missing.
pub fn kv_get(conn: &Connection, key: &str) -> Result<Option<Value>, StoreError> {
    query_one(conn, "SELECT value FROM kv WHERE key = ?", &[&key], |row| {
        let text: String = row.get(0)?;
        json(&text, "kv", "value", key)
    })
}
