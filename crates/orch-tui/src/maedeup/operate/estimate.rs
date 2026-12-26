//! How long something takes and what is left of the limits (DESIGN.md §25.2, §25.4, §26.13).
//! Only what the engine measured is shown as a time. The rest is named as not known.
use super::T;
use crate::maedeup::{
    facts::{account, window},
    mapping::{left, minutes, notice},
    theme::{GOLD, TEXT},
};
use orch_contract::{
    EstimateTier, EtaEstimate, LimitRow, LimitSafety, Locale, PlanPreview, QuotaKnowledge,
};
use ratatui::style::Color;

/// A size and, once there is a record on this computer, a range of time.
pub(super) fn duration(l: Locale, eta: &EtaEstimate) -> String {
    let tier = eta.tier.and_then(|tier| match tier {
        EstimateTier::Short => Some(T::TierShort.text(l)),
        EstimateTier::Medium => Some(T::TierMedium.text(l)),
        EstimateTier::Long => Some(T::TierLong.text(l)),
        _ => None,
    });
    let time = minutes(eta).map_or_else(
        || T::FirstTime.text(l).to_owned(),
        |m| format!("{m} {}", T::Mins.text(l)),
    );
    let late = eta.overrun_reason.as_ref().map(|why| notice(l, why));
    let parts = tier.map(str::to_owned).into_iter().chain([time]);
    parts.chain(late).collect::<Vec<_>>().join(" · ")
}

/// What is left of a step that takes this long and began `passed` seconds ago.
pub(super) fn rest(l: Locale, eta: &EtaEstimate, passed: f64) -> Option<String> {
    let passed = passed.max(0.0) as u64;
    if (eta.max_s.or(eta.min_s)).is_some_and(|most| most <= passed) {
        let why = eta.overrun_reason.as_ref();
        return Some(why.map_or_else(|| T::Overdue.text(l).into(), |why| notice(l, why)));
    }
    let less = |s: Option<u64>| s.map(|s| s.saturating_sub(passed));
    left(
        l,
        &EtaEstimate {
            min_s: less(eta.min_s),
            max_s: less(eta.max_s),
            ..eta.clone()
        },
    )
}

fn safety(l: Locale, safety: LimitSafety) -> (&'static str, Color) {
    match safety {
        LimitSafety::Ok => (T::LimitOk.text(l), TEXT),
        LimitSafety::Caution => (T::LimitCaution.text(l), GOLD),
        LimitSafety::MaySpillApi => (T::LimitSpill.text(l), GOLD),
        _ => (T::SafetyUnknown.text(l), GOLD),
    }
}

/// What is used of every account and window.
pub(super) fn limits(l: Locale, rows: &[LimitRow]) -> String {
    let used = rows.iter().map(|row| {
        let name = match &row.window {
            Some(name) => format!("{} {}", account(rows, row), window(l, name)),
            None => account(rows, row),
        };
        match (row.knowledge, row.used_pct) {
            (QuotaKnowledge::Exact, Some(used)) => format!("{name} {used:.0}%"),
            (QuotaKnowledge::LowerBound, Some(used)) => format!("{name} ≥{used:.0}%"),
            _ => format!("{name} {}", T::UsageUnknown.text(l)),
        }
    });
    let used = used.collect::<Vec<_>>().join(" · ");
    if used.is_empty() {
        T::UsageUnknown.text(l).to_owned()
    } else {
        used
    }
}

/// The head of the plan: the first demo, the whole and the limits.
pub(super) fn plan(l: Locale, plan: &PlanPreview, rows: &[LimitRow]) -> [(T, String, Color); 3] {
    let (verdict, color) = safety(l, plan.limit_safety);
    let limits = format!("{verdict} · {}", limits(l, rows));
    [
        (T::ToDemo, duration(l, &plan.m1_eta), TEXT),
        (T::ToDone, duration(l, &plan.total_eta), TEXT),
        (T::LimitLine, limits, color),
    ]
}

pub(super) fn clock(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    match s / 3600 {
        0 => format!("{}:{:02}", s / 60, s % 60),
        h => format!("{h}:{:02}:{:02}", s / 60 % 60, s % 60),
    }
}
