//! The pure parts of `router.py`: model-name comparison, verdict diversity (§8.4) and the
//! escalation ladder of one card (§4.3 item 4, owner decision 2026-12-07, DN-23).
//!
//! Choosing an offering against quota and harness state (`router.select`) needs the
//! harness contract and comes with it. [`Offering`] here holds only what the ladder reads.

use std::collections::{BTreeSet, HashSet};

use crate::sizing::Size;

/// Effort steps from lowest to highest (`router.EFFORT_LADDER`).
pub const EFFORT_LADDER: [&str; 4] = ["low", "medium", "high", "xhigh"];

/// A (harness, route, model, effort) bundle (`model.Offering`, §4.2), role independent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offering {
    /// `<harness>.<route>.<model_alias>.<effort>`.
    pub id: String,
    pub harness: String,
    pub route: String,
    pub model_alias: String,
    /// What the CLI gets.
    pub model: String,
    pub effort: Option<String>,
    pub model_vendor: String,
    pub limit_owner: String,
}

impl Offering {
    /// The id of a bundle (`Offering.make_id`).
    #[must_use]
    pub fn make_id(harness: &str, route: &str, model_alias: &str, effort: Option<&str>) -> String {
        format!(
            "{harness}.{route}.{model_alias}.{}",
            effort.unwrap_or("none")
        )
    }
}

/// Verdict diversity (§8.4), from least to most diverse.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Diversity {
    SameModelFresh,
    SameVendorDiffModel,
    CrossVendor,
}

impl Diversity {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SameModelFresh => "same_model_fresh",
            Self::SameVendorDiffModel => "same_vendor_diff_model",
            Self::CrossVendor => "cross_vendor",
        }
    }
}

fn norm(s: &str) -> String {
    // Python's str.strip() and str.lower(): Unicode whitespace and full lowercase.
    s.trim().to_lowercase()
}

fn parts(s: &str) -> Vec<&str> {
    // `.` and `_` separate parts too (the reference splits on `-@/:` only), so one version
    // spelled "x-4.5", "x_4_5" or "x-4-5" is one model to the merge gate.
    s.split(['-', '@', '/', ':', '.', '_'])
        .filter(|p| !p.is_empty())
        .collect()
}

/// No offering in `verifiers` is another model than `worker` (`router.lacks_cross_verifier`,
/// §8.4 decision 3): a verdict on that worker's output could never be a merging PASS (DN-24).
/// True when there is no verifier at all.
#[must_use]
pub fn lacks_cross_verifier(worker: &Offering, verifiers: &[Offering]) -> bool {
    verifiers
        .iter()
        .all(|v| same_model(&worker.model, &v.model))
}

/// Whether two model names name the same model, erring towards "same" (`router.same_model`).
///
/// One name being the other plus a `-` or `@` suffix is the same model ("x-4-5" and
/// "x-4-5-20251101"), and so is a CLI alias found as whole name parts in a served id
/// ("sonnet" and "claude-sonnet-5-20260101"), and so are two names with the same parts
/// ("x-4.5" and "x-4-5"). Erring this way can only downgrade a verdict to same-model, never
/// fake diversity: a PASS from the worker's own model under another spelling stays
/// same-model and cannot open the merge gate.
#[must_use]
pub fn same_model(a: &str, b: &str) -> bool {
    let (x, y) = (norm(a), norm(b));
    if x.is_empty() || y.is_empty() {
        return x == y;
    }
    if x == y {
        return true;
    }
    // Python compares lengths in code points.
    let (short, long) = if x.chars().count() < y.chars().count() {
        (x.as_str(), y.as_str())
    } else {
        (y.as_str(), x.as_str())
    };
    if let Some(rest) = long.strip_prefix(short)
        && rest.starts_with(['-', '@'])
    {
        return true;
    }
    let (s, l) = (parts(short), parts(long));
    let n = s.len();
    // The reference needs strictly fewer parts; equal parts are one name spelled with other
    // separators.
    0 < n && n <= l.len() && l.windows(n).any(|w| w == s.as_slice())
}

/// The diversity of a verdict from (vendor, model) of the build and of the verifier
/// (`router.diversity`). The model is compared first, so the same model is same-model
/// whatever vendor each side names (DN-04). An empty vendor is never cross-vendor.
#[must_use]
pub fn diversity(build: (&str, &str), verifier: (&str, &str)) -> Diversity {
    let ((bv, bm), (vv, vm)) = (build, verifier);
    if same_model(bm, vm) {
        return Diversity::SameModelFresh;
    }
    let (bv, vv) = (norm(bv), norm(vv));
    if !bv.is_empty() && !vv.is_empty() && bv != vv {
        return Diversity::CrossVendor;
    }
    Diversity::SameVendorDiffModel
}

