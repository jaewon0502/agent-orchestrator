//! Quota observation storage, `LimitRow` projection, human-reserve safety, and `save_order`
//! vendor ranking (DESIGN.md §26.1, §26.13, §27.3, U17, U44).
//!
//! All `LimitRow` derivation delegates to [`orch_contract::limits::derive_limit_row`] so the
//! engine and the Mock engine share identical exact / lower-bound / unknown semantics.

use std::collections::BTreeMap;

use orch_contract::limits::{LimitAccount, derive_limit_row, safety_from_knowledge};
use orch_contract::{LimitObservation, LimitRow, LimitSafety, QuotaKnowledge, QuotaSource};
use orch_store::{Connection, StoreError, v4};

/// The names the CLIs give their weekly plan window.
pub(crate) const WEEKLY: [&str; 2] = ["seven_day", "weekly"];
/// Two readings belong to one window when their reset times are this close.
pub(crate) const SAME_RESET_S: f64 = 60.0;

/// Pairs of readings a forecast needs before it says anything (§26.13).
const FORECAST_PAIRS: usize = 3;
/// How far back the work is read that says what one card takes.
const CARD_HISTORY_S: f64 = 30.0 * 86_400.0;

/// Percentage margin below the reserve ceiling that raises [`LimitSafety::Caution`].
pub const CAUTION_MARGIN_PCT: f64 = 10.0;

/// Configured account inputs for deriving [`LimitRow`] entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountSpec {
    pub account: String,
    pub vendor: String,
    pub unobserved_source: QuotaSource,
    pub concurrency_cap: Option<i64>,
}

/// Parse a stored `quota_observations.source` string into a [`QuotaSource`].
#[must_use]
pub fn parse_quota_source(raw: &str) -> Option<QuotaSource> {
    match raw {
        "probe" => Some(QuotaSource::Probe),
        "passive" => Some(QuotaSource::Passive),
        "ledger" => Some(QuotaSource::Ledger),
        "none" => Some(QuotaSource::None),
        _ => None,
    }
}

/// Record one [`LimitObservation`] into schema 4 `quota_observations`, enforcing the 14-day
/// per-window retention rule in [`v4::record_quota_observation`].
///
/// # Errors
/// Returns [`StoreError`] on schema < 4, invalid fields, or SQLite failure.
pub fn record_observation(
    conn: &mut Connection,
    obs: &LimitObservation,
) -> Result<i64, StoreError> {
    if !obs.observed_at.is_finite() {
        return Err(StoreError::Invalid("observed_at must be finite"));
    }
    if obs.resets_at.is_some_and(|t| !t.is_finite()) {
        return Err(StoreError::Invalid("resets_at must be finite"));
    }
    if orch_store::user_version(conn)? < 4 {
        return Err(StoreError::Invalid(
            "quota_observations requires schema version 4",
        ));
    }
    orch_store::write(conn, |tx| {
        v4::record_quota_observation(
            tx,
            &obs.account,
            &obs.window,
            obs.used_frac,
            obs.resets_at,
            obs.observed_at,
            obs.source.as_str(),
        )
    })
}

/// Read the latest valid [`LimitObservation`] per `window_name` for `account` observed at or
/// before `now`, ordered deterministically by `window_name` ascending.
///
/// Returns an empty list on schema 1–3 databases or when `now` is non-finite. Rows with an
/// unrecognized `source` string are skipped for forward compatibility.
///
/// # Errors
/// Returns [`StoreError`] on SQLite failure.
pub fn latest_observations_at(
    conn: &Connection,
    account: &str,
    now: f64,
) -> Result<Vec<LimitObservation>, StoreError> {
    if !now.is_finite() || orch_store::user_version(conn)? < 4 {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT id, account, window_name, used_frac, resets_at, observed_at, source \
         FROM quota_observations \
         WHERE account = ?1 AND observed_at <= ?2 \
         ORDER BY window_name ASC, observed_at ASC, id ASC",
    )?;
    let rows = stmt.query_map((account, now), |row| {
        Ok((
            row.get::<_, String>("account")?,
            row.get::<_, String>("window_name")?,
            row.get::<_, f64>("used_frac")?,
            row.get::<_, Option<f64>>("resets_at")?,
            row.get::<_, f64>("observed_at")?,
            row.get::<_, String>("source")?,
        ))
    })?;
    let mut latest: BTreeMap<String, LimitObservation> = BTreeMap::new();
    for item in rows {
        let (acct, window, used_frac, resets_at, observed_at, source_raw) = item?;
        let Some(source) = parse_quota_source(&source_raw) else {
            continue;
        };
        latest.insert(
            window.clone(),
            LimitObservation {
                account: acct,
                window,
                used_frac,
                resets_at,
                observed_at,
                source,
            },
        );
    }
    Ok(latest.into_values().collect())
}

