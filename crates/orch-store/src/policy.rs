//! What `orch policy apply` records (DESIGN §19.3; port of the v4 reference
//! `store/repo.py`: `insert_policy_snapshot`, `latest_policy_snapshot`, `upsert_offerings`,
//! `upsert_hosts`).
//!
//! The caller holds the transaction (PORTING.md R6): apply records the snapshot, the
//! offerings and the hosts together, or none of them. Rows go in the order given, which is
//! their rowid order.

use std::collections::BTreeMap;

use rusqlite::types::Value as Sql;
use rusqlite::{OptionalExtension, params};
use serde_json::Value;

use crate::routes::Offering;
use crate::{Connection, StoreError, Transaction, canon};

/// One `hosts.toml` entry: its kind and whether it is on, and the whole entry as JSON (the
/// reference stores `dataclasses.asdict` of its `HostConfig`).
pub struct Host<'a> {
    pub id: &'a str,
    pub kind: &'a str,
    pub enabled: bool,
    pub config: &'a Value,
}

/// Records an applied bundle: its hash and its files by name, as canonical JSON. Returns the
/// snapshot's id.
///
/// # Errors
/// A database failure.
pub fn insert_policy_snapshot(
    tx: &Transaction<'_>,
    hash: &str,
    files: &BTreeMap<String, String>,
    now: f64,
) -> Result<i64, StoreError> {
    let files = Value::Object(
        files
            .iter()
            .map(|(name, text)| (name.clone(), Value::String(text.clone())))
            .collect(),
    );
    tx.execute(
        "INSERT INTO policy_snapshots(hash, files, applied_at) VALUES (?, ?, ?)",
        params![hash, canon::dumps(&files), now],
    )?;
    Ok(tx.last_insert_rowid())
}

/// The last applied snapshot's id and files.
pub struct Snapshot {
    pub id: i64,
    pub hash: String,
    pub files: BTreeMap<String, String>,
    pub applied_at: f64,
}

/// The snapshot recorded last, if any.
///
/// # Errors
/// A database failure, or files that are not a JSON object of texts
/// ([`StoreError::BadJson`]).
pub fn latest_policy_snapshot(conn: &Connection) -> Result<Option<Snapshot>, StoreError> {
    let row: Option<(i64, String, String, f64)> = conn
        .query_row(
            "SELECT id, hash, files, applied_at FROM policy_snapshots ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    row.map(|(id, hash, files, applied_at)| {
        let files = serde_json::from_str(&files).map_err(|_| StoreError::BadJson {
            table: "policy_snapshots",
            column: "files",
            id: id.to_string(),
        })?;
        Ok(Snapshot {
            id,
            hash,
            files,
            applied_at,
        })
    })
    .transpose()
}

/// Stores the offerings of an applied config. Disabled flags survive; offerings missing from
/// the new config are kept with `in_config = 0`.
///
/// # Errors
/// A database failure.
pub fn upsert_offerings(
    tx: &Transaction<'_>,
    offerings: &[Offering<'_>],
    now: f64,
) -> Result<(), StoreError> {
    for o in offerings {
        tx.execute(
            "INSERT INTO offerings(id, harness, route, model_alias, model, effort, model_vendor, \
             limit_owner, in_config, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 1, ?) \
             ON CONFLICT(id) DO UPDATE SET harness = excluded.harness, route = excluded.route, \
             model_alias = excluded.model_alias, model = excluded.model, effort = excluded.effort, \
             model_vendor = excluded.model_vendor, limit_owner = excluded.limit_owner, \
             in_config = 1, updated_at = excluded.updated_at",
            params![
                o.id,
                o.harness,
                o.route,
                o.model_alias,
                o.model,
                o.effort,
                o.model_vendor,
                o.limit_owner,
                now
            ],
        )?;
    }
    leave_out(tx, "offerings", offerings.iter().map(|o| o.id), now)
}

/// Stores the `hosts.toml` entries of an applied config. Hosts missing from the new config
/// stay with `in_config = 0`.
///
/// # Errors
/// A database failure.
pub fn upsert_hosts(tx: &Transaction<'_>, hosts: &[Host<'_>], now: f64) -> Result<(), StoreError> {
    for h in hosts {
        tx.execute(
            "INSERT INTO hosts(id, kind, enabled, config, in_config, updated_at) \
             VALUES (?, ?, ?, ?, 1, ?) ON CONFLICT(id) DO UPDATE SET kind = excluded.kind, \
             enabled = excluded.enabled, config = excluded.config, in_config = 1, \
             updated_at = excluded.updated_at",
            params![h.id, h.kind, h.enabled, canon::dumps(h.config), now],
        )?;
    }
    leave_out(tx, "hosts", hosts.iter().map(|h| h.id), now)
}