/// The least diversity over every name the build model may go by
/// (`router.least_diversity`); `None` with no build identity.
#[must_use]
pub fn least_diversity(builds: &[(&str, &str)], verifier: (&str, &str)) -> Option<Diversity> {
    builds.iter().map(|b| diversity(*b, verifier)).min()
}

/// When each of `waiting` attempts may start after a limit reset at `from` (`router.release_plan`,
/// §4.4): a fifth of them in any minute, at least one, and each after a wait of its own of
/// `jitter` seconds.
#[must_use]
pub fn release_plan(waiting: usize, from: f64, jitter: impl Fn(usize) -> f64) -> Vec<f64> {
    let per_minute = (waiting / 5).max(1);
    #[allow(clippy::cast_precision_loss)]
    let mut turns: Vec<(f64, usize)> = (0..waiting)
        .map(|i| (from + 60.0 * (i / per_minute) as f64 + jitter(i), i))
        .collect();
    turns.sort_by(|a, b| a.0.total_cmp(&b.0));
    for i in per_minute..turns.len() {
        turns[i].0 = turns[i].0.max(turns[i - per_minute].0 + 60.0);
    }
    let mut starts = vec![from; waiting];
    for (at, i) in turns {
        starts[i] = at;
    }
    starts
}

/// First available offering at the best diversity rank (router._select_verify).
/// Callers must wait when even this choice is same-model.
#[must_use]
pub fn select_verify<'a>(
    available: impl IntoIterator<Item = &'a Offering>,
    builds: &[(&str, &str)],
) -> Option<(&'a Offering, Diversity)> {
    available
        .into_iter()
        .filter_map(|o| least_diversity(builds, (&o.model_vendor, &o.model)).map(|rank| (o, rank)))
        .min_by_key(|(_, rank)| std::cmp::Reverse(*rank))
}

/// Sizes that start one effort step below the offering's effort (`LOW_START_SIZES`).
fn low_start(size: Size) -> bool {
    matches!(size, Size::Trivial | Size::Small)
}

fn efforts(o: &Offering, start_lower: bool) -> Vec<Option<String>> {
    let Some(i) = o
        .effort
        .as_deref()
        .and_then(|e| EFFORT_LADDER.iter().position(|x| *x == e))
    else {
        return vec![o.effort.clone()];
    };
    let start = if start_lower { i.saturating_sub(1) } else { i };
    EFFORT_LADDER[start..]
        .iter()
        .map(|e| Some((*e).to_string()))
        .collect()
}

/// Escalation steps of one card, step k used after k counted task failures
/// (`router.effort_ladder`).
///
/// Order: effort, then model, then vendor, shaped so that another model sees the card
/// within the three strikes of §5 (owner decision 2026-12-07, DN-23):
/// - step 0: the first offering at its start effort (one step lower for trivial and small
///   cards, never below `low`);
/// - step 1: the same offering one effort step up;
/// - then the first offering of the same vendor with another model, at its own effort,
///   then the first offering of another vendor, at its own effort;
/// - then the rest in the old order, each offering from its start effort to the top;
/// - an offering whose effort is off the ladder (or none) is one step, and a (harness,
///   route, model, effort) already on the ladder is not repeated.
#[must_use]
pub fn effort_ladder(available: &[Offering], size: Size) -> Vec<(Offering, Option<String>)> {
    let Some(_) = available.first() else {
        return Vec::new();
    };
    let mut vendors: Vec<&str> = Vec::new();
    for o in available {
        if !vendors.contains(&o.model_vendor.as_str()) {
            vendors.push(&o.model_vendor);
        }
    }
    let ordered: Vec<&Offering> = vendors
        .iter()
        .flat_map(|v| available.iter().filter(move |o| o.model_vendor == *v))
        .collect();
    let mut steps = Vec::new();
    let mut seen: HashSet<(String, String, String, Option<String>)> = HashSet::new();
    let mut add = |o: &Offering, effort: Option<String>| {
        let key = (
            o.harness.clone(),
            o.route.clone(),
            o.model.clone(),
            effort.clone(),
        );
        if seen.insert(key) {
            steps.push((o.clone(), effort));
        }
    };
    let first = ordered[0];
    let low = low_start(size);
    for effort in efforts(first, low).into_iter().take(2) {
        add(first, effort);
    }
    let other_model = ordered
        .iter()
        .find(|o| o.model_vendor == first.model_vendor && !same_model(&o.model, &first.model));
    let other_vendor = ordered
        .iter()
        .find(|o| o.model_vendor != first.model_vendor);
    for o in [other_model, other_vendor].into_iter().flatten() {
        let effort = efforts(o, false).into_iter().next().flatten();
        add(o, effort);
    }
    for (idx, o) in ordered.iter().enumerate() {
        for effort in efforts(o, idx == 0 && low) {
            add(o, effort);
        }
    }
    steps
}

