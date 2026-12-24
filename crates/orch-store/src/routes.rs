//! Durable routing decisions for the synchronous manager (§4.4, §5).
//! A route list passed to a single engine need not contain the entire applied
//! config. Recording a refusal must never remove unrelated offerings.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

use crate::{Connection, StoreError, Transaction, read, write};

/// Cards in a row that failed at a route for the same cause and switch it off (§4.4, §5).
const BREAKER_CARDS: usize = 3;
/// How long the route then rests before it is tried again.
const BREAKER_REST_S: f64 = 1800.0;
/// `kv` keys of the infra breakers. The value names the cards of the streak and, once the
/// route is off, until when.
const BREAKER: &str = "infra_breaker:";
/// `kv` keys of the cards in a row whose content the provider of an offering refused.
const REFUSED: &str = "content_refused:";
/// `kv` key of the last [`forget_resets`]: the windows seen before it have had their turn.
const RESETS_SEEN: &str = "limit_resets:seen";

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

/// The offerings that are disabled for exactly `reason`.
///
/// # Errors
/// A database failure.
pub fn off_for(conn: &Connection, reason: &str) -> Result<Vec<String>, StoreError> {
    let mut stmt =
        conn.prepare("SELECT id FROM offerings WHERE disabled=1 AND disabled_reason=?1")?;
    let ids = stmt.query_map([reason], |r| r.get(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

/// `kv` key of the models a limit window covers, with the reset they belong to.
fn models_key(owner: &str, window: &str) -> String {
    format!("limit_models:{owner}:{window}")
}

/// Record a used-up limit of `owner` and keep the later reset. The empty window is the whole
/// account's (§4.4).
///
/// # Errors
/// A database failure.
pub fn exhaust(
    tx: &Transaction<'_>,
    owner: &str,
    window: &str,
    until: f64,
    now: f64,
) -> Result<f64, StoreError> {
    Ok(tx.query_row(
        "INSERT INTO limit_state(limit_owner,window_name,exhausted_until,updated_at) VALUES (?,?,?,?) \
         ON CONFLICT(limit_owner,window_name) DO UPDATE SET \
         exhausted_until=MAX(COALESCE(exhausted_until,excluded.exhausted_until),excluded.exhausted_until), \
         updated_at=excluded.updated_at RETURNING exhausted_until",
        params![owner, window, until, now],
        |r| r.get(0),
    )?)
}

/// As [`exhaust`], for a window that covers only `models`: the account's other models go on.
/// Models seen on the window before stay on it until its reset.
///
/// # Errors
/// A database failure.
pub fn exhaust_models(
    tx: &Transaction<'_>,
    owner: &str,
    window: &str,
    mut models: BTreeSet<String>,
    until: f64,
    now: f64,
) -> Result<f64, StoreError> {
    let key = models_key(owner, window);
    if let Some(saved) = read::kv_get(tx, &key)?
        && saved["until"].as_f64().is_some_and(|t| t > now)
        && let Some(seen) = saved["models"].as_array()
    {
        models.extend(seen.iter().filter_map(|m| m.as_str()).map(str::to_owned));
    }
    // A whole second, so that the time in the JSON is the one in the table.
    let until = exhaust(tx, owner, window, until.ceil(), now)?;
    write::kv_set(tx, &key, &json!({"until": until, "models": models}), now)?;
    Ok(until)
}

const GUESSED: &str = "limit_guessed:";

/// Note that the reset `until` of a used-up limit is a guess, as the CLI named none. The note
/// says nothing of another reset that takes its place.
///
/// # Errors
/// A database failure.
pub fn note_guess(
    tx: &Transaction<'_>,
    owner: &str,
    window: &str,
    until: f64,
    now: f64,
) -> Result<(), StoreError> {
    write::kv_set(
        tx,
        &format!("{GUESSED}{owner}:{window}"),
        &json!(until),
        now,
    )
}

/// Whether the reset of a used-up limit at `at` is one of [`note_guess`].
///
/// # Errors
/// A database failure.
pub fn guessed(conn: &Connection, at: f64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM limit_state JOIN kv \
         ON key = ?1 || limit_owner || ':' || window_name \
         WHERE exhausted_until = ?2 AND json_extract(value, '$') = ?2)",
        params![GUESSED, at],
        |r| r.get(0),
    )?)
}

const CREDITS: &str = "limit_credits:";

