//! `derive_limit_row` (DESIGN.md §27.3, `U44`): the exact / lower bound / unknown boundaries, the
//! row of an account never observed, and `LimitSafety.UNKNOWN` (§27.14).

use orch_contract::limits::{EXACT_FOR_S, knowledge_at, safety_from_knowledge};
use orch_contract::*;

const T0: f64 = 1_000_000.0;
const HOUR: f64 = 3600.0;

fn account() -> LimitAccount<'static> {
    LimitAccount {
        account: "acct-a",
        vendor: "anthropic",
        unobserved_source: QuotaSource::None,
    }
}

fn obs(resets_at: Option<f64>) -> LimitObservation {
    LimitObservation {
        account: "acct-a".into(),
        window: "weekly".into(),
        used_frac: 0.5,
        resets_at,
        observed_at: T0,
        source: QuotaSource::Passive,
    }
}

fn row_at(o: &LimitObservation, now: f64) -> LimitRow {
    derive_limit_row(&account(), Some(o), Some(1), now)
}

#[test]
fn an_account_never_observed_is_one_unknown_row_without_a_window() {
    let row = derive_limit_row(&account(), None, Some(1), T0);
    assert_eq!(
        row,
        LimitRow {
            account: "acct-a".into(),
            vendor: "anthropic".into(),
            used_pct: None,
            window: None,
            resets_at: None,
            source: QuotaSource::None,
            knowledge: QuotaKnowledge::Unknown,
            observed_at: None,
            concurrency_cap: Some(1),
        }
    );
    let probe_only = LimitAccount {
        unobserved_source: QuotaSource::Probe,
        ..account()
    };
    assert_eq!(
        derive_limit_row(&probe_only, None, None, T0).source,
        QuotaSource::Probe
    );
}

#[test]
fn exact_up_to_thirty_minutes_then_lower_bound_until_the_reset() {
    let o = obs(Some(T0 + 5.0 * HOUR));
    for now in [T0, T0 + 60.0, T0 + EXACT_FOR_S] {
        let row = row_at(&o, now);
        assert_eq!(
            row.knowledge,
            QuotaKnowledge::Exact,
            "now = T0 + {}",
            now - T0
        );
        assert_eq!(row.used_pct, Some(50.0));
        assert_eq!(
            row.concurrency_cap, None,
            "the cap is only for unknown rows"
        );
        // An observed row names its account, vendor, window and reset.
        assert_eq!(
            (row.account.as_str(), row.vendor.as_str()),
            ("acct-a", "anthropic")
        );
        assert_eq!(row.window, Some(o.window.clone()));
        assert_eq!(row.resets_at, o.resets_at);
    }
    for now in [
        T0 + EXACT_FOR_S + 0.001,
        T0 + 2.0 * HOUR,
        T0 + 5.0 * HOUR - 0.001,
    ] {
        let row = row_at(&o, now);
        assert_eq!(
            row.knowledge,
            QuotaKnowledge::LowerBound,
            "now = T0 + {}",
            now - T0
        );
        assert_eq!(row.used_pct, Some(50.0), "the floor is the observed value");
        assert_eq!(row.concurrency_cap, None);
    }
    for now in [T0 + 5.0 * HOUR, T0 + 30.0 * HOUR] {
        let row = row_at(&o, now);
        assert_eq!(
            row.knowledge,
            QuotaKnowledge::Unknown,
            "now = T0 + {}",
            now - T0
        );
        assert_eq!(row.used_pct, None);
        assert_eq!(row.concurrency_cap, Some(1));
        assert_eq!(
            row.window.as_deref(),
            Some("weekly"),
            "the window stays named"
        );
        assert_eq!(row.observed_at, Some(T0), "so the screen can say when");
        assert_eq!(row.source, QuotaSource::Passive);
    }
}

#[test]
fn without_a_reset_time_an_old_observation_is_unknown() {
    let o = obs(None);
    assert_eq!(knowledge_at(&o, T0 + EXACT_FOR_S), QuotaKnowledge::Exact);
    assert_eq!(
        knowledge_at(&o, T0 + EXACT_FOR_S + 0.001),
        QuotaKnowledge::Unknown
    );
}

#[test]
fn a_window_that_has_reset_is_unknown_however_recent_the_observation() {
    let o = obs(Some(T0 + 60.0));
    assert_eq!(knowledge_at(&o, T0 + 59.0), QuotaKnowledge::Exact);
    assert_eq!(knowledge_at(&o, T0 + 60.0), QuotaKnowledge::Unknown);
}