/// Derive all [`LimitRow`] entries for `accounts` at `now` from `quota_observations`, matching
/// `orch-mock` (`quota_rows`): one row per observed window (ordered by window name), or one
/// unobserved row when an account has no observations at or before `now`.
///
/// # Errors
/// Returns [`StoreError`] on SQLite failure.
pub fn derive_limit_rows(
    conn: &Connection,
    accounts: &[AccountSpec],
    now: f64,
) -> Result<Vec<LimitRow>, StoreError> {
    let mut out = Vec::new();
    for spec in accounts {
        let account = LimitAccount {
            account: &spec.account,
            vendor: &spec.vendor,
            unobserved_source: spec.unobserved_source,
        };
        let obs = latest_observations_at(conn, &spec.account, now)?;
        if obs.is_empty() {
            out.push(derive_limit_row(&account, None, spec.concurrency_cap, now));
        } else {
            for item in &obs {
                out.push(derive_limit_row(
                    &account,
                    Some(item),
                    spec.concurrency_cap,
                    now,
                ));
            }
        }
    }
    Ok(out)
}

/// Compute [`LimitSafety`] for one [`LimitRow`] against `human_reserve_pct` and an optional
/// `projected_add_pct` (additional percentage points expected from a planned run).
///
/// Unknown rows always return [`LimitSafety::Unknown`] (U44: never pauses auto-start).
#[must_use]
pub fn forecast_safety(
    row: &LimitRow,
    human_reserve_pct: u8,
    projected_add_pct: f64,
) -> LimitSafety {
    if let Some(fixed) = safety_from_knowledge(row) {
        return fixed;
    }
    let Some(used_pct) = row.used_pct.filter(|v| v.is_finite() && *v >= 0.0) else {
        return LimitSafety::Unknown;
    };
    let reserve = f64::from(human_reserve_pct.min(100));
    let ceiling = (100.0 - reserve).max(0.0);
    let add = if projected_add_pct.is_finite() && projected_add_pct > 0.0 {
        projected_add_pct
    } else {
        0.0
    };
    let projected = used_pct + add;
    if used_pct >= ceiling || projected > 100.0 {
        LimitSafety::MaySpillApi
    } else if projected >= ceiling || used_pct >= (ceiling - CAUTION_MARGIN_PCT).max(0.0) {
        LimitSafety::Caution
    } else {
        LimitSafety::Ok
    }
}

/// Aggregate [`LimitSafety`] across all rows belonging to `account`: the strictest known
/// verdict (`MaySpillApi > Caution > Ok`), or [`LimitSafety::Unknown`] when no window of
/// `account` is known. `projected_add_pct` goes by the place in `rows`; a row past its end
/// has nothing added.
#[must_use]
pub fn account_safety(
    rows: &[LimitRow],
    projected_add_pct: &[f64],
    account: &str,
    human_reserve_pct: u8,
) -> LimitSafety {
    let mut best: Option<LimitSafety> = None;
    let added = projected_add_pct
        .iter()
        .copied()
        .chain(std::iter::repeat(0.0));
    for (row, add) in rows.iter().zip(added) {
        if row.account != account {
            continue;
        }
        let s = forecast_safety(row, human_reserve_pct, add);
        if s == LimitSafety::Unknown {
            continue;
        }
        best = Some(match best {
            None => s,
            Some(prev) => stricter_safety(prev, s),
        });
    }
    best.unwrap_or(LimitSafety::Unknown)
}

