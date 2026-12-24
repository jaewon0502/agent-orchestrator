//! What following the CLIs came to (§4.7), as events and as rows of the home screen.

use orch_store::{Connection, StoreError, Transaction, notices, write};
use serde_json::{Value, json};

use super::engine::{Result, event};
use super::pinned::follow::{After, Followed};
use crate::events::Level;

const FOLLOWED: &str = "cli_followed";
const REFUSED: &str = "cli_refused";
const STOPPED: &str = "cli_stopped";
/// How long the home screen tells of a version that was followed.
const TOLD_S: f64 = 86_400.0;

/// One harness, and the row it gets: what of which version, and whether an event tells of it.
struct Row<'a> {
    harness: &'a str,
    kind: &'a str,
    level: Level,
    /// Names and versions only: a person of either language reads it.
    text: String,
    payload: Value,
}

impl Row<'_> {
    /// Show the row instead of the harness's other ones; an event only when it is new.
    fn show(&self, tx: &Transaction<'_>, now: f64) -> std::result::Result<bool, StoreError> {
        let mut changed = false;
        for kind in [FOLLOWED, REFUSED, STOPPED] {
            if kind != self.kind {
                changed |= notices::clear(tx, &notices::key(kind, Some(self.harness)))?;
            }
        }
        let fresh = notices::set(
            tx,
            &notices::NewNotice {
                key: &notices::key(self.kind, Some(self.harness)),
                kind: self.kind,
                level: self.level.as_str(),
                target_id: Some(self.harness),
                text_ko: &self.text,
                op: None,
                args: None,
            },
            now,
        )?;
        if fresh {
            event(
                tx,
                "cli_version",
                self.level,
                &[],
                self.payload.clone(),
                now,
            )?;
        }
        Ok(changed | fresh)
    }
}

/// Bring the rows in line with one look at the CLIs. Returns whether any changed.
pub(super) fn record(
    conn: &mut Connection,
    looks: &[(String, Followed)],
    now: f64,
) -> Result<bool> {
    let old: Vec<String> = notices::list(conn)?
        .into_iter()
        .filter(|n| n.kind == FOLLOWED && n.updated_at < now - TOLD_S)
        .map(|n| n.key)
        .collect();
    Ok(write(conn, |tx| {
        let mut changed = false;
        for key in &old {
            changed |= notices::clear(tx, key)?;
        }
        for (harness, look) in looks {
            let row = match look {
                Followed::Nothing => continue,
                Followed::Same | Followed::Now { from: None, .. } => {
                    for kind in [REFUSED, STOPPED] {
                        changed |= notices::clear(tx, &notices::key(kind, Some(harness)))?;
                    }
                    continue;
                }
                Followed::Now {
                    from: Some(from),
                    to,
                } => Row {
                    harness,
                    kind: FOLLOWED,
                    level: Level::Info,
                    text: format!("{harness} {from} \u{2192} {to}"),
                    payload: json!({"about":"cli_followed","harness":harness,"from":from,"to":to}),
                },
                Followed::Refused {
                    version,
                    lost,
                    keeps,
                } => refused(harness, version, lost, keeps),
                Followed::Stopped { installed } => stopped(harness, installed.as_deref()),
            };
            changed |= row.show(tx, now)?;
        }
        Ok(changed)
    })?)
}

fn refused<'a>(harness: &'a str, version: &str, lost: &[String], keeps: &str) -> Row<'a> {
    // Flags come from the CLI's own help.
    let lost: Vec<String> = lost
        .iter()
        .take(5)
        .map(|flag| crate::clean::clean_text(flag))
        .collect();
    let without = if lost.is_empty() {
        String::new()
    } else {
        format!(" ({})", lost.join(", "))
    };
    Row {
        harness,
        kind: REFUSED,
        level: Level::Warn,
        // As with a followed one, what runs now is after the arrow.
        text: format!("{harness} {version}{without} \u{2192} {keeps}"),
        payload: json!({
            "about": "cli_refused", "harness": harness, "from": keeps, "to": version, "lost": lost,
        }),
    }
}

fn stopped<'a>(harness: &'a str, version: Option<&str>) -> Row<'a> {
    Row {
        harness,
        kind: STOPPED,
        level: Level::High,
        text: format!("{harness} {}", version.unwrap_or("-")),
        payload: json!({"about": "cli_stopped", "harness": harness, "from": version}),
    }
}

