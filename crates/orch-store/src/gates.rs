//! What the deterministic checks keep between two changes (DESIGN.md §32.1, schema 7): how often
//! a rule is broken in a repository that could not start clean, and when each rule found
//! something.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::params;

use crate::{Connection, StoreError, Transaction, user_version};

/// The goals whose rows `rule_firings` keeps: a rule is idle when none of them has one.
const FIRING_GOALS: i64 = 30;
/// The schema that brought the tables.
const SCHEMA: u32 = 7;

/// How often each rule is broken in each file, by the rule and the path. A pair that is not
/// there counts as 0.
pub type Counts = BTreeMap<(String, String), i64>;

/// Record that each of `rules` found something in the work of a goal, and drop the rows of the
/// goals before the last thirty. `source` is "check" or "judge".
///
/// # Errors
/// A database failure.
pub fn rules_fired(
    tx: &Transaction<'_>,
    source: &str,
    goal_id: &str,
    attempt_id: Option<&str>,
    rules: &BTreeSet<&str>,
    now: f64,
) -> Result<(), StoreError> {
    if rules.is_empty() || user_version(tx)? < SCHEMA {
        return Ok(());
    }
    for rule in rules {
        tx.execute(
            "INSERT INTO rule_firings(rule_id, source, goal_id, attempt_id, created_at) \
             VALUES (?, ?, ?, ?, ?)",
            params![rule, source, goal_id, attempt_id, now],
        )?;
    }
    tx.execute(
        "DELETE FROM rule_firings WHERE goal_id NOT IN \
         (SELECT id FROM goals ORDER BY created_at DESC, rowid DESC LIMIT ?)",
        [FIRING_GOALS],
    )?;
    Ok(())
}

/// The baseline of a repository.
///
/// # Errors
/// A database failure.
pub fn ratchet(conn: &Connection, repo_id: &str) -> Result<Counts, StoreError> {
    if user_version(conn)? < SCHEMA {
        return Ok(Counts::new());
    }
    let mut stmt =
        conn.prepare("SELECT rule_id, path, count FROM ratchet_baselines WHERE repo_id = ?")?;
    let rows = stmt.query_map([repo_id], |r| Ok(((r.get(0)?, r.get(1)?), r.get(2)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Write down what was counted when a tool ran on the repository for the first time.
///
/// # Errors
/// A database failure.
pub fn start_ratchet(
    tx: &Transaction<'_>,
    repo_id: &str,
    counts: &Counts,
    now: f64,
) -> Result<(), StoreError> {
    if user_version(tx)? < SCHEMA {
        return Ok(());
    }
    for ((rule, path), count) in counts.iter().filter(|(_, n)| **n > 0) {
        tx.execute(
            "INSERT INTO ratchet_baselines(repo_id, rule_id, path, count, updated_at) \
             VALUES (?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
            params![repo_id, rule, path, count, now],
        )?;
    }
    Ok(())
}

/// Lower the baseline to `counts`, where they are lower. It never rises, whatever is on main.
///
/// # Errors
/// A database failure.
pub fn sink_ratchet(
    tx: &Transaction<'_>,
    repo_id: &str,
    counts: &Counts,
    now: f64,
) -> Result<(), StoreError> {
    if counts.is_empty() || user_version(tx)? < SCHEMA {
        return Ok(());
    }
    for ((rule, path), count) in counts {
        tx.execute(
            "UPDATE ratchet_baselines SET count = ?, updated_at = ? \
             WHERE repo_id = ? AND rule_id = ? AND path = ? AND count > ?",
            params![count, now, repo_id, rule, path, count],
        )?;
    }
    tx.execute(
        "DELETE FROM ratchet_baselines WHERE repo_id = ? AND count <= 0",
        [repo_id],
    )?;
    Ok(())
}