/// How many percentage points each window of `rows` is expected to rise if its account did
/// `cards` more cards alone (§26.13). It stays 0 where the records do not say, and for a window
/// shorter than a week: work that fills one waits for its reset.
///
/// # Errors
/// Returns [`StoreError`] on SQLite failure.
pub fn expected_rise(
    conn: &Connection,
    rows: &[LimitRow],
    cards: usize,
    now: f64,
) -> Result<Vec<f64>, StoreError> {
    let history = orch_store::slop::report(conn, Some(now - CARD_HISTORY_S))?;
    if history.merged_cards == 0 {
        return Ok(Vec::new());
    }
    #[allow(clippy::cast_precision_loss)]
    let ahead = (history.merged_card_spend.tokens + history.judge.tokens) as f64
        / history.merged_cards as f64
        * cards as f64;
    rows.iter()
        .map(|row| match row.window.as_deref() {
            Some(window) if WEEKLY.contains(&window) => {
                Ok(rise_per_token(conn, &row.account, window)?.map_or(0.0, |rise| rise * ahead))
            }
            _ => Ok(0.0),
        })
        .collect()
}

/// The percentage points a window rises for each token orch spends on the account: the median
/// over the pairs of readings since its last reset between which it rose, `None` with too few
/// of them. Readings that say the same are one: a CLI rounds what it tells.
fn rise_per_token(
    conn: &Connection,
    account: &str,
    window: &str,
) -> Result<Option<f64>, StoreError> {
    let read = v4::list_quota_observations(conn, account, window)?;
    let mut spent = conn.prepare(
        "SELECT COALESCE(SUM(l.tokens_in + l.tokens_out + l.cache_write_tokens), 0) \
         FROM ledger l JOIN offerings o ON o.id = l.offering_id \
         WHERE o.limit_owner = ?1 AND l.ts > ?2 AND l.ts <= ?3 AND l.paid IS NOT 1",
    )?;
    let mut rises = Vec::new();
    let mut from: Option<&v4::QuotaObservationRow> = None;
    for seen in &read {
        let one_window = |a: &v4::QuotaObservationRow| match (a.resets_at, seen.resets_at) {
            (Some(a), Some(b)) => (a - b).abs() < SAME_RESET_S,
            (a, b) => a == b,
        };
        if !from.is_some_and(one_window) {
            rises.clear();
            from = None;
        }
        let Some(first) = from.filter(|a| a.used_frac <= seen.used_frac) else {
            from = Some(seen);
            continue;
        };
        if seen.used_frac > first.used_frac {
            let tokens: f64 =
                spent.query_row((account, first.observed_at, seen.observed_at), |r| r.get(0))?;
            if tokens > 0.0 {
                rises.push((seen.used_frac - first.used_frac) * 100.0 / tokens);
            }
            from = Some(seen);
        }
    }
    if rises.len() < FORECAST_PAIRS {
        return Ok(None);
    }
    rises.sort_by(f64::total_cmp);
    let mid = rises.len() / 2;
    Ok(Some(if rises.len() % 2 == 1 {
        rises[mid]
    } else {
        f64::midpoint(rises[mid - 1], rises[mid])
    }))
}

fn stricter_safety(a: LimitSafety, b: LimitSafety) -> LimitSafety {
    let rank = |s: LimitSafety| match s {
        LimitSafety::MaySpillApi => 3,
        LimitSafety::Caution => 2,
        LimitSafety::Ok => 1,
        _ => 0,
    };
    if rank(b) > rank(a) { b } else { a }
}

/// Whether automatic dispatch may spend from `account` without encroaching on
/// `human_reserve_pct` (§26.1, U44).
///
/// Known windows at or above `100 - human_reserve_pct` block auto-dispatch; unknown windows
/// do not hard-block dispatch (they are governed by `concurrency_cap` instead).
#[must_use]
pub fn allows_auto_dispatch(rows: &[LimitRow], account: &str, human_reserve_pct: u8) -> bool {
    let ceiling = (100.0 - f64::from(human_reserve_pct.min(100))).max(0.0);
    for row in rows.iter().filter(|r| r.account == account) {
        if row.knowledge == QuotaKnowledge::Unknown {
            continue;
        }
        if row
            .used_pct
            .is_some_and(|pct| pct.is_finite() && pct >= ceiling)
        {
            return false;
        }
    }
    true
}