/// Note that `owner` goes on with bought credits past its used-up plan (§12), or, with
/// `false`, that it was refused all the same. The note lasts as long as the limit.
///
/// # Errors
/// A database failure.
pub fn note_credits(
    tx: &Transaction<'_>,
    owner: &str,
    on: bool,
    now: f64,
) -> Result<(), StoreError> {
    let key = format!("{CREDITS}{owner}");
    if !on {
        tx.execute("DELETE FROM kv WHERE key = ?1", [key])?;
        return Ok(());
    }
    let until: Option<f64> = tx.query_row(
        "SELECT MAX(exhausted_until) FROM limit_state WHERE limit_owner = ?1",
        [owner],
        |r| r.get(0),
    )?;
    write::kv_set(tx, &key, &json!({ "until": until }), now)
}

/// When the note of [`note_credits`] on `owner` was made.
///
/// # Errors
/// A database failure.
pub fn credits_since(conn: &Connection, owner: &str) -> Result<Option<f64>, StoreError> {
    let key = format!("{CREDITS}{owner}");
    let since = conn.query_row("SELECT updated_at FROM kv WHERE key = ?1", [key], |r| {
        r.get(0)
    });
    Ok(since.optional()?)
}

/// Whether work on `offering` costs bought credits now (§12).
///
/// # Errors
/// A database failure.
pub fn spends_credits(conn: &Connection, offering: &str, now: f64) -> Result<bool, StoreError> {
    let off = unavailable(conn, now)?;
    if off.credits.is_empty() {
        return Ok(false);
    }
    Ok(conn
        .query_row(
            "SELECT limit_owner, model FROM offerings WHERE id = ?1",
            [offering],
            |r| Ok(off.on_credits(&r.get::<_, String>(0)?, &r.get::<_, String>(1)?)),
        )
        .optional()?
        .unwrap_or(false))
}

/// The earliest reset that has passed and was not yet let go of ([`forget_resets`]): of a
/// used-up limit, or of a window whose use was seen (§17.6).
///
/// # Errors
/// A database failure.
pub fn first_reset(conn: &Connection, now: f64) -> Result<Option<f64>, StoreError> {
    let used_up: Option<f64> = conn.query_row(
        "SELECT MIN(exhausted_until) FROM limit_state WHERE exhausted_until <= ?1",
        [now],
        |r| r.get(0),
    )?;
    if crate::user_version(conn)? < 4 {
        return Ok(used_up);
    }
    let seen = read::kv_get(conn, RESETS_SEEN)?.and_then(|v| v.as_f64());
    let window: Option<f64> = conn.query_row(
        "SELECT MIN(resets_at) FROM quota_observations WHERE resets_at > ?1 AND resets_at <= ?2",
        [seen.unwrap_or(0.0), now],
        |r| r.get(0),
    )?;
    Ok(used_up.into_iter().chain(window).reduce(f64::min))
}

/// Let go of the limits and windows that have reset, once the work they kept waiting has its
/// turn.
///
/// # Errors
/// A database failure.
pub fn forget_resets(tx: &Transaction<'_>, now: f64) -> Result<(), StoreError> {
    tx.execute("DELETE FROM limit_state WHERE exhausted_until <= ?1", [now])?;
    write::kv_set(tx, RESETS_SEEN, &json!(now), now)
}

/// What a breaker covers: every offering of one CLI, route and credential.
fn breaker(harness: &str, route: &str, limit_owner: &str) -> String {
    format!("{BREAKER}{harness}:{route}:{limit_owner}")
}

