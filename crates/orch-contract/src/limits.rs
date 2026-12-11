//! `derive_limit_row` (DESIGN.md §27.3, `U44`): one `LimitRow` per account and window, made from
//! the latest `LimitObservation` and the current time. Pure: the caller passes `now`; nothing here
//! reads a clock, a file or the database. The engine (`quota`) and the Mock engine both call it, so
//! the screens never decide exact / lower bound / unknown themselves.

use crate::{LimitObservation, LimitRow, LimitSafety, QuotaKnowledge, QuotaSource};

/// An observation at most this old (seconds) is exact.
pub const EXACT_FOR_S: f64 = 30.0 * 60.0;

/// The account a row is for, from the account settings.
#[derive(Clone, Copy, Debug)]
pub struct LimitAccount<'a> {
    /// Settings name of the account (a group sharing one limit), never a model id.
    pub account: &'a str,
    /// `control.schema.VENDORS` value.
    pub vendor: &'a str,
    /// Source to show when there is no observation at all: `CliDetect.quota_source` (§27.10).
    pub unobserved_source: QuotaSource,
}

/// How much the latest observation still tells at `now` (§27.3 `QuotaKnowledge`).
///
/// - Unknown once the window has reset (`now >= resets_at`), however recent the observation.
/// - Exact when observed at most [`EXACT_FOR_S`] ago (an observation from the future, a clock
///   step back, counts as just observed).
/// - Lower bound when older but before `resets_at`: usage inside a window never goes down.
/// - Unknown when older and there is no `resets_at`.
///
/// A non-finite `now` gives unknown.
#[must_use]
pub fn knowledge_at(obs: &LimitObservation, now: f64) -> QuotaKnowledge {
    if !now.is_finite() {
        return QuotaKnowledge::Unknown;
    }
    if let Some(resets_at) = obs.resets_at
        && now >= resets_at
    {
        return QuotaKnowledge::Unknown;
    }
    if now - obs.observed_at <= EXACT_FOR_S {
        return QuotaKnowledge::Exact;
    }
    if obs.resets_at.is_some() {
        QuotaKnowledge::LowerBound
    } else {
        QuotaKnowledge::Unknown
    }
}

/// The row for one account and window.
///
/// `latest` is the most recent observation of that account and window (the caller picks it;
/// `None` = never observed, which gives the account's single row with `window = None`).
/// `concurrency_cap` is the engine's current cap for an unknown account (careful start + AIMD);
/// it is kept only when the result is unknown.
#[must_use]
pub fn derive_limit_row(
    account: &LimitAccount<'_>,
    latest: Option<&LimitObservation>,
    concurrency_cap: Option<i64>,
    now: f64,
) -> LimitRow {
    let Some(obs) = latest else {
        return LimitRow {
            account: account.account.to_owned(),
            vendor: account.vendor.to_owned(),
            used_pct: None,
            window: None,
            resets_at: None,
            source: account.unobserved_source,
            knowledge: QuotaKnowledge::Unknown,
            observed_at: None,
            concurrency_cap,
        };
    };
    let knowledge = knowledge_at(obs, now);
    let known = knowledge != QuotaKnowledge::Unknown;
    LimitRow {
        account: account.account.to_owned(),
        vendor: account.vendor.to_owned(),
        used_pct: known.then_some(obs.used_frac * 100.0),
        window: Some(obs.window.clone()),
        resets_at: obs.resets_at,
        source: obs.source,
        knowledge,
        observed_at: Some(obs.observed_at),
        concurrency_cap: if known { None } else { concurrency_cap },
    }
}

/// The limit safety a row fixes by itself: `Unknown` for an unknown row (§27.14 `U44`), `None`
/// otherwise, where the engine's spend forecast (§26.13) picks ok, caution or may-spill.
#[must_use]
pub fn safety_from_knowledge(row: &LimitRow) -> Option<LimitSafety> {
    (row.knowledge == QuotaKnowledge::Unknown).then_some(LimitSafety::Unknown)
}

impl LimitSafety {
    /// Whether the auto-start countdown stops: only when spilling over is expected, never just
    /// because usage is unknown (§27.14 `U20`, `U44`).
    #[must_use]
    pub fn pauses_countdown(self) -> bool {
        self == LimitSafety::MaySpillApi
    }
}
