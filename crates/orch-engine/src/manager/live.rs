//! What a running CLI prints, on its way from the worker's thread to the screens: the
//! timeline and raw log (§26.3), the one-line activity (§26.2) and the limits it reports
//! about its account (§27.3, U44).

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use orch_contract::{
    ActivityVerb, DisplayText, LimitObservation, MessageRef, QuotaSource, UxEventBody,
};
use orch_harness::event::{ErrorKind, Event, EventBody, RateLimit, RateStatus};
pub(crate) use orch_store::quota::READING_HOLDS_S;

use super::ports::{ModelWindow, WorkerFailure};
use crate::activity::ActivityTracker;
use crate::policy::control::ControlConfig;
use crate::quota::{AccountSpec, SAME_RESET_S};
use crate::router::Offering;
use crate::state::epoch_now;

/// Bytes of lines [`Outbox`] keeps for a manager that is busy elsewhere (a check, a judge).
const MAX_WAITING_BYTES: usize = 4 * 1024 * 1024;
/// Events [`Outbox`] keeps meanwhile.
const MAX_WAITING: usize = 4096;
/// How far back the tool calls of a worker count as its recent progress (§17.5).
const RECENT_S: f64 = 300.0;

/// One line a CLI printed, after the turn's own checks took it, and what it says.
#[derive(Clone, Debug)]
pub struct Output {
    /// Epoch seconds.
    pub at: f64,
    /// The whole line without its end; empty for events that came without one.
    pub line: String,
    pub events: Vec<Event>,
}

impl Output {
    #[must_use]
    pub fn now(line: &str, events: Vec<Event>) -> Self {
        let at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        Self {
            at,
            line: line.to_owned(),
            events,
        }
    }

    /// The limits a CLI told only at the end of its turn: window, used share (0 to 1) and
    /// reset (epoch seconds).
    #[must_use]
    pub fn limits(
        harness: &str,
        limits: impl IntoIterator<Item = (String, f64, Option<f64>)>,
    ) -> Self {
        let events = limits.into_iter().map(|(window, used, resets_at)| {
            Event::new(
                harness,
                EventBody::RateLimit(RateLimit {
                    status: RateStatus::Unknown,
                    window: Some(window),
                    resets_at,
                    utilization: Some(used),
                    overage_enabled: None,
                    using_overage: None,
                }),
            )
        });
        Self::now("", events.collect())
    }
}

/// The longest provider window is a month. A later reset (a millisecond value, a wrong clock)
/// is no evidence of one and takes the default.
const MAX_RESET_AHEAD_S: f64 = 32.0 * 24.0 * 3600.0;

/// A reset a CLI names, in whole epoch seconds.
pub(super) fn reset(at: Option<f64>, now: f64) -> Option<i64> {
    #[allow(clippy::cast_possible_truncation)]
    at.filter(|t| t.is_finite() && *t > 0.0 && *t <= now + MAX_RESET_AHEAD_S)
        .map(|t| t.ceil() as i64)
}

/// The limit a CLI went past on bought credits (§12), while its turn goes on.
pub(super) fn past_limit(output: &Output) -> Option<WorkerFailure> {
    output.events.iter().find_map(|event| match &event.body {
        EventBody::RateLimit(rate) => past_plan(rate, output.at),
        _ => None,
    })
}

/// As [`past_limit`], for one report of a limit at `now`.
pub(super) fn past_plan(rate: &RateLimit, now: f64) -> Option<WorkerFailure> {
    let full = rate.utilization.is_some_and(|u| u >= 1.0);
    if rate.using_overage != Some(true) && !(full && rate.overage_enabled == Some(true)) {
        return None;
    }
    let window = rate.window.as_deref().unwrap_or_default();
    // The reset of the credits themselves is not the plan's.
    let reset = reset(rate.resets_at, now).filter(|_| window != "overage");
    Some(match (ModelWindow::new(window), reset) {
        (Some(window), reset) => WorkerFailure::ModelLimit(window, reset),
        (None, Some(reset)) => WorkerFailure::LimitUntil(reset),
        (None, None) => WorkerFailure::LimitReached,
    })
}

