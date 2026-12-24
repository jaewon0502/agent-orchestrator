//! Manager-written board notices (schema 3, §18.1, `store.repo`).

use rusqlite::{Row, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::canon::dumps;
use crate::read::{LEVELS, query, query_one};
use crate::{Connection, StoreError, Transaction};

/// Bound each row in the board message by characters, as in the reference.
pub const NOTICE_TEXT_STORE_MAX: usize = 1000;

// model.NoticeKind. A reader skips unknown kinds written by newer managers.
const KINDS: &[&str] = &[
    "state_root_instructions",
    "source_ahead",
    "result_fetch",
    "token_missing",
    "token_age",
    "baseline_blocked",
    "setup_r2_preflight",
    "r2_place_down",
    "setup_r2_exe_missing",
    "no_cross_verifier",
    "cli_stopped",
    "daemon_missing",
    "agy_login",
    "credential_missing",
    "cli_followed",
    "cli_refused",
    "model_plan_changed",
];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Notice {
    pub key: String,
    pub kind: String,
    pub level: String,
    pub target_id: Option<String>,
    pub text_ko: String,
    pub op: Option<String>,
    pub args: Value,
    pub created_at: f64,
    pub updated_at: f64,
}

pub struct NewNotice<'a> {
    pub key: &'a str,
    pub kind: &'a str,
    pub level: &'a str,
    pub target_id: Option<&'a str>,
    pub text_ko: &'a str,
    pub op: Option<&'a str>,
    pub args: Option<&'a Value>,
}

/// The conventional key for one row per kind and target.
#[must_use]
pub fn key(kind: &str, target_id: Option<&str>) -> String {
    match target_id {
        Some(target) => format!("{kind}:{target}"),
        None => kind.to_owned(),
    }
}

fn notice(row: &Row<'_>) -> Result<Option<Notice>, StoreError> {
    let kind: String = row.get("kind")?;
    if !KINDS.contains(&kind.as_str()) {
        return Ok(None);
    }
    let level: String = row.get("level")?;
    let args: String = row.get("args")?;
    Ok(Some(Notice {
        key: row.get("key")?,
        kind,
        level: if LEVELS.contains(&level.as_str()) {
            level
        } else {
            "warn".into()
        },
        target_id: row.get("target_id")?,
        text_ko: row.get("text_ko")?,
        op: row.get("op")?,
        args: serde_json::from_str(&args)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({})),
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    }))
}

/// # Errors
/// A database failure.
pub fn get(conn: &Connection, key: &str) -> Result<Option<Notice>, StoreError> {
    Ok(query_one(conn, "SELECT * FROM notices WHERE key = ?", &[&key], notice)?.flatten())
}

/// Highest level first, then oldest first. A reader before migration to V3 sees no notices.
///
/// # Errors
/// A database failure.
pub fn list(conn: &Connection) -> Result<Vec<Notice>, StoreError> {
    if !conn.table_exists(None, "notices")? {
        return Ok(Vec::new());
    }
    let rows = query(
        conn,
        "SELECT * FROM notices ORDER BY CASE level WHEN 'high' THEN 0 WHEN 'info' THEN 2 ELSE 1 END, created_at, key",
        &[],
        notice,
    )?;
    Ok(rows.into_iter().flatten().collect())
}

/// Return true only for new or changed content so a repeated check emits no duplicate event.
/// Compare the stored, truncated text and canonical JSON, including changes to nullable fields.
///
/// # Errors
/// An unknown kind or level, non-object arguments or a database failure.
pub fn set(tx: &Transaction<'_>, n: &NewNotice<'_>, now: f64) -> Result<bool, StoreError> {
    if !KINDS.contains(&n.kind) {
        return Err(StoreError::Invalid("unknown notice kind"));
    }
    if !LEVELS.contains(&n.level) {
        return Err(StoreError::Invalid("invalid notice level"));
    }
    let args = match n.args {
        None => "{}".to_owned(),
        Some(v) if v.is_object() => dumps(v),
        Some(_) => return Err(StoreError::Invalid("notice arguments must be an object")),
    };
    let text: String = n.text_ko.chars().take(NOTICE_TEXT_STORE_MAX).collect();
    let changed = tx.execute(
        "INSERT INTO notices(key, kind, level, target_id, text_ko, op, args, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(key) DO UPDATE SET \
         kind = excluded.kind, level = excluded.level, target_id = excluded.target_id, \
         text_ko = excluded.text_ko, op = excluded.op, args = excluded.args, updated_at = excluded.updated_at \
         WHERE (kind, level, target_id, text_ko, op, args) IS NOT \
         (excluded.kind, excluded.level, excluded.target_id, excluded.text_ko, excluded.op, excluded.args)",
        params![n.key, n.kind, n.level, n.target_id, text, n.op, args, now, now],
    )?;
    Ok(changed == 1)
}

/// # Errors
/// A database failure.
pub fn clear(tx: &Transaction<'_>, key: &str) -> Result<bool, StoreError> {
    Ok(tx.execute("DELETE FROM notices WHERE key = ?", [key])? == 1)
}

/// Delete rows matching every supplied filter. Prefixes are literal and case-sensitive.
///
/// # Errors
/// Missing filters, an unknown kind or a database failure.
pub fn clear_matching(
    tx: &Transaction<'_>,
    kind: Option<&str>,
    prefix: Option<&str>,
) -> Result<usize, StoreError> {
    if kind.is_none() && prefix.is_none() {
        return Err(StoreError::Invalid("need a notice kind or key prefix"));
    }
    if kind.is_some_and(|k| !KINDS.contains(&k)) {
        return Err(StoreError::Invalid("unknown notice kind"));
    }
    Ok(tx.execute(
        "DELETE FROM notices WHERE (?1 IS NULL OR kind = ?1) \
         AND (?2 IS NULL OR substr(key, 1, length(?2)) = ?2)",
        params![kind, prefix],
    )?)
}