/// Rank candidate accounts according to `[quota] save_order` (U17: vendors later in
/// `save_order` are spent later; vendors absent from `save_order` follow in their original
/// relative order).
#[must_use]
pub fn order_accounts_for_save<'a>(
    candidates: &[&'a AccountSpec],
    save_order: &[String],
) -> Vec<&'a AccountSpec> {
    let mut indexed: Vec<(usize, usize, &'a AccountSpec)> = candidates
        .iter()
        .enumerate()
        .map(|(orig, &spec)| {
            let rank = save_order
                .iter()
                .position(|v| v == &spec.vendor)
                .unwrap_or(usize::MAX);
            (rank, orig, spec)
        })
        .collect();
    indexed.sort_by_key(|&(rank, orig, _)| (rank, orig));
    indexed.into_iter().map(|(_, _, spec)| spec).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    fn v4_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        (dir, conn)
    }

    #[test]
    fn matches_home_quota_levels_mock_scenario_across_time() {
        let raw = include_str!("../../orch-mock/scenarios/home_quota_levels.json");
        let doc: Value = serde_json::from_str(raw).unwrap();
        let start_at = doc["snapshot"]["at"].as_f64().unwrap();
        let (_dir, mut conn) = v4_db();

        let mut accounts = Vec::new();
        for q in doc["quota"].as_array().unwrap() {
            accounts.push(AccountSpec {
                account: q["account"].as_str().unwrap().to_owned(),
                vendor: q["vendor"].as_str().unwrap().to_owned(),
                unobserved_source: serde_json::from_value(q["unobserved_source"].clone()).unwrap(),
                concurrency_cap: q["concurrency_cap"].as_i64(),
            });
            for obs_val in q["observations"].as_array().unwrap() {
                let obs: LimitObservation = serde_json::from_value(obs_val.clone()).unwrap();
                record_observation(&mut conn, &obs).unwrap();
            }
        }

        // At start_at: acct-a is Exact (42%), acct-b is LowerBound (70%), acct-c is Unknown (cap 1).
        let rows = derive_limit_rows(&conn, &accounts, start_at).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(
            (
                rows[0].account.as_str(),
                rows[0].knowledge,
                rows[0].used_pct,
                rows[0].concurrency_cap
            ),
            ("acct-a", QuotaKnowledge::Exact, Some(42.0), None)
        );
        assert_eq!(
            (
                rows[1].account.as_str(),
                rows[1].knowledge,
                rows[1].used_pct,
                rows[1].concurrency_cap
            ),
            ("acct-b", QuotaKnowledge::LowerBound, Some(70.0), None)
        );
        assert_eq!(
            (
                rows[2].account.as_str(),
                rows[2].knowledge,
                rows[2].used_pct,
                rows[2].concurrency_cap
            ),
            ("acct-c", QuotaKnowledge::Unknown, None, Some(1))
        );

        // After +1501s (matches home_quota_levels script): acct-a ages to LowerBound.
        let later = derive_limit_rows(&conn, &accounts, start_at + 1501.0).unwrap();
        assert_eq!(later[0].knowledge, QuotaKnowledge::LowerBound);
        assert_eq!(later[0].used_pct, Some(42.0));
        assert_eq!(later[1].knowledge, QuotaKnowledge::LowerBound);

        // Past acct-b's resets_at (1765403600.0): acct-b becomes Unknown.
        let after_reset = derive_limit_rows(&conn, &accounts, 1_765_403_600.0).unwrap();
        assert_eq!(after_reset[1].knowledge, QuotaKnowledge::Unknown);
        assert_eq!(after_reset[1].used_pct, None);
    }

    /// §26.13 wants the pairs from one window: a limit can change from one week to the next.
    #[test]
    fn pairs_of_different_weeks_do_not_add_up_to_a_forecast() {
        let (_dir, mut conn) = v4_db();
        conn.execute(
            "INSERT INTO offerings(id, harness, route, model_alias, model, model_vendor,
                                   limit_owner, updated_at)
             VALUES ('o1', 'claude', 'claude_plan', 'a', 'm', 'anthropic', 'anthropic:me', 1)",
            [],
        )
        .unwrap();
        let mut pair = |at: f64, from: f64, resets_at: f64| {
            for (at, used_frac) in [(at, from), (at + 100.0, from + 0.1)] {
                record_observation(
                    &mut conn,
                    &LimitObservation {
                        account: "anthropic:me".into(),
                        window: "seven_day".into(),
                        used_frac,
                        resets_at: Some(resets_at),
                        observed_at: at,
                        source: QuotaSource::Passive,
                    },
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO ledger(ts, offering_id, tokens_in, tokens_out, role_tag)
                 VALUES (?1, 'o1', 1000, 0, 'build')",
                [at + 50.0],
            )
            .unwrap();
            rise_per_token(&conn, "anthropic:me", "seven_day").unwrap()
        };
        for week in [1.0, 2.0, 3.0] {
            assert_eq!(
                pair(week * 100_000.0, 0.1, week * 100_000.0 + 90_000.0),
                None
            );
        }
        assert_eq!(pair(301_000.0, 0.3, 390_000.0), None);
        assert!(pair(302_000.0, 0.5, 390_000.0).is_some());
    }

    /// Four cards took 250,000 tokens each, and the weekly window rose 10 points for a million.
    #[test]
    fn a_plan_is_expected_to_take_what_the_cards_before_it_took() {
        let (_dir, mut conn) = v4_db();
        let now = 2_000_000.0;
        conn.execute_batch(
            "INSERT INTO repos(id, source_path, canonical_path, default_branch, created_at)
                 VALUES ('R1', 'src', 'r.git', 'main', 1);
             INSERT INTO goals(id, repo_id, prompt, state, allowed_effects, created_at, updated_at)
                 VALUES ('G1', 'R1', 'goal', 'active', '[]', 1, 1);
             INSERT INTO lineages(id, repo_id, owns_paths, test_ids, created_at, updated_at)
                 VALUES ('L1', 'R1', '[]', '[]', 1, 1);
             INSERT INTO offerings(id, harness, route, model_alias, model, model_vendor,
                                   limit_owner, updated_at)
                 VALUES ('o1', 'claude', 'claude_plan', 'a', 'm', 'anthropic', 'anthropic:me', 1),
                        ('o2', 'agy', 'google_plan', 'b', 'n', 'google', 'google:me', 1);",
        )
        .unwrap();
        let read = |conn: &mut Connection, at: f64, used_frac: f64, resets_at: f64| {
            let account = "anthropic:me".to_owned();
            for window in ["seven_day", "five_hour"] {
                record_observation(
                    conn,
                    &LimitObservation {
                        account: account.clone(),
                        window: window.into(),
                        used_frac,
                        resets_at: Some(resets_at),
                        observed_at: at,
                        source: QuotaSource::Passive,
                    },
                )
                .unwrap();
            }
        };
        let work = |conn: &Connection, card: &str, at: f64| {
            conn.execute_batch(&format!(
                "INSERT INTO cards(id, goal_id, repo_id, lineage_id, slug, kind, spec, state,
                                   created_at, updated_at)
                     VALUES ('{card}', 'G1', 'R1', 'L1', '{card}', 'build', '{{}}', 'merged', 1, 1);
                 INSERT INTO attempts(id, card_id, lineage_id, role, offering_id, host_id, base_sha,
                                      start_tree, started_at, ended_at, outcome, tokens_in,
                                      tokens_out)
                     VALUES ('A{card}', '{card}', 'L1', 'build', 'o1', 'h', 'b', 't', {at}, {at},
                             'succeeded', 200000, 50000);
                 INSERT INTO ledger(ts, attempt_id, offering_id, tokens_in, tokens_out, role_tag)
                     VALUES ({at}, 'A{card}', 'o1', 200000, 50000, 'build'),
                            ({at}, NULL, 'o2', 9000000, 0, 'plan');"
            ))
            .unwrap();
        };
        let accounts = [AccountSpec {
            account: "anthropic:me".into(),
            vendor: "anthropic".into(),
            unobserved_source: QuotaSource::Passive,
            concurrency_cap: None,
        }];
        let rise = |conn: &Connection, cards: usize| {
            let rows = derive_limit_rows(conn, &accounts, now).unwrap();
            let rise = expected_rise(conn, &rows, cards, now).unwrap();
            let of = |window: &str| {
                let at = rows
                    .iter()
                    .position(|r| r.window.as_deref() == Some(window));
                at.and_then(|at| rise.get(at)).map(|r| r.round())
            };
            (of("seven_day"), of("five_hour"))
        };
        // The week before ended at 90 %. Its reset is no fall in use.
        read(&mut conn, now - 9_000.0, 0.90, now - 8_000.0);
        let reset = now + 86_400.0;
        read(&mut conn, now - 7_000.0, 0.10, reset);
        work(&conn, "C1", now - 6_500.0);
        read(&mut conn, now - 6_400.0, 0.10, reset);
        read(&mut conn, now - 6_000.0, 0.125, reset);
        work(&conn, "C2", now - 5_500.0);
        read(&mut conn, now - 5_000.0, 0.15, reset);
        assert_eq!(
            rise(&conn, 8),
            (Some(0.0), Some(0.0)),
            "two pairs say nothing"
        );

        // The person used the account too: one pair that is far off moves no median.
        work(&conn, "C3", now - 4_500.0);
        read(&mut conn, now - 4_000.0, 0.45, reset);
        work(&conn, "C4", now - 3_500.0);
        read(&mut conn, now - 100.0, 0.475, reset);
        assert_eq!(rise(&conn, 8), (Some(20.0), Some(0.0)));

        let rows = derive_limit_rows(&conn, &accounts, now).unwrap();
        let safety = |cards: usize| {
            let rise = expected_rise(&conn, &rows, cards, now).unwrap();
            account_safety(&rows, &rise, "anthropic:me", 20)
        };
        assert_eq!(safety(4), LimitSafety::Ok);
        assert_eq!(safety(14), LimitSafety::Caution);
        assert_eq!(safety(24), LimitSafety::MaySpillApi);
    }

    #[test]
    fn safety_human_reserve_and_u17_save_order_hold() {
        let (_dir, mut conn) = v4_db();
        let now = 1_765_400_000.0;
        let accounts = vec![
            AccountSpec {
                account: "anthropic-pro".into(),
                vendor: "anthropic".into(),
                unobserved_source: QuotaSource::Passive,
                concurrency_cap: None,
            },
            AccountSpec {
                account: "google-pro".into(),
                vendor: "google".into(),
                unobserved_source: QuotaSource::Probe,
                concurrency_cap: None,
            },
            AccountSpec {
                account: "openai-plus".into(),
                vendor: "openai".into(),
                unobserved_source: QuotaSource::None,
                concurrency_cap: Some(1),
            },
        ];
        // Two windows on anthropic-pro: 5h at 82% (above 80% ceiling for 20% reserve), weekly at 40%.
        record_observation(
            &mut conn,
            &LimitObservation {
                account: "anthropic-pro".into(),
                window: "5h".into(),
                used_frac: 0.82,
                resets_at: Some(now + 3600.0),
                observed_at: now - 60.0,
                source: QuotaSource::Passive,
            },
        )
        .unwrap();
        record_observation(
            &mut conn,
            &LimitObservation {
                account: "anthropic-pro".into(),
                window: "weekly".into(),
                used_frac: 0.40,
                resets_at: Some(now + 86_400.0),
                observed_at: now - 60.0,
                source: QuotaSource::Passive,
            },
        )
        .unwrap();
        // google-pro at 65% (Ok with +0%, Caution with +15%, MaySpillApi with +40%).
        record_observation(
            &mut conn,
            &LimitObservation {
                account: "google-pro".into(),
                window: "5h".into(),
                used_frac: 0.65,
                resets_at: Some(now + 3600.0),
                observed_at: now - 60.0,
                source: QuotaSource::Probe,
            },
        )
        .unwrap();

        let rows = derive_limit_rows(&conn, &accounts, now).unwrap();
        // anthropic-pro has 2 windows, google-pro 1, openai-plus 1 (unobserved).
        assert_eq!(rows.len(), 4);

        // Human reserve 20% -> 80% ceiling.
        assert!(!allows_auto_dispatch(&rows, "anthropic-pro", 20));
        assert!(allows_auto_dispatch(&rows, "google-pro", 20));
        assert!(allows_auto_dispatch(&rows, "openai-plus", 20)); // Unknown does not hard-block.

        assert_eq!(
            account_safety(&rows, &[], "anthropic-pro", 20),
            LimitSafety::MaySpillApi
        );
        assert_eq!(
            account_safety(&rows, &[], "google-pro", 20),
            LimitSafety::Ok
        );
        assert_eq!(
            account_safety(&rows, &[15.0; 4], "google-pro", 20),
            LimitSafety::Caution
        );
        assert_eq!(
            account_safety(&rows, &[40.0; 4], "google-pro", 20),
            LimitSafety::MaySpillApi
        );
        assert_eq!(
            account_safety(&rows, &[50.0; 4], "openai-plus", 20),
            LimitSafety::Unknown
        );
        assert!(!account_safety(&rows, &[50.0; 4], "openai-plus", 20).pauses_countdown());

        // U17 save_order: earlier entries spent first, later entries saved for last.
        let refs: Vec<&AccountSpec> = accounts.iter().collect();
        let ordered = order_accounts_for_save(&refs, &["google".into(), "anthropic".into()]);
        let vendors: Vec<&str> = ordered.iter().map(|a| a.vendor.as_str()).collect();
        assert_eq!(vendors, vec!["google", "anthropic", "openai"]);
    }

    #[test]
    fn schema_3_database_derives_unobserved_rows_and_refuses_writes() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(dir.path().join("v3.db")).unwrap();
        orch_store::migrate_to(&mut conn, 3).unwrap();
        let spec = AccountSpec {
            account: "acct".into(),
            vendor: "anthropic".into(),
            unobserved_source: QuotaSource::Passive,
            concurrency_cap: Some(2),
        };
        let rows = derive_limit_rows(&conn, &[spec], 1000.0).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].knowledge, QuotaKnowledge::Unknown);
        assert_eq!(rows[0].concurrency_cap, Some(2));
        assert!(
            record_observation(
                &mut conn,
                &LimitObservation {
                    account: "acct".into(),
                    window: "5h".into(),
                    used_frac: 0.5,
                    resets_at: None,
                    observed_at: 1000.0,
                    source: QuotaSource::Passive,
                }
            )
            .is_err()
        );
    }

    #[test]
    fn non_finite_timestamps_are_rejected_without_disturbing_existing_observations_or_dispatch_guard()
     {
        let (_dir, mut conn) = v4_db();
        let spec = AccountSpec {
            account: "acct-a".into(),
            vendor: "anthropic".into(),
            unobserved_source: QuotaSource::Passive,
            concurrency_cap: None,
        };
        record_observation(
            &mut conn,
            &LimitObservation {
                account: "acct-a".into(),
                window: "weekly".into(),
                used_frac: 0.95,
                resets_at: Some(3000.0),
                observed_at: 1000.0,
                source: QuotaSource::Passive,
            },
        )
        .unwrap();

        let before = derive_limit_rows(&conn, std::slice::from_ref(&spec), 1001.0).unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].used_pct, Some(95.0));
        assert!(!allows_auto_dispatch(&before, "acct-a", 20));

        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let err = record_observation(
                &mut conn,
                &LimitObservation {
                    account: "acct-a".into(),
                    window: "weekly".into(),
                    used_frac: 0.1,
                    resets_at: Some(3000.0),
                    observed_at: bad,
                    source: QuotaSource::Passive,
                },
            )
            .unwrap_err();
            assert!(matches!(err, StoreError::Invalid(_)), "{err:?}");

            let err = record_observation(
                &mut conn,
                &LimitObservation {
                    account: "acct-a".into(),
                    window: "weekly".into(),
                    used_frac: 0.1,
                    resets_at: Some(bad),
                    observed_at: 1002.0,
                    source: QuotaSource::Passive,
                },
            )
            .unwrap_err();
            assert!(matches!(err, StoreError::Invalid(_)), "{err:?}");

            // Direct store calls also reject non-finite timestamps before retention runs.
            let store_err = orch_store::write(&mut conn, |tx| {
                v4::record_quota_observation(
                    tx,
                    "acct-a",
                    "weekly",
                    0.1,
                    Some(3000.0),
                    bad,
                    "passive",
                )
            })
            .unwrap_err();
            assert!(matches!(store_err, StoreError::Invalid(_)), "{store_err:?}");

            let store_err = orch_store::write(&mut conn, |tx| {
                v4::record_quota_observation(
                    tx,
                    "acct-a",
                    "weekly",
                    0.1,
                    Some(bad),
                    1002.0,
                    "passive",
                )
            })
            .unwrap_err();
            assert!(matches!(store_err, StoreError::Invalid(_)), "{store_err:?}");
        }

        // Original 95% observation and 20% human-reserve auto-dispatch block remain intact.
        let after = derive_limit_rows(&conn, &[spec], 1001.0).unwrap();
        assert_eq!(after, before);
        assert_eq!(after[0].knowledge, QuotaKnowledge::Exact);
        assert_eq!(after[0].used_pct, Some(95.0));
        assert!(!allows_auto_dispatch(&after, "acct-a", 20));
    }
}