/// Whether a CLI told that its provider refused a request for now (§4.4), other than one the
/// CLI sends again by itself.
pub(super) fn refused_for_now(output: &Output) -> bool {
    output.events.iter().any(|event| {
        matches!(&event.body, EventBody::Error(e)
            if matches!(e.kind, ErrorKind::RateLimit | ErrorKind::Overloaded)
                || matches!(e.http_status, Some(429 | 529)))
    })
}

/// What the windows of the models that are not the plan's own vendor's end in: they share one
/// quota group, whichever vendor each is from.
pub(super) const OTHER_VENDORS: &str = "other_vendors";

/// The windows of the account of `o` by names that keep the quota groups of a shared plan
/// apart: Google's has one for its own models and one for the other vendors' (§4.4).
pub(super) fn by_vendor(
    o: &Offering,
    mut windows: Vec<(String, f64, Option<f64>)>,
) -> Vec<(String, f64, Option<f64>)> {
    if other_vendor(o) {
        for (window, ..) in &mut windows {
            *window = format!("{window}_{OTHER_VENDORS}");
        }
    }
    windows
}

pub(super) fn other_vendor(o: &Offering) -> bool {
    o.harness == "agy" && !o.limit_owner.starts_with(&format!("{}:", o.model_vendor))
}

/// Whether a window seen on the account of `o` limits `o`: its model's own or its vendor's,
/// or one of the whole plan. The credits a person bought are no part of the plan.
pub(super) fn limits_it(window: &str, o: &Offering) -> bool {
    match ModelWindow::new(window) {
        Some(window) => window.covers(o),
        None => window != "overage" && !other_vendor(o),
    }
}

/// The failure of a turn whose quota group has a window with nothing left. It switches off
/// that group's models until the last such window resets.
pub(super) fn used_up(o: &Offering, windows: &[(String, f64, Option<f64>)]) -> WorkerFailure {
    let last = windows
        .iter()
        .filter(|(_, used, _)| *used >= 1.0)
        .map(|(window, _, at)| (reset(*at, epoch_now()), window))
        .max();
    let Some((until, window)) = last else {
        return WorkerFailure::LimitReached;
    };
    let group = if other_vendor(o) {
        OTHER_VENDORS
    } else {
        &o.model_vendor
    };
    match (ModelWindow::new(&format!("{window}_{group}")), until) {
        (Some(window), until) => WorkerFailure::ModelLimit(window, until),
        (None, Some(until)) => WorkerFailure::LimitUntil(until),
        (None, None) => WorkerFailure::LimitReached,
    }
}

/// The outputs of one turn that the manager has not taken yet. Past its bounds the oldest
/// go: a screen misses them, the turn does not wait.
#[derive(Debug, Default)]
pub struct Outbox(Mutex<(VecDeque<Output>, usize)>);

impl Outbox {
    pub fn put(&self, output: Output) {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        held.1 += output.line.len();
        held.0.push_back(output);
        while held.0.len() > MAX_WAITING || held.1 > MAX_WAITING_BYTES {
            let Some(old) = held.0.pop_front() else {
                break;
            };
            held.1 -= old.line.len();
        }
    }

    #[must_use]
    pub fn take(&self) -> Vec<Output> {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        held.1 = 0;
        std::mem::take(&mut held.0).into()
    }
}

/// The subscriptions the applied routes use, in route order: the rows of `Snapshot.limits`.
#[must_use]
pub fn accounts(config: &ControlConfig) -> Vec<AccountSpec> {
    accounts_of(&config.offerings())
}

pub(super) fn accounts_of(offerings: &[Offering]) -> Vec<AccountSpec> {
    let mut out: Vec<AccountSpec> = Vec::new();
    for o in offerings {
        if out.iter().any(|a| a.account == o.limit_owner) {
            continue;
        }
        let vendor = o.limit_owner.split(':').next().unwrap_or_default();
        out.push(AccountSpec {
            account: o.limit_owner.clone(),
            vendor: vendor.to_owned(),
            unobserved_source: source_of(vendor == "google"),
            concurrency_cap: None,
        });
    }
    out
}

/// agy says nothing about its account while it works: a free check before each turn does.
fn source_of(agy: bool) -> QuotaSource {
    if agy {
        QuotaSource::Probe
    } else {
        QuotaSource::Passive
    }
}

