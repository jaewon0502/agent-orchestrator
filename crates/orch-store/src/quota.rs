//! How much of its account's limits one call used (DESIGN.md §12, `ledger.quota_pct`), from what
//! Codex reported about the account at the end of the call before and of this one. A CLI tells what
//! the whole account has used, so nothing is recorded for a call that another one ran beside.
//! `claude -p` tells after its first answer and agy before a turn: neither says where a call left
//! the account, so theirs stay empty.

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::json;

use crate::v4::{QuotaObservationRow, query_all, quota_obs_from_row};
use crate::{StoreError, read, write};

/// Two readings belong to one window when their reset times are this close.
pub const SAME_RESET_S: f64 = 60.0;
/// Seconds a stored limit reading says where the account stands. One that has not changed is
/// stored again after that.
pub const READING_HOLDS_S: f64 = 30.0 * 60.0;
/// `kv` key of when the manager last started.
const STARTED: &str = "quota:manager_started";

/// A call that no attempt stands for: one of each kind at most runs at a time.
#[derive(Clone, Copy, Debug)]
pub enum Aside {
    Judge,
    Plan,
}

impl Aside {
    /// `kv` key of the call that runs now.
    fn key(self) -> &'static str {
        match self {
            Self::Judge => "quota:runs:judge",
            Self::Plan => "quota:runs:plan",
        }
    }
}

/// The call `which` starts at `now` on `offering`. Until [`ended`] says otherwise it uses the
/// account, and its ledger row comes only then.
///
/// # Errors
/// A database failure.
pub fn began(
    tx: &Transaction<'_>,
    which: Aside,
    offering: &str,
    now: f64,
) -> Result<(), StoreError> {
    let call = json!({"offering": offering, "since": now});
    write::kv_set(tx, which.key(), &call, now)
}

/// The call `which` is over, however it went.
///
/// # Errors
/// A database failure.
pub fn ended(tx: &Transaction<'_>, which: Aside) -> Result<(), StoreError> {
    tx.execute("DELETE FROM kv WHERE key = ?1", [which.key()])?;
    Ok(())
}

/// The start and the end of another call on the account, where they are known.
type Span = (Option<f64>, Option<f64>);

/// The manager starts at `now`. A call that its end cut off used the account and has no ledger row,
/// so a reading from before says nothing of the calls to come.
///
/// # Errors
/// A database failure.
pub fn manager_started(tx: &Transaction<'_>, now: f64) -> Result<(), StoreError> {
    for which in [Aside::Judge, Aside::Plan] {
        ended(tx, which)?;
    }
    write::kv_set(tx, STARTED, &json!(now), now)
}

/// Record in the ledger row `id` how many percentage points its call moved each limit window.
/// It stays NULL where the reports do not tell, and it is taken back from the calls this one
/// turns out to have run beside.
pub(crate) fn record_moved(tx: &Transaction<'_>, id: i64) -> Result<(), StoreError> {
    let call: Option<(String, f64, f64)> = tx
        .query_row(
            "SELECT o.limit_owner, l.ts - l.duration_s, l.ts \
             FROM ledger l JOIN offerings o ON o.id = l.offering_id \
             WHERE l.id = ?1 AND l.duration_s IS NOT NULL AND o.harness = 'codex'",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((account, began, ended)) = call else {
        return Ok(());
    };
    tx.execute(
        "UPDATE ledger SET quota_pct = NULL WHERE quota_pct IS NOT NULL \
         AND ts > ?2 AND ts - duration_s < ?3 \
         AND offering_id IN (SELECT id FROM offerings WHERE limit_owner = ?1)",
        params![account, began, ended],
    )?;
    let started = read::kv_get(tx, STARTED)?.and_then(|v| v.as_f64());
    let since = started.unwrap_or(0.0).max(began - READING_HOLDS_S);
    let others = others(tx, id, &account, since)?;
    // A reading says where the account stood at `began` when nothing was used in between but by
    // the call that made it.
    let stood = |at: f64| {
        let mut later = others.iter().filter(|(_, end)| end.is_none_or(|e| e > at));
        match (later.next(), later.next()) {
            (None, _) => true,
            (Some((Some(from), Some(to))), None) => *from <= at && *to <= began,
            _ => false,
        }
    };
    let (mut before, mut after) = (BTreeMap::new(), BTreeMap::new());
    for seen in readings(tx, &account, since, ended)? {
        let side = if seen.observed_at <= began {
            &mut before
        } else {
            &mut after
        };
        side.insert(seen.window_name.clone(), seen);
    }
    let mut moved = BTreeMap::new();
    for (window, last) in after {
        let Some(first) = before.get(&window) else {
            continue;
        };
        let resets = first.resets_at.zip(last.resets_at);
        let rise = last.used_frac - first.used_frac;
        if resets.is_some_and(|(a, b)| (a - b).abs() < SAME_RESET_S)
            && rise >= 0.0
            && stood(first.observed_at)
        {
            moved.insert(window, (rise * 10_000.0).round() / 100.0);
        }
    }
    if !moved.is_empty() {
        tx.execute(
            "UPDATE ledger SET quota_pct = ?1 WHERE id = ?2",
            params![json!(moved).to_string(), id],
        )?;
    }
    Ok(())
}

/// The calls on `account` beside the one of row `id` that ended after `since` or still run.
fn others(conn: &Connection, id: i64, account: &str, since: f64) -> Result<Vec<Span>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT l.ts - l.duration_s, l.ts FROM ledger l JOIN offerings o ON o.id = l.offering_id \
         WHERE o.limit_owner = ?1 AND l.id <> ?2 AND l.ts > ?3 \
         UNION ALL \
         SELECT a.started_at, NULL FROM attempts a JOIN offerings o ON o.id = a.offering_id \
         WHERE o.limit_owner = ?1 AND a.ended_at IS NULL \
         UNION ALL \
         SELECT json_extract(k.value, '$.since'), NULL FROM kv k \
         JOIN offerings o ON o.id = json_extract(k.value, '$.offering') \
         WHERE o.limit_owner = ?1 AND k.key IN (?4, ?5)",
    )?;
    let (judge, plan) = (Aside::Judge.key(), Aside::Plan.key());
    let rows = stmt.query_map(params![account, id, since, judge, plan], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// What the workers of `account` told of it.
fn readings(
    conn: &Connection,
    account: &str,
    from: f64,
    to: f64,
) -> Result<Vec<QuotaObservationRow>, StoreError> {
    query_all(
        conn,
        "SELECT * FROM quota_observations WHERE account = ? \
         AND observed_at BETWEEN ? AND ? ORDER BY observed_at, id",
        &[&account, &from, &to],
        quota_obs_from_row,
    )
}

/// What [`record_moved`] recorded for the run of the worker of `attempt_id`: percentage points by
/// window.
///
/// # Errors
/// A database failure, or a stored value that is not JSON.
pub fn moved_by_worker(
    conn: &Connection,
    attempt_id: &str,
) -> Result<Option<serde_json::Value>, StoreError> {
    if crate::user_version(conn)? < 6 {
        return Ok(None);
    }
    let text: Option<String> = conn
        .query_row(
            "SELECT quota_pct FROM ledger WHERE attempt_id = ?1 AND role_tag IS NOT 'verify' \
             ORDER BY id LIMIT 1",
            [attempt_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    text.map(|t| crate::read::json(&t, "ledger", "quota_pct", attempt_id))
        .transpose()
}