fn breaker_of(conn: &Connection, offering: &str) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT harness, route, limit_owner FROM offerings WHERE id = ?1",
            [offering],
            |r| {
                Ok(breaker(
                    &r.get::<_, String>(0)?,
                    &r.get::<_, String>(1)?,
                    &r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?)
}

/// Count an infra failure of `card` against the route of `offering` (§5). Returns until when
/// the route rests, if this failure switched it off: the third card in a row, or the first
/// failure after a rest.
///
/// # Errors
/// A database failure.
pub fn infra_failed(
    tx: &Transaction<'_>,
    offering: &str,
    card: &str,
    now: f64,
) -> Result<Option<f64>, StoreError> {
    let Some(key) = breaker_of(tx, offering)? else {
        return Ok(None);
    };
    let saved = read::kv_get(tx, &key)?.unwrap_or_default();
    let until = saved["until"].as_f64();
    if until.is_some_and(|t| t > now) {
        // It was already running when the route went off.
        return Ok(None);
    }
    let cards = with_card(&saved, card);
    let off = (until.is_some() || cards.len() >= BREAKER_CARDS).then_some(now + BREAKER_REST_S);
    write::kv_set(tx, &key, &json!({"cards": cards, "until": off}), now)?;
    Ok(off)
}

fn with_card(saved: &Value, card: &str) -> Vec<Value> {
    let mut cards = saved["cards"].as_array().cloned().unwrap_or_default();
    if !cards.iter().any(|c| c == card) {
        cards.push(card.into());
    }
    cards
}

/// Count a refusal of `card`'s content against `offering` (§4.4). The third card in a row
/// switches the offering off for `reason`, until a person turns it on: true when it did.
///
/// # Errors
/// A database failure.
pub fn content_refused(
    tx: &Transaction<'_>,
    offering: &str,
    card: &str,
    reason: &str,
    now: f64,
) -> Result<bool, StoreError> {
    let key = format!("{REFUSED}{offering}");
    let cards = with_card(&read::kv_get(tx, &key)?.unwrap_or_default(), card);
    if cards.len() < BREAKER_CARDS {
        write::kv_set(tx, &key, &json!({ "cards": cards }), now)?;
        return Ok(false);
    }
    tx.execute("DELETE FROM kv WHERE key = ?1", [key])?;
    let off = tx.execute(
        "UPDATE offerings SET disabled = 1, disabled_reason = ?2, updated_at = ?3 \
         WHERE id = ?1 AND disabled = 0",
        params![offering, reason, now],
    )?;
    Ok(off > 0)
}

/// `offering` did its part of an attempt: its streaks end, and the rest of its route too.
///
/// # Errors
/// A database failure.
pub fn worked(tx: &Transaction<'_>, offering: &str) -> Result<(), StoreError> {
    let breaker = breaker_of(tx, offering)?;
    for key in breaker.into_iter().chain([format!("{REFUSED}{offering}")]) {
        tx.execute("DELETE FROM kv WHERE key = ?1", [key])?;
    }
    Ok(())
}

/// Read both sets once before scheduling. A limit owner can cover many
/// routes, including one the manager has not yet tried.
#[derive(Default)]
pub struct Unavailable {
    pub disabled: BTreeSet<String>,
    pub exhausted: BTreeSet<String>,
    pub models: BTreeMap<String, BTreeSet<String>>,
    /// Accounts that go on with bought credits past their used-up plan.
    pub credits: BTreeSet<String>,
    /// Breakers of the routes that rest after infra failures, and until when.
    resting: BTreeMap<String, f64>,
}

impl Unavailable {
    /// Whether the plan of `owner` has nothing left for `model`.
    #[must_use]
    pub fn used_up(&self, owner: &str, model: &str) -> bool {
        self.exhausted.contains(owner) || self.models.get(owner).is_some_and(|m| m.contains(model))
    }

    /// Whether `model` would run on bought credits of `owner`.
    #[must_use]
    pub fn on_credits(&self, owner: &str, model: &str) -> bool {
        self.credits.contains(owner) && self.used_up(owner, model)
    }

    /// Until when the route rests after infra failures on several cards (§5).
    #[must_use]
    pub fn rests(&self, harness: &str, route: &str, limit_owner: &str) -> Option<f64> {
        if self.resting.is_empty() {
            return None;
        }
        self.resting
            .get(&breaker(harness, route, limit_owner))
            .copied()
    }

    /// When the resting routes are tried again.
    pub fn tries(&self) -> impl Iterator<Item = f64> {
        self.resting.values().copied()
    }

    /// When the first of them is.
    #[must_use]
    pub fn next_try(&self) -> Option<f64> {
        self.tries().reduce(f64::min)
    }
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
            && let Some(saved) = read::kv_get(conn, &models_key(&owner, &window))?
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
    // ';' follows ':' in ASCII, so this is every key with the prefix.
    let mut query = conn.prepare(
        "SELECT key, json_extract(value, '$.until') FROM kv \
         WHERE key >= 'infra_breaker:' AND key < 'infra_breaker;' \
           AND json_extract(value, '$.until') > ?1",
    )?;
    routes.resting = query
        .query_map([now], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut query = conn.prepare(
        "SELECT substr(key, length('limit_credits:') + 1) FROM kv \
         WHERE key >= 'limit_credits:' AND key < 'limit_credits;' \
           AND json_extract(value, '$.until') > ?1",
    )?;
    routes.credits = query
        .query_map([now], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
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
    fn a_window_of_some_models_leaves_the_others_on() -> Result<(), StoreError> {
        let mut db = Connection::open_in_memory()?;
        migrate(&mut db)?;
        let models = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect();
        write(&mut db, |tx| {
            exhaust_models(tx, "pool", "week_a", models(&["a1"]), 29.5, 1.)?;
            assert_eq!(
                exhaust_models(tx, "pool", "week_a", models(&["a2"]), 20., 2.)?,
                30.
            );
            let off = unavailable(tx, 3.)?;
            assert!(off.exhausted.is_empty());
            assert_eq!(off.models["pool"], models(&["a1", "a2"]));
            // A new period starts with the models that reach it.
            exhaust_models(tx, "pool", "week_a", models(&["a2"]), 60., 31.)?;
            assert_eq!(unavailable(tx, 32.)?.models["pool"], models(&["a2"]));
            Ok(())
        })
    }

    #[test]
    fn credits_last_as_long_as_the_limit_they_cover() -> Result<(), StoreError> {
        let mut db = Connection::open_in_memory()?;
        migrate(&mut db)?;
        write(&mut db, |tx| {
            disable(tx, &offering("a", "big", "pool"), "off", 1.)?;
            assert!(!spends_credits(tx, "a", 1.)?);
            exhaust(tx, "pool", "", 40., 1.)?;
            assert!(!spends_credits(tx, "a", 2.)?);
            note_credits(tx, "pool", true, 2.)?;
            assert!(spends_credits(tx, "a", 3.)?);
            assert!(!spends_credits(tx, "a", 40.)?);
            // The account was refused although it had credits.
            note_credits(tx, "pool", false, 4.)?;
            assert!(unavailable(tx, 5.)?.credits.is_empty());
            // One model's window: the others still run on the plan.
            exhaust_models(tx, "other", "week_big", ["big".into()].into(), 40., 5.)?;
            note_credits(tx, "other", true, 5.)?;
            let off = unavailable(tx, 6.)?;
            assert!(off.on_credits("other", "big") && !off.on_credits("other", "small"));
            Ok(())
        })
    }

    fn offering<'a>(id: &'a str, model: &'a str, owner: &'a str) -> Offering<'a> {
        Offering {
            id,
            harness: "fake",
            route: "local",
            model_alias: model,
            model,
            effort: None,
            model_vendor: "vendor",
            limit_owner: owner,
        }
    }

    #[test]
    fn infra_failures_on_three_cards_in_a_row_rest_the_route() -> Result<(), StoreError> {
        let mut db = Connection::open_in_memory()?;
        migrate(&mut db)?;
        let rests = |conn: &Connection, owner: &str, now: f64| {
            unavailable(conn, now).map(|off| off.rests("fake", "local", owner))
        };
        write(&mut db, |tx| {
            for o in [
                offering("one", "a", "pool"),
                offering("two", "b", "pool"),
                offering("other", "a", "else"),
            ] {
                disable(tx, &o, "", 1.)?;
            }
            // Two models of one account share a breaker, and one card counts once.
            assert_eq!(infra_failed(tx, "one", "C1", 1.)?, None);
            assert_eq!(infra_failed(tx, "one", "C1", 2.)?, None);
            assert_eq!(infra_failed(tx, "two", "C2", 3.)?, None);
            assert_eq!(rests(tx, "pool", 3.)?, None);
            assert_eq!(infra_failed(tx, "one", "C3", 4.)?, Some(1804.));
            assert_eq!(rests(tx, "pool", 5.)?, Some(1804.));
            assert_eq!(rests(tx, "else", 5.)?, None);
            assert_eq!(unavailable(tx, 5.)?.next_try(), Some(1804.));
            // An attempt that was already running does not make the rest longer.
            assert_eq!(infra_failed(tx, "one", "C4", 1000.)?, None);
            // Then one more try: a failure rests it at once, and work ends the streak.
            assert_eq!(rests(tx, "pool", 1804.)?, None);
            assert_eq!(infra_failed(tx, "one", "C5", 1810.)?, Some(3610.));
            worked(tx, "two")?;
            assert_eq!(rests(tx, "pool", 1811.)?, None);
            assert_eq!(infra_failed(tx, "one", "C6", 1812.)?, None);
            // A route the config never named has no breaker.
            assert_eq!(infra_failed(tx, "unknown", "C1", 1.)?, None);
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
            assert_eq!(exhaust(tx, "pool", "", 40., 2.)?, 40.);
            assert_eq!(exhaust(tx, "pool", "", 20., 3.)?, 40.);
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