#[test]
fn a_clock_behind_the_observation_counts_as_just_observed_and_nan_as_unknown() {
    let o = obs(Some(T0 + HOUR));
    assert_eq!(knowledge_at(&o, T0 - 120.0), QuotaKnowledge::Exact);
    assert_eq!(knowledge_at(&o, f64::NAN), QuotaKnowledge::Unknown);
    assert_eq!(knowledge_at(&o, f64::INFINITY), QuotaKnowledge::Unknown);
}

#[test]
fn only_unknown_rows_fix_the_safety_and_only_spilling_pauses_the_countdown() {
    let o = obs(Some(T0 + 5.0 * HOUR));
    assert_eq!(safety_from_knowledge(&row_at(&o, T0)), None);
    assert_eq!(safety_from_knowledge(&row_at(&o, T0 + HOUR)), None);
    assert_eq!(
        safety_from_knowledge(&row_at(&o, T0 + 6.0 * HOUR)),
        Some(LimitSafety::Unknown)
    );
    let pausing: Vec<_> = LimitSafety::ALL
        .into_iter()
        .filter(|s| s.pauses_countdown())
        .collect();
    assert_eq!(pausing, [LimitSafety::MaySpillApi]);
}

#[test]
fn derived_rows_encode() {
    let o = obs(Some(T0 + HOUR));
    for now in [T0, T0 + 2000.0, T0 + 2.0 * HOUR] {
        let row = row_at(&o, now);
        let back: LimitRow = serde_json::from_str(&serde_json::to_string(&row).unwrap()).unwrap();
        assert_eq!(back, row);
    }
}

/// The row of an observation that tells nothing: unknown, no usage, the cap kept, encodable.
fn assert_unknown_and_encodable(row: &LimitRow, what: &str) {
    assert_eq!(row.knowledge, QuotaKnowledge::Unknown, "{what}");
    assert_eq!(row.used_pct, None, "{what}");
    assert_eq!(row.concurrency_cap, Some(1), "{what}");
    let text = serde_json::to_string(row).unwrap_or_else(|e| panic!("{what}: {e}"));
    let back: LimitRow = serde_json::from_str(&text).unwrap();
    assert_eq!(&back, row, "{what}");
}

#[test]
fn a_usage_whose_percentage_overflows_is_unknown_and_the_row_still_encodes() {
    // f64::MAX / 10 is a finite JSON number, and * 100 overflows to infinity.
    let mut o = obs(Some(T0 + HOUR));
    o.used_frac = f64::MAX / 10.0;
    let o: LimitObservation = serde_json::from_str(&serde_json::to_string(&o).unwrap()).unwrap();
    assert_eq!(knowledge_at(&o, T0 + 1.0), QuotaKnowledge::Unknown);
    let row = row_at(&o, T0 + 1.0);
    assert_unknown_and_encodable(&row, "used_frac = f64::MAX / 10");
    assert_eq!(row.window.as_deref(), Some("weekly"));
}

#[test]
fn a_time_or_usage_that_is_not_finite_or_a_negative_usage_tells_nothing() {
    type Spoil = fn(&mut LimitObservation);
    let cases: [(&str, Spoil); 8] = [
        ("observed_at = +inf", |o| o.observed_at = f64::INFINITY),
        ("observed_at = -inf", |o| o.observed_at = f64::NEG_INFINITY),
        ("observed_at = NaN", |o| o.observed_at = f64::NAN),
        ("resets_at = NaN", |o| o.resets_at = Some(f64::NAN)),
        ("resets_at = +inf", |o| o.resets_at = Some(f64::INFINITY)),
        ("used_frac = NaN", |o| o.used_frac = f64::NAN),
        ("used_frac = +inf", |o| o.used_frac = f64::INFINITY),
        ("used_frac = -0.5", |o| o.used_frac = -0.5),
    ];
    for (what, spoil) in cases {
        for (now, age) in [(T0 + 1.0, "fresh"), (T0 + 2.0 * HOUR, "old")] {
            let mut o = obs(Some(T0 + 5.0 * HOUR));
            spoil(&mut o);
            let what = format!("{what}, {age}");
            assert_eq!(knowledge_at(&o, now), QuotaKnowledge::Unknown, "{what}");
            let row = row_at(&o, now);
            assert_unknown_and_encodable(&row, &what);
            assert_eq!(row.window.as_deref(), Some("weekly"), "{what}");
            assert!(row.resets_at.is_none_or(f64::is_finite), "{what}");
            assert!(row.observed_at.is_none_or(f64::is_finite), "{what}");
        }
    }
}

#[test]
fn an_observation_of_another_account_counts_as_none() {
    let mut o = obs(Some(T0 + HOUR));
    o.account = "acct-other".into();
    for now in [T0 + 1.0, T0 + 2.0 * HOUR] {
        assert_eq!(
            row_at(&o, now),
            derive_limit_row(&account(), None, Some(1), now),
            "acct-a's row must not carry acct-other's usage"
        );
    }
}
