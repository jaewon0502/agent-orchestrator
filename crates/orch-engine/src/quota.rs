//! Quota observation storage, `LimitRow` projection, human-reserve safety, and `save_order`
//! vendor ranking (DESIGN.md §26.1, §26.13, §27.3, U17, U44).
//!
//! All `LimitRow` derivation delegates to [`orch_contract::limits::derive_limit_row`] so the
//! engine and the Mock engine share identical exact / lower-bound / unknown semantics.

use std::collections::BTreeMap;

use orch_contract::limits::{LimitAccount, derive_limit_row, safety_from_knowledge};
use orch_contract::{LimitObservation, LimitRow, LimitSafety, QuotaKnowledge, QuotaSource};
use orch_store::{Connection, StoreError, v4};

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
/// `account` is known.
#[must_use]
pub fn account_safety(
    rows: &[LimitRow],
    account: &str,
    human_reserve_pct: u8,
    projected_add_pct: f64,
) -> LimitSafety {
    let mut best: Option<LimitSafety> = None;
    for row in rows.iter().filter(|r| r.account == account) {
        let s = forecast_safety(row, human_reserve_pct, projected_add_pct);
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
            account_safety(&rows, "anthropic-pro", 20, 0.0),
            LimitSafety::MaySpillApi
        );
        assert_eq!(
            account_safety(&rows, "google-pro", 20, 0.0),
            LimitSafety::Ok
        );
        assert_eq!(
            account_safety(&rows, "google-pro", 20, 15.0),
            LimitSafety::Caution
        );
        assert_eq!(
            account_safety(&rows, "google-pro", 20, 40.0),
            LimitSafety::MaySpillApi
        );
        assert_eq!(
            account_safety(&rows, "openai-plus", 20, 50.0),
            LimitSafety::Unknown
        );
        assert!(!account_safety(&rows, "openai-plus", 20, 50.0).pauses_countdown());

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