/// Tell what a run of `version` that ended badly came to, and turn on what it turned off when
/// another version runs next.
pub(super) fn after(
    conn: &mut Connection,
    harness: &str,
    version: &str,
    after: &After,
    now: f64,
) -> Result<()> {
    if matches!(after, After::Again | After::Back { .. }) {
        crate::hold_actions::undo_drift(conn, harness, now)?;
    }
    let row = match after {
        After::Nothing | After::Again => return Ok(()),
        After::Back { to } => refused(harness, version, &[], to),
        After::Stopped => stopped(harness, Some(version)),
    };
    write(conn, |tx| row.show(tx, now))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hold_actions::DRIFT_REASON;

    fn rows(conn: &Connection) -> Vec<(String, String)> {
        let rows = notices::list(conn).unwrap().into_iter();
        rows.map(|n| (n.key, n.text_ko)).collect()
    }

    fn look(look: Followed) -> [(String, Followed); 1] {
        [("fake".to_owned(), look)]
    }

    fn db() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        orch_store::migrate(&mut conn).unwrap();
        conn
    }

    #[test]
    fn a_harness_has_one_row_for_the_last_thing_that_happened_to_its_cli() {
        let mut conn = db();
        let now = |from: Option<&str>| Followed::Now {
            from: from.map(str::to_owned),
            to: "1.4.0".into(),
        };
        let refused = Followed::Refused {
            version: "1.5.0".into(),
            lost: vec!["--model".into()],
            keeps: "1.4.0".into(),
        };
        // The first copy is no news.
        assert!(!record(&mut conn, &look(now(None)), 1.0).unwrap());
        assert!(record(&mut conn, &look(now(Some("1.2.0"))), 2.0).unwrap());
        assert_eq!(
            rows(&conn),
            [(
                "cli_followed:fake".into(),
                "fake 1.2.0 \u{2192} 1.4.0".into()
            )]
        );
        assert!(record(&mut conn, &look(refused.clone()), 3.0).unwrap());
        assert!(!record(&mut conn, &look(refused), 4.0).unwrap());
        assert!(!record(&mut conn, &look(Followed::Nothing), 5.0).unwrap());
        assert_eq!(
            rows(&conn),
            [(
                "cli_refused:fake".into(),
                "fake 1.5.0 (--model) \u{2192} 1.4.0".into()
            )]
        );
        let stopped = Followed::Stopped { installed: None };
        assert!(record(&mut conn, &look(stopped), 6.0).unwrap());
        assert_eq!(rows(&conn)[0].0, "cli_stopped:fake");
        assert!(record(&mut conn, &look(Followed::Same), 7.0).unwrap());
        assert!(rows(&conn).is_empty());
        let told: i64 = conn
            .query_row(
                "SELECT count(*) FROM events WHERE kind = 'cli_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(told, 3, "one for each new row");

        assert!(record(&mut conn, &look(now(Some("1.2.0"))), 8.0).unwrap());
        assert!(!record(&mut conn, &[], 8.0 + TOLD_S).unwrap());
        assert!(record(&mut conn, &[], 9.0 + TOLD_S).unwrap());
        assert!(rows(&conn).is_empty(), "it is told for a day");
    }

    #[test]
    fn what_a_drift_turned_off_comes_back_when_another_version_runs_next() {
        let mut conn = db();
        let earlier = format!("{DRIFT_REASON} (cli 1.0.0)");
        for (id, reason) in [
            ("new", DRIFT_REASON),
            ("before", &*earlier),
            ("by hand", "x"),
        ] {
            conn.execute(
                "INSERT INTO offerings (id, harness, route, model_alias, model, model_vendor, \
                 limit_owner, disabled, disabled_reason, updated_at) \
                 VALUES (?1, 'fake', 'r', 'a', 'm', 'v', 'o', 1, ?2, 0)",
                (id, reason),
            )
            .unwrap();
        }
        let on = |conn: &Connection| -> Vec<String> {
            let mut on = conn
                .prepare("SELECT id FROM offerings WHERE disabled = 0")
                .unwrap();
            let ids = on.query_map([], |r| r.get(0)).unwrap();
            ids.collect::<std::result::Result<_, _>>().unwrap()
        };
        after(&mut conn, "fake", "1.4.0", &After::Nothing, 1.0).unwrap();
        after(&mut conn, "fake", "1.4.0", &After::Stopped, 1.0).unwrap();
        assert!(on(&conn).is_empty());
        assert_eq!(
            rows(&conn),
            [("cli_stopped:fake".into(), "fake 1.4.0".into())]
        );
        let back = After::Back { to: "1.2.0".into() };
        after(&mut conn, "fake", "1.4.0", &back, 2.0).unwrap();
        assert_eq!(on(&conn), ["new"]);
        assert_eq!(
            rows(&conn),
            [(
                "cli_refused:fake".into(),
                "fake 1.4.0 \u{2192} 1.2.0".into()
            )]
        );
    }
}
