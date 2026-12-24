//! What a person has to log in to again or to renew (DESIGN.md §6.3, §18.1, §26.4), as the
//! rows of the home screen.

use std::collections::BTreeSet;

use orch_store::{Connection, StoreError, Transaction, notices, write};

use super::LOGIN_REQUIRED;
use super::engine::Result;
use crate::platform::setup_file;
use crate::state::StatePaths;

const AGY_LOGIN: &str = "agy_login";
const MISSING: &str = "credential_missing";
const AGE: &str = "token_age";
/// The one kept value that runs out: `claude setup-token` makes it for a year.
pub(crate) const SETUP_TOKEN: &str = "claude-setup-token";
const DAY_S: f64 = 86_400.0;
/// Days from which on the person is told, and those from which on it is urgent.
const OLD_DAYS: f64 = 330.0;
const LAST_DAYS: f64 = 358.0;

/// Bring the rows in line with the routes that lost their login and with the age of the
/// token. The dates of kept values come from `setup.json`, where `orch cred add` notes them
/// whether a manager runs or not.
pub(crate) fn sync(conn: &mut Connection, paths: &StatePaths, now: f64) -> Result<bool> {
    let dates = setup_file::credentials(paths);
    let known = |kind: &str| -> std::result::Result<Option<f64>, StoreError> {
        // NULL when it was never noted.
        Ok(conn.query_row(
            "SELECT (SELECT issued_at FROM cred_meta WHERE kind = ?1)",
            [kind],
            |r| r.get(0),
        )?)
    };
    let mut fresh = Vec::new();
    for (kind, at) in &dates {
        if known(kind)? != Some(*at) {
            fresh.push((kind.clone(), *at));
        }
    }
    let wanted = wanted(conn, &dates, now)?;
    let shown: BTreeSet<(String, String, String)> = notices::list(conn)?
        .into_iter()
        .filter(|n| [AGY_LOGIN, MISSING, AGE].contains(&n.kind.as_str()))
        .filter_map(|n| Some((n.kind, n.target_id?, n.level)))
        .collect();
    if fresh.is_empty() && shown == wanted {
        return Ok(false);
    }
    Ok(write(conn, |tx| {
        for (kind, at) in &fresh {
            tx.execute(
                "INSERT INTO cred_meta (kind, added_at, issued_at, updated_at) \
                 VALUES (?1, ?2, ?2, ?3) ON CONFLICT(kind) DO UPDATE SET \
                 issued_at = excluded.issued_at, updated_at = excluded.updated_at",
                (kind, at, now),
            )?;
        }
        for (kind, target, _) in shown.difference(&wanted) {
            notices::clear(tx, &notices::key(kind, Some(target)))?;
        }
        for row in wanted.difference(&shown) {
            tell(tx, row, now)?;
        }
        Ok(shown != wanted)
    })?)
}

/// Kind, harness (or kind of value) and level of every row there should be.
fn wanted(
    conn: &Connection,
    dates: &[(String, f64)],
    now: f64,
) -> std::result::Result<BTreeSet<(String, String, String)>, StoreError> {
    let mut lost = conn.prepare(
        "SELECT DISTINCT harness FROM offerings \
         WHERE in_config = 1 AND disabled = 1 AND disabled_reason = ?1",
    )?;
    let mut rows = BTreeSet::new();
    for harness in lost.query_map([LOGIN_REQUIRED], |r| r.get::<_, String>(0))? {
        let harness = harness?;
        let kind = if harness == "agy" { AGY_LOGIN } else { MISSING };
        rows.insert((kind.to_owned(), harness, "high".to_owned()));
    }
    if let Some((_, at)) = dates.iter().find(|(kind, _)| kind == SETUP_TOKEN) {
        let age = (now - at) / DAY_S;
        if age >= OLD_DAYS {
            let level = if age >= LAST_DAYS { "high" } else { "warn" };
            rows.insert((AGE.to_owned(), SETUP_TOKEN.to_owned(), level.to_owned()));
        }
    }
    Ok(rows)
}