/// What the screens last heard of a card's worker.
type Told = (ActivityVerb, Option<DisplayText>, i64);

/// The manager thread's end: the activity of each running card and the last limits heard.
#[derive(Debug, Default)]
pub(super) struct Live {
    activity: ActivityTracker,
    /// When each running card's worker called a tool, in the last [`RECENT_S`].
    calls: HashMap<String, VecDeque<f64>>,
    told: HashMap<String, Told>,
    /// What every line of a premise review says beside what its worker does.
    stages: HashMap<String, MessageRef>,
    limits: HashMap<(String, String), LimitObservation>,
}

impl Live {
    /// The first report of a new run is stored even when it says what the last one did: it tells
    /// that the run has moved nothing yet (§12).
    pub(super) fn read_anew(&mut self, account: &str) {
        self.limits.retain(|(of, _), _| of != account);
    }

    pub(super) fn start(&mut self, card: &str, attempt: &str, stage: Option<MessageRef>, now: f64) {
        self.activity.start_attempt(card, attempt, now);
        self.stages.remove(card);
        self.stages.extend(stage.map(|s| (card.to_owned(), s)));
        self.calls.remove(card);
        self.told.remove(card);
    }

    pub(super) fn finish(&mut self, card: &str) {
        self.activity.finish_card(card);
        self.calls.remove(card);
        self.told.remove(card);
    }

    pub(super) fn heard(&mut self, card: &str, attempt: &str, output: &Output) {
        for event in &output.events {
            self.activity
                .record_harness_event(card, attempt, event, output.at);
            if matches!(event.body, EventBody::ToolUse(_)) {
                let calls = self.calls.entry(card.to_owned()).or_default();
                calls.push_back(output.at);
                while calls.front().is_some_and(|at| output.at - at > RECENT_S) {
                    calls.pop_front();
                }
            }
        }
    }

    /// How much the card's worker got done lately, in tool calls.
    pub(super) fn recent_progress(&self, card: &str, now: f64) -> f64 {
        self.calls.get(card).map_or(0.0, |calls| {
            let recent = calls.iter().filter(|at| now - **at <= RECENT_S);
            recent.map(|_| 1.0).sum()
        })
    }

    /// The limits `output` reports for `account` that differ from the last ones.
    pub(super) fn limits(&mut self, account: &str, output: &Output) -> Vec<LimitObservation> {
        let mut new = Vec::new();
        for event in &output.events {
            let EventBody::RateLimit(rate) = &event.body else {
                continue;
            };
            let (Some(window), Some(used)) = (&rate.window, rate.utilization) else {
                continue;
            };
            if window.is_empty() || !used.is_finite() || used < 0.0 {
                continue;
            }
            let seen = LimitObservation {
                account: account.to_owned(),
                window: window.clone(),
                used_frac: used.min(1.0),
                resets_at: rate.resets_at.filter(|t| t.is_finite() && *t > 0.0),
                observed_at: output.at,
                source: source_of(event.harness == "agy"),
            };
            let key = (seen.account.clone(), seen.window.clone());
            let same = self.limits.get(&key).is_some_and(|last| {
                last.used_frac == seen.used_frac
                    && seen.observed_at - last.observed_at <= READING_HOLDS_S
                    && match (last.resets_at, seen.resets_at) {
                        (Some(a), Some(b)) => (a - b).abs() < SAME_RESET_S,
                        (a, b) => a == b,
                    }
            });
            if !same {
                self.limits.insert(key, seen.clone());
                new.push(seen);
            }
        }
        new
    }