/// The ladder step after `failures` counted task failures: the last step once the ladder
/// runs out, `None` with no offering.
#[must_use]
pub fn ladder_step(
    ladder: &[(Offering, Option<String>)],
    failures: usize,
) -> Option<&(Offering, Option<String>)> {
    ladder.get(failures.min(ladder.len().checked_sub(1)?))
}

/// The route and effort of a card's next attempt among `routes`, best first, after `failures`
/// counted ones: not the route that wrote its tests nor one to `avoid`, while another is left.
#[must_use]
pub fn next_step(
    mut routes: Vec<Offering>,
    author: Option<&str>,
    avoid: &BTreeSet<String>,
    size: Size,
    failures: usize,
) -> Option<(Offering, Option<String>)> {
    if routes.iter().any(|o| author != Some(&o.id)) {
        routes.retain(|o| author != Some(&o.id));
    }
    // When both preferences cannot hold, avoid the test author first.
    if routes.iter().any(|o| !avoid.contains(&o.id)) {
        routes.retain(|o| !avoid.contains(&o.id));
    }
    ladder_step(&effort_ladder(&routes, size), failures).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fifth_of_the_waiting_work_starts_in_a_minute() {
        assert!(release_plan(0, 9.0, |_| 0.0).is_empty());
        assert_eq!(release_plan(3, 9.0, |_| 0.0), [9.0, 69.0, 129.0]);
        // The first in the queue drew the longest wait, and lets the others by.
        assert_eq!(release_plan(2, 0.0, |i| [100.0, 0.0][i]), [120.0, 60.0]);
        let mut starts = release_plan(20, 1000.0, |i| (i * 37 % 121) as f64);
        starts.sort_by(f64::total_cmp);
        assert!(starts[0] >= 1000.0);
        for turn in starts.windows(5) {
            assert!(turn[4] - turn[0] >= 60.0, "{starts:?}");
        }
    }

    fn off(vendor: &str, model: &str, effort: Option<&str>) -> Offering {
        Offering {
            id: Offering::make_id("h", "r", model, effort),
            harness: "h".into(),
            route: "r".into(),
            model_alias: model.into(),
            model: model.into(),
            effort: effort.map(str::to_string),
            model_vendor: vendor.into(),
            limit_owner: format!("{vendor}:subscription"),
        }
    }

    #[test]
    fn another_model_comes_within_three_strikes() {
        let ladder = effort_ladder(
            &[
                off("anthropic", "opus", Some("high")),
                off("anthropic", "sonnet", Some("medium")),
                off("google", "gemini", Some("high")),
            ],
            Size::Standard,
        );
        let models: Vec<(&str, Option<&str>)> = ladder
            .iter()
            .map(|(o, e)| (o.model.as_str(), e.as_deref()))
            .collect();
        assert_eq!(
            &models[..4],
            &[
                ("opus", Some("high")),
                ("opus", Some("xhigh")),
                ("sonnet", Some("medium")),
                ("gemini", Some("high"))
            ]
        );
        assert_eq!(ladder_step(&ladder, 99), ladder.last());
        assert!(ladder_step(&[], 0).is_none());
    }

    #[test]
    fn alias_and_dated_names_are_the_same_model() {
        assert!(same_model("sonnet", "claude-sonnet-5-20260101"));
        assert!(same_model("x-4-5", "X-4-5@001"));
        assert!(!same_model("x-4", "x-45"));
        assert_eq!(
            diversity(("anthropic", "opus"), ("google", "opus-2026")),
            Diversity::SameModelFresh
        );
    }

    #[test]
    fn one_version_spelled_two_ways_is_the_same_model() {
        assert!(same_model("x-4.5", "x-4-5"));
        assert!(same_model("x_4_5", "X-4-5"));
        assert!(same_model("x-4.5", "x-4-5-20251101"));
        assert!(same_model("x-4-5", "x/4:5"));
        assert!(!same_model("x-4.5", "x-45"));
        // The merge gate then cannot count a PASS from the worker's own model as another's.
        assert_eq!(
            diversity(("anthropic", "x-4.5"), ("google", "x-4-5")),
            Diversity::SameModelFresh
        );
    }
}
