//! The one kept value that runs out (DESIGN.md §18.1): `claude setup-token` makes it for a year.
//! Its age is a row of the home screen before it ends.

use orch_store::{Connection, notices, write};

use super::engine::Result;
use crate::platform::setup_file;
use crate::state::StatePaths;

const AGE: &str = "token_age";
pub(crate) const SETUP_TOKEN: &str = "claude-setup-token";
const DAY_S: f64 = 86_400.0;
/// Days from which on the person is told, and those from which on it is urgent.
const OLD_DAYS: f64 = 330.0;
const LAST_DAYS: f64 = 358.0;

/// Bring the row in line with the age of the token. The dates of kept values come from
/// `setup.json`, where `orch cred add` notes them whether a manager runs or not.
pub(crate) fn sync(conn: &mut Connection, paths: &StatePaths, now: f64) -> Result<bool> {
    let dates = setup_file::credentials(paths);
    let mut fresh = Vec::new();
    for (kind, at) in &dates {
        // NULL when it was never noted.
        let known: Option<f64> = conn
            .query_row(
                "SELECT (SELECT issued_at FROM cred_meta WHERE kind = ?1)",
                [kind],
                |r| r.get(0),
            )
            .map_err(orch_store::StoreError::from)?;
        if known != Some(*at) {
            fresh.push((kind, *at));
        }
    }
    let issued = dates.iter().find(|(kind, _)| kind == SETUP_TOKEN);
    let wanted = match issued.map_or(0.0, |(_, at)| (now - at) / DAY_S) {
        age if age >= LAST_DAYS => Some("high"),
        age if age >= OLD_DAYS => Some("warn"),
        _ => None,
    };
    let key = notices::key(AGE, Some(SETUP_TOKEN));
    let shown = notices::get(conn, &key)?.map(|n| n.level);
    if fresh.is_empty() && shown.as_deref() == wanted {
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
        let Some(level) = wanted else {
            return notices::clear(tx, &key);
        };
        notices::set(
            tx,
            &notices::NewNotice {
                key: &key,
                kind: AGE,
                level,
                target_id: Some(SETUP_TOKEN),
                text_ko: "Enter a new token.",
                op: None,
                args: None,
            },
            now,
        )
    })?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_old_token_is_told_of_before_it_ends_and_a_new_one_clears_the_row() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StatePaths::new(dir.path());
        let mut conn = Connection::open_in_memory().unwrap();
        orch_store::migrate(&mut conn).unwrap();
        setup_file::record_credential(&paths, SETUP_TOKEN, 0.0).unwrap();
        // Another value has no end.
        setup_file::record_credential(&paths, "webhook", 0.0).unwrap();
        let mut at = |days: f64| {
            let changed = sync(&mut conn, &paths, days * DAY_S).unwrap();
            let rows = notices::list(&conn).unwrap().into_iter();
            (changed, rows.map(|n| (n.key, n.level)).collect::<Vec<_>>())
        };
        let row = |level: &str| vec![(format!("{AGE}:{SETUP_TOKEN}"), level.to_owned())];
        assert_eq!(at(329.0), (false, vec![]));
        assert_eq!(at(331.0), (true, row("warn")));
        assert_eq!(at(332.0), (false, row("warn")));
        assert_eq!(at(360.0), (true, row("high")));
        setup_file::record_credential(&paths, SETUP_TOKEN, 361.0 * DAY_S).unwrap();
        assert_eq!(at(361.0), (true, vec![]));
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