fn tell(
    tx: &Transaction<'_>,
    (kind, target, level): &(String, String, String),
    now: f64,
) -> std::result::Result<bool, StoreError> {
    notices::set(
        tx,
        &notices::NewNotice {
            key: &notices::key(kind, Some(target)),
            kind,
            level,
            target_id: Some(target),
            text_ko: "Log in again or enter a new value.",
            op: None,
            args: None,
        },
        now,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(conn: &Connection) -> Vec<(String, String)> {
        notices::list(conn)
            .unwrap()
            .into_iter()
            .map(|n| (n.key, n.level))
            .collect()
    }

    fn db() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        orch_store::migrate(&mut conn).unwrap();
        conn
    }

    #[test]
    fn a_lost_login_is_a_row_until_the_route_is_back() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StatePaths::new(dir.path());
        let mut conn = db();
        assert!(!sync(&mut conn, &paths, 1.0).unwrap());
        for (id, harness, reason) in [
            ("a1", "agy", LOGIN_REQUIRED),
            ("a2", "agy", LOGIN_REQUIRED),
            ("c1", "codex", LOGIN_REQUIRED),
            ("k1", "claude", "something else"),
        ] {
            conn.execute(
                "INSERT INTO offerings (id, harness, route, model_alias, model, model_vendor, \
                 limit_owner, disabled, disabled_reason, updated_at) \
                 VALUES (?1, ?2, 'r', 'm', 'm', 'v', 'o', 1, ?3, 0)",
                [id, harness, reason],
            )
            .unwrap();
        }
        assert!(sync(&mut conn, &paths, 2.0).unwrap());
        let high = |k: &str| (k.to_owned(), "high".to_owned());
        assert_eq!(
            rows(&conn),
            [high("agy_login:agy"), high("credential_missing:codex")]
        );
        assert!(!sync(&mut conn, &paths, 3.0).unwrap());

        write(&mut conn, |tx| {
            super::super::worker_failure::login_found(tx, Some("agy"), 4.0)
        })
        .unwrap();
        assert!(sync(&mut conn, &paths, 5.0).unwrap());
        assert_eq!(rows(&conn), [high("credential_missing:codex")]);

        // The person took that CLI out of the routes: nothing needs its login any more.
        conn.execute("UPDATE offerings SET in_config = 0 WHERE id = 'c1'", [])
            .unwrap();
        assert!(sync(&mut conn, &paths, 6.0).unwrap());
        assert!(rows(&conn).is_empty());
    }

    #[test]
    fn an_old_token_is_told_of_before_it_ends_and_a_new_one_clears_the_row() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StatePaths::new(dir.path());
        let mut conn = db();
        setup_file::record_credential(&paths, SETUP_TOKEN, 0.0).unwrap();
        // Another value has no end.
        setup_file::record_credential(&paths, "webhook", 0.0).unwrap();
        assert!(!sync(&mut conn, &paths, 329.0 * DAY_S).unwrap());
        let row = |level: &str| vec![(format!("{AGE}:{SETUP_TOKEN}"), level.to_owned())];
        assert!(sync(&mut conn, &paths, 331.0 * DAY_S).unwrap());
        assert_eq!(rows(&conn), row("warn"));
        assert!(sync(&mut conn, &paths, 360.0 * DAY_S).unwrap());
        assert_eq!(rows(&conn), row("high"));
        setup_file::record_credential(&paths, SETUP_TOKEN, 361.0 * DAY_S).unwrap();
        assert!(sync(&mut conn, &paths, 361.0 * DAY_S).unwrap());
        assert!(rows(&conn).is_empty());
        let issued: f64 = conn
            .query_row(
                "SELECT issued_at FROM cred_meta WHERE kind = ?1",
                [SETUP_TOKEN],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(issued, 361.0 * DAY_S);
    }
}
