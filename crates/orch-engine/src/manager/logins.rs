//! The logins of the routes (§6.3). Each CLI's free check runs beside the manager: at start,
//! when a route is turned on, after a run that needed a login, and from time to time. A login
//! that is missing switches off every route of the CLI; once it is back they come on again.
//! Without any route nothing is checked: the person chooses the first ones when they open orch
//! (§23.1), and `orch status` tells them to.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{Receiver, TryRecvError, channel};

use orch_contract::LoginState;
use orch_store::{Connection, StoreError};
use serde_json::json;

use super::engine::event;
use crate::events::Level;
use crate::hold_actions::{LOGIN_REASON, leak_disabled, turn_off, turn_on};

/// The free login check of one CLI, by its harness name. It calls no model.
pub type LoginCheck = std::sync::Arc<dyn Fn(&str) -> LoginState + Send + Sync>;

/// How often a login is checked, and how often while it is missing.
const EVERY_S: f64 = 6.0 * 3600.0;
const MISSING_EVERY_S: f64 = 900.0;
/// The reason of a route that a check switched off.
pub const LOGIN_MISSING: &str = "login missing";

/// Whether a route that is off for `reason` only waits for a login.
pub(crate) fn waits_for_login(reason: &str) -> bool {
    [LOGIN_MISSING, LOGIN_REASON].contains(&reason)
}

#[derive(Default)]
pub(super) struct Logins {
    check: Option<LoginCheck>,
    /// The last check of each CLI: as of when it knows the routes, and when the next is due.
    checked: BTreeMap<String, (f64, f64)>,
    running: Option<(String, f64, Receiver<LoginState>)>,
    /// The CLIs whose last check could not tell.
    unclear: BTreeSet<String>,
}

impl Logins {
    pub(super) fn new(check: LoginCheck) -> Self {
        Self {
            check: Some(check),
            ..Self::default()
        }
    }

    /// A run could not start for want of a login: ask again soon, whatever the last check
    /// said.
    pub(super) fn doubt(&mut self, harness: &str) {
        if let Some((at, next)) = self.checked.get_mut(harness) {
            *next = next.min(*at + MISSING_EVERY_S);
        }
    }

    /// Take the answer of a check that ended and start the next one that is due, one at a
    /// time. Never waits for a CLI. Returns whether a route changed.
    pub(super) fn step(&mut self, conn: &mut Connection, now: f64) -> Result<bool, StoreError> {
        let Some(check) = self.check.clone() else {
            return Ok(false);
        };
        let mut changed = false;
        if let Some((harness, started, answer)) = &self.running {
            let state = match answer.try_recv() {
                Err(TryRecvError::Empty) => return Ok(false),
                answer => answer.unwrap_or(LoginState::Unknown),
            };
            let (harness, started) = (harness.clone(), *started);
            self.running = None;
            let overtaken = |(of, at): &(String, f64)| *of == harness && *at > started;
            // A route changed while it ran, by a person's own check say: it is asked again.
            if !routes(conn)?.iter().any(overtaken) {
                self.tell_unclear(conn, &harness, state, now)?;
                // What the check itself changes is no news for the next one.
                changed = settle(conn, &harness, state, false, now)?;
                let at = if changed { now } else { started };
                let every = if waiting(conn, &harness)? {
                    MISSING_EVERY_S
                } else {
                    EVERY_S
                };
                self.checked.insert(harness, (at, now + every));
            }
        }
        let due = routes(conn)?.into_iter().find(|(harness, changed)| {
            self.checked
                .get(harness)
                .is_none_or(|(at, next)| changed > at || now >= *next)
        });
        if let Some((harness, _)) = due {
            let (sent, answer) = channel();
            let asked = harness.clone();
            std::thread::spawn(move || sent.send(check(&asked)));
            self.running = Some((harness, now, answer));
        }
        Ok(changed)
    }