/// `in_config = 0` for the rows of `table` not among `kept`.
fn leave_out<'a>(
    tx: &Transaction<'_>,
    table: &str,
    kept: impl Iterator<Item = &'a str>,
    now: f64,
) -> Result<(), StoreError> {
    let mut values = vec![Sql::Real(now)];
    values.extend(kept.map(|id| Sql::Text(id.to_string())));
    let marks = vec!["?"; values.len() - 1].join(",");
    tx.execute(
        &format!(
            "UPDATE {table} SET in_config = 0, updated_at = ? WHERE id NOT IN ({marks}) \
             AND in_config = 1"
        ),
        rusqlite::params_from_iter(values),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn offering<'a>(id: &'a str, model: &'a str) -> Offering<'a> {
        Offering {
            id,
            harness: "claude",
            route: "claude_plan",
            model_alias: "opus",
            model,
            effort: None,
            model_vendor: "anthropic",
            limit_owner: "anthropic:subscription",
        }
    }

    fn rows(conn: &rusqlite::Connection, sql: &str) -> Vec<String> {
        let mut stmt = conn.prepare(sql).unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn an_apply_keeps_disabled_flags_and_leaves_out_what_it_drops() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::migrate(&mut conn).unwrap();
        crate::write(&mut conn, |tx| {
            upsert_offerings(tx, &[offering("a", "m1"), offering("b", "m1")], 1.0)?;
            tx.execute("UPDATE offerings SET disabled = 1 WHERE id = 'a'", [])?;
            let changed = Offering {
                effort: Some("max"),
                ..offering("a", "m2")
            };
            upsert_offerings(tx, &[changed], 2.0)?;
            let cfg = json!({"kind": "mac", "enabled": true, "note": "한글"});
            upsert_hosts(
                tx,
                &[Host {
                    id: "mac",
                    kind: "mac",
                    enabled: true,
                    config: &cfg,
                }],
                2.0,
            )?;
            upsert_hosts(tx, &[], 3.0)?;
            let files = BTreeMap::from([("routes.toml".to_string(), "x = \"é\"\n".to_string())]);
            assert_eq!(insert_policy_snapshot(tx, "h", &files, 3.0)?, 1);
            assert_eq!(insert_policy_snapshot(tx, "h2", &BTreeMap::new(), 4.0)?, 2);
            Ok(())
        })
        .unwrap();
        let last = latest_policy_snapshot(&conn).unwrap().unwrap();
        assert_eq!(
            (last.id, last.hash.as_str(), last.applied_at),
            (2, "h2", 4.0)
        );
        assert!(last.files.is_empty());
        conn.execute("UPDATE policy_snapshots SET files = '[]' WHERE id = 2", [])
            .unwrap();
        assert!(matches!(
            latest_policy_snapshot(&conn),
            Err(StoreError::BadJson { id, .. }) if id == "2"
        ));
        assert_eq!(
            rows(
                &conn,
                "SELECT id || ' ' || model || ' ' || ifnull(effort, '-') || ' ' || in_config || ' ' \
                 || disabled FROM offerings"
            ),
            ["a m2 max 1 1", "b m1 - 0 0"]
        );
        assert_eq!(
            rows(&conn, "SELECT config || ' ' || in_config FROM hosts"),
            [r#"{"enabled":true,"kind":"mac","note":"한글"} 0"#]
        );
        assert_eq!(
            rows(&conn, "SELECT files FROM policy_snapshots WHERE id = 1"),
            [r#"{"routes.toml":"x = \"é\"\n"}"#]
        );
    }
}
