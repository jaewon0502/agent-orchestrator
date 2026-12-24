//! Durable routing decisions for the synchronous manager (§4.4, §5).
//! A route list passed to a single engine need not contain the entire applied
//! config. Recording a refusal must never remove unrelated offerings.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::params;

use crate::{Connection, StoreError, Transaction};

pub struct Offering<'a> {
    pub id: &'a str,
    pub harness: &'a str,
    pub route: &'a str,
    pub model_alias: &'a str,
    pub model: &'a str,
    pub effort: Option<&'a str>,
    pub model_vendor: &'a str,
    pub limit_owner: &'a str,
}

/// Disable one applied offering, also supporting engines started directly
/// with injected routes before a config import.
///
/// # Errors
/// A database failure.
pub fn disable(
    tx: &Transaction<'_>,
    o: &Offering<'_>,
    reason: &str,
    now: f64,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO offerings(id,harness,route,model_alias,model,effort,model_vendor,limit_owner, \
         disabled,disabled_reason,updated_at) VALUES (?,?,?,?,?,?,?,?,1,?,?) \
         ON CONFLICT(id) DO UPDATE SET disabled=1,disabled_reason=excluded.disabled_reason, \
         updated_at=excluded.updated_at",
        params![
            o.id,
            o.harness,
            o.route,
            o.model_alias,
            o.model,
            o.effort,
            o.model_vendor,
            o.limit_owner,
            reason,
            now
        ],
    )?;
    Ok(())
}

/// Allow again every offering, of `harness` or of all, that was disabled for exactly
/// `reason`, and name them.
///
/// # Errors
/// A database failure.
pub fn enable(
    tx: &Transaction<'_>,
    reason: &str,
    harness: Option<&str>,
    now: f64,
) -> Result<Vec<String>, StoreError> {
    let mut stmt = tx.prepare(
        "UPDATE offerings SET disabled=0,disabled_reason=NULL,updated_at=?2 \
         WHERE disabled=1 AND disabled_reason=?1 AND (?3 IS NULL OR harness=?3) RETURNING id",
    )?;
    let ids = stmt.query_map(params![reason, now, harness], |r| r.get(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

/// Keep the later reset for an account-wide limit (the empty window, §4.4).
///
/// # Errors
/// A database failure.
pub fn exhaust(tx: &Transaction<'_>, owner: &str, until: f64, now: f64) -> Result<f64, StoreError> {
    Ok(tx.query_row(
        "INSERT INTO limit_state(limit_owner,window_name,exhausted_until,updated_at) VALUES (?,'',?,?) \
         ON CONFLICT(limit_owner,window_name) DO UPDATE SET \
         exhausted_until=MAX(COALESCE(exhausted_until,excluded.exhausted_until),excluded.exhausted_until), \
         updated_at=excluded.updated_at RETURNING exhausted_until",
        params![owner,until,now],
        |r| r.get(0),
    )?)
}

/// Read both sets once before scheduling. A limit owner can cover many
/// routes, including one the manager has not yet tried.
#[derive(Default)]
pub struct Unavailable {
    pub disabled: BTreeSet<String>,
    pub exhausted: BTreeSet<String>,
    pub models: BTreeMap<String, BTreeSet<String>>,
}

/// # Errors
/// A database failure.
pub fn unavailable(conn: &Connection, now: f64) -> Result<Unavailable, StoreError> {
    let mut routes = Unavailable::default();
    let mut disabled = conn.prepare("SELECT id FROM offerings WHERE disabled = 1")?;
    routes.disabled = disabled
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut query = conn.prepare(
        "SELECT limit_owner,window_name,exhausted_until FROM limit_state WHERE exhausted_until > ?",
    )?;
    let mut rows = query.query([now])?;
    while let Some(row) = rows.next()? {
        let owner: String = row.get(0)?;
        let window: String = row.get(1)?;
        let until: f64 = row.get(2)?;
        // Only trust a per-model list for this exact reset. Missing or stale
        // lists block the whole owner (manager.core._load_bundles).
        if !window.is_empty()
            && let Some(saved) =
                crate::read::kv_get(conn, &format!("limit_models:{owner}:{window}"))?
            && saved["until"].as_f64() == Some(until)
            && let Some(models) = saved["models"].as_array()
        {
            let mut models = models.iter().filter_map(|m| m.as_str()).peekable();
            if models.peek().is_some() {
                routes
                    .models
                    .entry(owner)
                    .or_default()
                    .extend(models.map(str::to_string));
                continue;
            }
        }
        routes.exhausted.insert(owner);
    }
    Ok(routes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{migrate, write};

    #[test]
    fn named_window_needs_matching_model_evidence() -> Result<(), StoreError> {
        let mut db = Connection::open_in_memory()?;
        migrate(&mut db)?;
        write(&mut db, |tx| {
            tx.execute("INSERT INTO limit_state VALUES ('pool','hour',30,1)", [])?;
            for (until, scoped) in [(20., false), (30., true)] {
                crate::write::kv_set(
                    tx,
                    "limit_models:pool:hour",
                    &serde_json::json!({"until":until,"models":["example"]}),
                    2.,
                )?;
                let blocked = unavailable(tx, 10.)?;
                assert_eq!(blocked.exhausted.contains("pool"), !scoped);
                assert_eq!(
                    blocked
                        .models
                        .get("pool")
                        .is_some_and(|m| m.contains("example")),
                    scoped
                );
            }
            Ok(())
        })
    }

    #[test]
    fn a_refusal_survives_reopen_and_cannot_shorten_an_active_limit() -> Result<(), StoreError> {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("store.db");
        let mut db = crate::open(&path)?;
        migrate(&mut db)?;
        let o = Offering {
            id: "first",
            harness: "fake",
            route: "local",
            model_alias: "one",
            model: "m",
            effort: None,
            model_vendor: "vendor",
            limit_owner: "pool",
        };
        write(&mut db, |tx| {
            disable(tx, &o, "login required", 1.)?;
            disable(tx, &o, "login required", 2.)?;
            assert_eq!(exhaust(tx, "pool", 40., 2.)?, 40.);
            assert_eq!(exhaust(tx, "pool", 20., 3.)?, 40.);
            Ok(())
        })?;
        drop(db);
        let db = crate::open(&path)?;
        assert!(unavailable(&db, 39.)?.exhausted.contains("pool"));
        let after = unavailable(&db, 40.)?;
        assert!(after.exhausted.is_empty());
        assert!(after.disabled.contains("first"));
        Ok(())
    }
}