    /// The `activity` events of the `(card, attempt)` pairs whose line changed, turning idle
    /// included.
    pub(super) fn changes<'a>(
        &mut self,
        running: impl Iterator<Item = (&'a str, &'a str)>,
        now: f64,
    ) -> Vec<UxEventBody> {
        let mut out = Vec::new();
        for (card, attempt) in running {
            let Some(mut line) = self.activity.snapshot_line(card, now) else {
                continue;
            };
            line.stage = self.stages.get(card).cloned();
            let told = (line.verb, line.object.clone(), line.tool_calls);
            if self.told.get(card) != Some(&told) {
                self.told.insert(card.to_owned(), told);
                out.push(UxEventBody::Activity {
                    card_id: card.to_owned(),
                    attempt_id: attempt.to_owned(),
                    line,
                });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_harness::event::{ApiRetry, ErrorEvent, ErrorSource, RateLimit, RateStatus, ToolUse};

    fn output(at: f64, body: EventBody) -> Output {
        Output {
            at,
            line: String::new(),
            events: vec![Event::new("claude", body)],
        }
    }

    fn rate(used: f64, resets_at: f64) -> EventBody {
        EventBody::RateLimit(RateLimit {
            status: RateStatus::Allowed,
            window: Some("five_hour".into()),
            resets_at: Some(resets_at),
            utilization: Some(used),
            overage_enabled: None,
            using_overage: None,
        })
    }

    #[test]
    fn a_refusal_for_now_is_one_the_cli_did_not_retry_itself() {
        let error = |kind, http_status| {
            EventBody::Error(ErrorEvent {
                kind,
                source: ErrorSource::Stream,
                http_status,
                message: String::new(),
            })
        };
        for (body, want) in [
            (error(ErrorKind::RateLimit, None), true),
            (error(ErrorKind::Overloaded, None), true),
            (error(ErrorKind::Unknown, Some(529)), true),
            (error(ErrorKind::Network, None), false),
            (error(ErrorKind::Quota, None), false),
            (
                EventBody::ApiRetry(ApiRetry {
                    error_kind: ErrorKind::RateLimit,
                    ..ApiRetry::default()
                }),
                false,
            ),
            (rate(0.99, 9.0), false),
        ] {
            let told = output(1.0, body);
            assert_eq!(refused_for_now(&told), want, "{told:?}");
        }
    }

    #[test]
    fn a_full_outbox_drops_the_oldest() {
        let outbox = Outbox::default();
        for n in 0..=MAX_WAITING {
            outbox.put(Output::now(&n.to_string(), Vec::new()));
        }
        let kept = outbox.take();
        assert_eq!((kept.len(), kept[0].line.as_str()), (MAX_WAITING, "1"));
        let half = "x".repeat(MAX_WAITING_BYTES / 2 + 1);
        outbox.put(Output::now(&half, Vec::new()));
        outbox.put(Output::now(&half, Vec::new()));
        assert_eq!(outbox.take().len(), 1);
        assert!(outbox.take().is_empty());
    }

    #[test]
    fn a_turn_on_bought_credits_names_the_limit_it_went_past() {
        let past = |window: &str, used, enabled, using| {
            past_limit(&output(
                10.0,
                EventBody::RateLimit(RateLimit {
                    status: RateStatus::Allowed,
                    window: Some(window.into()),
                    resets_at: Some(900.0),
                    utilization: used,
                    overage_enabled: enabled,
                    using_overage: using,
                }),
            ))
        };
        let until = Some(WorkerFailure::LimitUntil(900));
        assert_eq!(past("seven_day", Some(1.0), Some(true), None), until);
        assert_eq!(past("seven_day", None, None, Some(true)), until);
        assert_eq!(
            past("seven_day_opus", Some(1.0), Some(true), None),
            Some(WorkerFailure::ModelLimit(
                ModelWindow::new("seven_day_opus").unwrap(),
                Some(900)
            ))
        );
        assert_eq!(
            past("overage", None, None, Some(true)),
            Some(WorkerFailure::LimitReached)
        );
        // Credits that are only switched on, and a full window without them.
        assert_eq!(past("seven_day", Some(0.9), Some(true), Some(false)), None);
        assert_eq!(past("seven_day", Some(1.0), Some(false), None), None);
    }

    #[test]
    fn each_quota_group_of_a_shared_plan_has_its_own_windows() {
        let o = |vendor: &str| Offering {
            id: "agy.google_plan.a.none".into(),
            harness: "agy".into(),
            route: "google_plan".into(),
            model_alias: "a".into(),
            model: "a-1".into(),
            effort: None,
            model_vendor: vendor.into(),
            limit_owner: "google:subscription".into(),
        };
        let names = |vendor| {
            let windows = vec![("weekly".to_owned(), 0.4, None)];
            by_vendor(&o(vendor), windows).remove(0).0
        };
        assert_eq!(names("google"), "weekly");
        assert_eq!(names("anthropic"), "weekly_other_vendors");
        for (window, google, others) in [
            ("weekly", true, false),
            ("weekly_other_vendors", false, true),
            ("overage", false, false),
        ] {
            assert_eq!(limits_it(window, &o("google")), google, "{window}");
            for vendor in ["anthropic", "openai"] {
                assert_eq!(limits_it(window, &o(vendor)), others, "{window} {vendor}");
            }
        }

        let soon = epoch_now().ceil() + 600.0;
        let windows = [
            ("five_hour".to_owned(), 1.0, Some(soon)),
            ("weekly".to_owned(), 1.0, Some(soon + 60.0)),
            ("other".to_owned(), 0.9, Some(soon + 90.0)),
        ];
        let window = ModelWindow::new("weekly_google").unwrap();
        #[allow(clippy::cast_possible_truncation)]
        let until = Some(soon as i64 + 60);
        assert_eq!(
            used_up(&o("google"), &windows),
            WorkerFailure::ModelLimit(window, until)
        );
        assert!(window.covers(&o("google")) && !window.covers(&o("anthropic")));
        // Claude and GPT models of the plan use up the same window.
        let window = ModelWindow::new("weekly_other_vendors").unwrap();
        assert_eq!(
            used_up(&o("anthropic"), &windows),
            WorkerFailure::ModelLimit(window, until)
        );
        assert!(window.covers(&o("openai")) && !window.covers(&o("google")));
        assert_eq!(used_up(&o("google"), &[]), WorkerFailure::LimitReached);
    }

    #[test]
    fn a_limit_is_reported_when_it_changes() {
        let mut live = Live::default();
        let first = live.limits("a:subscription", &output(10.0, rate(0.5, 900.0)));
        assert_eq!(first.len(), 1);
        assert_eq!((first[0].used_frac, first[0].observed_at), (0.5, 10.0));
        let same = output(11.0, rate(0.5, 901.0));
        assert!(live.limits("a:subscription", &same).is_empty());
        assert_eq!(live.limits("b:subscription", &same).len(), 1);
        let more = output(12.0, rate(1.2, 901.0));
        assert_eq!(live.limits("a:subscription", &more)[0].used_frac, 1.0);
        let next = output(13.0, rate(1.2, 9000.0));
        assert_eq!(live.limits("a:subscription", &next).len(), 1);
        live.read_anew("a:subscription");
        assert!(live.limits("b:subscription", &same).is_empty());
        assert_eq!(live.limits("a:subscription", &next).len(), 1);
    }

    /// A period that begins after a quiet time needs a reading of its own to start from.
    #[test]
    fn an_unchanged_limit_is_reported_again_once_the_last_report_is_old() {
        let mut live = Live::default();
        let at = |t| output(t, rate(0.5, 90_000.0));
        assert_eq!(live.limits("a", &at(10.0)).len(), 1);
        assert!(live.limits("a", &at(10.0 + READING_HOLDS_S)).is_empty());
        assert_eq!(live.limits("a", &at(11.0 + READING_HOLDS_S)).len(), 1);
        assert!(live.limits("a", &at(12.0 + READING_HOLDS_S)).is_empty());
    }

    #[test]
    fn an_activity_is_told_once_until_it_changes_or_goes_idle() {
        let mut live = Live::default();
        let pair = || [("C00001", "A1")].into_iter();
        live.start("C00001", "A1", None, 10.0);
        assert_eq!(live.changes(pair(), 10.0).len(), 1);
        assert!(live.changes(pair(), 11.0).is_empty());
        let read = EventBody::ToolUse(ToolUse {
            id: None,
            name: "Read".into(),
            input: serde_json::json!({"file_path": "a.rs"}),
        });
        live.heard("C00001", "A1", &output(12.0, read));
        let told = live.changes(pair(), 12.0);
        assert!(matches!(
            &told[..],
            [UxEventBody::Activity { line, .. }] if line.verb == ActivityVerb::Reading
        ));
        assert!(live.changes(pair(), 60.0).is_empty());
        let idle = live.changes(pair(), 200.0);
        assert!(matches!(
            &idle[..],
            [UxEventBody::Activity { line, .. }] if line.verb == ActivityVerb::Idle
        ));
        live.finish("C00001");
        assert!(live.changes(pair(), 201.0).is_empty());
    }
}