    /// One event when the checks of `harness` stop telling, not one for each.
    fn tell_unclear(
        &mut self,
        conn: &mut Connection,
        harness: &str,
        state: LoginState,
        now: f64,
    ) -> Result<(), StoreError> {
        if matches!(state, LoginState::Missing | LoginState::Ok) {
            self.unclear.remove(harness);
        } else if self.unclear.insert(harness.to_owned()) {
            // The reference has one kind for its login check, named after its only CLI.
            let about = json!({"harness": harness, "state": "unknown"});
            orch_store::write(conn, |tx| {
                event(tx, "agy_login", Level::Info, &[], about, now)
            })?;
        }
        Ok(())
    }
}

/// The routes that a login of their CLI carries, not a key.
const BY_LOGIN: &str = "in_config = 1 AND limit_owner LIKE '%:subscription'";

/// The CLIs with a route that is on or waits for a login, and when one of these last changed.
fn routes(conn: &Connection) -> Result<Vec<(String, f64)>, StoreError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT harness, MAX(updated_at) FROM offerings \
         WHERE {BY_LOGIN} AND (disabled = 0 OR disabled_reason IN (?1, ?2)) \
         GROUP BY harness ORDER BY harness",
    ))?;
    let rows = stmt.query_map([LOGIN_MISSING, LOGIN_REASON], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn waiting(conn: &Connection, harness: &str) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        &format!(
            "SELECT EXISTS (SELECT 1 FROM offerings WHERE {BY_LOGIN} AND disabled = 1 \
             AND harness = ?1 AND disabled_reason IN (?2, ?3))"
        ),
        [harness, LOGIN_MISSING, LOGIN_REASON],
        |r| r.get(0),
    )?)
}

/// Apply what a login check of `harness` found. Missing: every route of it goes off. There:
/// the routes that went off for the login come back, but one that a run found without a login
/// only when a person asked for the check or after a while, because that run and the check
/// disagree. Unknown changes nothing. Returns whether a route changed.
pub(crate) fn settle(
    conn: &mut Connection,
    harness: &str,
    state: LoginState,
    asked: bool,
    now: f64,
) -> Result<bool, StoreError> {
    if !matches!(state, LoginState::Missing | LoginState::Ok) {
        return Ok(false);
    }
    orch_store::write(conn, |tx| {
        let rows: Vec<(String, Option<String>, f64)> = tx
            .prepare(&format!(
                "SELECT id, CASE disabled WHEN 1 THEN COALESCE(disabled_reason, '') END, updated_at \
                 FROM offerings WHERE {BY_LOGIN} AND harness = ?1 ORDER BY id",
            ))?
            .query_map([harness], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        let mut changed = false;
        for (id, off, since) in rows {
            let wanted = match (state, off.as_deref()) {
                (LoginState::Missing, None | Some(LOGIN_REASON)) => true,
                (LoginState::Ok, Some(LOGIN_MISSING)) => true,
                (LoginState::Ok, Some(LOGIN_REASON)) => asked || now >= since + MISSING_EVERY_S,
                _ => false,
            };
            // One that is off after a leak waits for the person, whatever its reason says.
            if !wanted || (off.is_some() && leak_disabled(tx, &id)?) {
                continue;
            }
            if state == LoginState::Ok {
                turn_on(tx, &id, "the login is back", now)?;
            } else {
                turn_off(tx, &id, LOGIN_MISSING, Level::High, now)?;
            }
            changed = true;
        }
        Ok(changed)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        orch_store::migrate(&mut conn).unwrap();
        for (id, harness, off) in [
            ("agy.a", "agy", None),
            ("agy.api", "agy", None),
            ("agy.b", "agy", None),
            ("agy.leaked", "agy", Some(LOGIN_REASON)),
            ("agy.off", "agy", Some("turned off by a person")),
            ("claude.c", "claude", None),
        ] {
            conn.execute(
                "INSERT INTO offerings (id, harness, route, model_alias, model, model_vendor, \
                 limit_owner, disabled, disabled_reason, updated_at) \
                 VALUES (?1, ?2, 'r', 'm', 'm', 'v', \
                 CASE ?1 WHEN 'agy.api' THEN '' ELSE 'v:subscription' END, ?3 IS NOT NULL, ?3, 1)",
                (id, harness, off),
            )
            .unwrap();
        }
        orch_store::write(&mut conn, |tx| {
            event(
                tx,
                "leak_detected",
                Level::High,
                &[("offering", "agy.leaked")],
                json!({"registered": true}),
                1.0,
            )
        })
        .unwrap();
        conn
    }

    fn off(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT id FROM offerings WHERE disabled = 1 ORDER BY id")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn told(conn: &Connection, kind: &str, level: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM events WHERE kind = ?1 AND level = ?2",
            [kind, level],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn a_missing_login_switches_its_routes_off_until_it_is_back() {
        let mut conn = db();
        let before = off(&conn);
        assert!(!settle(&mut conn, "agy", LoginState::Unknown, false, 2.0).unwrap());
        assert_eq!(off(&conn), before);
        assert!(settle(&mut conn, "agy", LoginState::Missing, false, 3.0).unwrap());
        assert!(!settle(&mut conn, "agy", LoginState::Missing, false, 4.0).unwrap());
        assert_eq!(off(&conn), ["agy.a", "agy.b", "agy.leaked", "agy.off"]);
        assert_eq!(told(&conn, "offering_disabled", "high"), 2);
        // Neither the leaked route nor the person's own choice follows the login, and a route
        // on a key needs none.
        assert!(settle(&mut conn, "agy", LoginState::Ok, false, 5.0).unwrap());
        assert_eq!(off(&conn), before);
    }

    /// The only route of a CLI, which a run found without a login first, still tells it once.
    #[test]
    fn a_login_that_a_run_found_missing_is_told_as_high_too() {
        let mut conn = db();
        conn.execute(
            "UPDATE offerings SET disabled = 1, disabled_reason = ?1 WHERE id = 'claude.c'",
            [LOGIN_REASON],
        )
        .unwrap();
        for now in [3.0, 4.0] {
            settle(&mut conn, "claude", LoginState::Missing, false, now).unwrap();
        }
        assert_eq!(told(&conn, "offering_disabled", "high"), 1);
    }

    #[test]
    fn a_run_that_disagrees_with_the_check_is_tried_again_only_after_a_while() {
        let mut conn = db();
        conn.execute(
            "UPDATE offerings SET disabled = 1, disabled_reason = ?1, updated_at = 100 \
             WHERE id = 'agy.a'",
            [LOGIN_REASON],
        )
        .unwrap();
        let mut back = |asked, now| settle(&mut conn, "agy", LoginState::Ok, asked, now).unwrap();
        assert!(!back(false, 101.0));
        assert!(back(false, 100.0 + MISSING_EVERY_S));
        conn.execute(
            "UPDATE offerings SET disabled = 1, disabled_reason = ?1, updated_at = 2000 \
             WHERE id = 'agy.a'",
            [LOGIN_REASON],
        )
        .unwrap();
        assert!(settle(&mut conn, "agy", LoginState::Ok, true, 2001.0).unwrap());
    }

    #[test]
    fn a_login_is_checked_at_start_after_a_change_and_from_time_to_time() {
        let mut conn = db();
        let (sent, asked) = channel();
        let state = std::sync::Arc::new(std::sync::Mutex::new(LoginState::Ok));
        let answer = std::sync::Arc::clone(&state);
        let mut logins = Logins::new(std::sync::Arc::new(move |harness: &str| {
            sent.send(harness.to_owned()).unwrap();
            *answer.lock().unwrap()
        }));
        // Steps until no check is left to run, and names the CLIs that were asked.
        let run = |logins: &mut Logins, conn: &mut Connection, now: f64| -> Vec<String> {
            loop {
                logins.step(conn, now).unwrap();
                if logins.running.is_none() {
                    return asked.try_iter().collect();
                }
                std::thread::yield_now();
            }
        };
        assert_eq!(run(&mut logins, &mut conn, 10.0), ["agy", "claude"]);
        assert!(run(&mut logins, &mut conn, 11.0).is_empty());
        // A run needed a login, and the check says so too.
        *state.lock().unwrap() = LoginState::Missing;
        conn.execute(
            "UPDATE offerings SET disabled = 1, disabled_reason = ?1, updated_at = 12 \
             WHERE id = 'agy.a'",
            [LOGIN_REASON],
        )
        .unwrap();
        assert_eq!(run(&mut logins, &mut conn, 13.0), ["agy"]);
        assert_eq!(off(&conn), ["agy.a", "agy.b", "agy.leaked", "agy.off"]);
        assert!(run(&mut logins, &mut conn, 13.0 + MISSING_EVERY_S - 1.0).is_empty());
        *state.lock().unwrap() = LoginState::Ok;
        assert_eq!(run(&mut logins, &mut conn, 13.0 + MISSING_EVERY_S), ["agy"]);
        assert_eq!(off(&conn), ["agy.leaked", "agy.off"]);
        // The leaked route still says that it needs a login, so agy is asked sooner.
        assert_eq!(
            run(&mut logins, &mut conn, 10.0 + EVERY_S),
            ["agy", "claude"]
        );
        // A worker that finds no login has the next check moved up.
        logins.doubt("claude");
        assert_eq!(
            run(&mut logins, &mut conn, 11.0 + EVERY_S + MISSING_EVERY_S),
            ["agy", "claude"]
        );
    }

    /// The first routes are the person's to choose, so without one a login changes nothing.
    #[test]
    fn without_a_route_no_login_is_asked_for() {
        let mut conn = db();
        conn.execute("DELETE FROM offerings", []).unwrap();
        let mut logins = Logins::new(std::sync::Arc::new(|_: &str| LoginState::Ok));
        assert!(!logins.step(&mut conn, 10.0).unwrap());
        assert!(!logins.step(&mut conn, 10.0 + EVERY_S).unwrap());
        assert!(logins.running.is_none());
    }

    /// A person logged in and asked while an older check still ran: its answer is out of date.
    #[test]
    fn an_answer_older_than_the_routes_is_asked_for_again() {
        let mut conn = db();
        settle(&mut conn, "claude", LoginState::Missing, false, 2.0).unwrap();
        conn.execute("DELETE FROM offerings WHERE harness = 'agy'", [])
            .unwrap();
        let (sent, answers) = channel();
        let answers = std::sync::Mutex::new(answers);
        let mut logins = Logins::new(std::sync::Arc::new(move |_: &str| {
            answers.lock().unwrap().recv().unwrap()
        }));
        let answered = |logins: &mut Logins, conn: &mut Connection, now: f64| {
            let asked = logins.running.as_ref().unwrap().1;
            while logins.running.as_ref().is_some_and(|r| r.1 == asked) {
                logins.step(conn, now).unwrap();
                std::thread::yield_now();
            }
        };
        logins.step(&mut conn, 10.0).unwrap();
        assert!(settle(&mut conn, "claude", LoginState::Ok, true, 11.0).unwrap());
        sent.send(LoginState::Missing).unwrap();
        answered(&mut logins, &mut conn, 12.0);
        assert!(!off(&conn).contains(&"claude.c".to_owned()));
        sent.send(LoginState::Ok).unwrap();
        answered(&mut logins, &mut conn, 13.0);
        assert!(logins.running.is_none());
    }

    #[test]
    fn checks_that_cannot_tell_are_one_event_until_one_can() {
        let mut conn = db();
        let mut logins = Logins::default();
        let mut hear = |state| {
            logins
                .tell_unclear(&mut conn, "claude", state, 5.0)
                .unwrap()
        };
        hear(LoginState::Unknown);
        hear(LoginState::Unknown);
        hear(LoginState::Ok);
        hear(LoginState::Unknown);
        assert_eq!(told(&conn, "agy_login", "info"), 2);
    }
}
