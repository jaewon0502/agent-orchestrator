//! Mock engine: an `EngineClient` that plays the screen scenarios (DESIGN.md §27.13) so the
//! TUI can be built and tested without the real engine. The scenarios under `scenarios/` are
//! the engine owner's (Team A): they show only flows the real engine can produce.
//!
//! A scenario is `crates/orch-mock/scenarios/<name>.json`:
//!
//! ```text
//! { "about":     one line: what the scenario shows,
//!   "snapshot":  the Snapshot at the start (its `at` is the start time),
//!   "script":    [{ "after_s": seconds from the start, "event": a UxEventBody }],
//!   "responses": [{ "match": { "action": ..., "item_id"?: ..., "params"?: {...} },
//!                   "response": an ActionResponse (its request_id is replaced),
//!                   "events": [UxEventBody, ...] sent right after,
//!                   "queries": { "<query name>": the answer from then on } }],
//!   "queries":   { "<query name>": the answer's JSON },
//!   "quota":     [{ "account", "vendor", "unobserved_source", "concurrency_cap",
//!                   "observations": [LimitObservation] }],
//!   "offline":   true when no engine answers }
//! ```
//!
//! The test drives the clock with [`MockEngine::advance`]. Every event, from the script, from a
//! response or from the quota, goes through `orch_contract::reduce`, so a scenario that the
//! reducer refuses fails to play. With `quota`, the limit rows come from
//! `orch_contract::derive_limit_row` at the current time (DESIGN.md §33), and a row whose
//! derivation changes as time passes is sent as `limit_upsert`.
//!
//! Every limit row is derived, or the scenario does not load: the snapshot's `limits` is empty
//! (the start rows come from `quota`), and a `limits` or `limit_upsert` row in the script or a
//! response (an account the engine has just learned of, such as after `cli_recheck`) is the row
//! `derive_limit_row` gives for its account with no observation yet. A `quota` account of that
//! name has the same vendor and no observations (observations go in `quota`), and a `limits`
//! set names an account once. The Mock then keeps deriving that account: a `limit_upsert` adds
//! it to the quota accounts or updates the one of that name, and a `limits` set replaces them.
//!
//! A response with a `challenge` (`needs_confirm`) opens that challenge; `confirm{challenge_id}`
//! then answers only for an open challenge, once, before its `expires_at` (DESIGN.md §27.5):
//! an id the Mock never gave is `rejected` with `challenge_unknown`, a used or late one (at
//! `expires_at` or after) with `confirm_expired`. A confirm of an open challenge that no
//! response answers is a broken scenario (`ClientError::Protocol`), not `refused`: the real
//! engine would run the action the challenge holds. Each challenge must have a fresh id,
//! even after the previous one expires or is used.
//!
//! An answer applies whole or not at all: when a response's events do not go through the
//! reducer, the state, the responses and the challenges stay as they were.
//!
//! The query answers and `match.params` are free JSON, read with the contract's rule that an
//! object gives each key once (DESIGN.md §27.1).

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fmt;
use std::path::PathBuf;

mod strict;

use orch_client::{ClientError, EngineClient};
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionResponse, LimitAccount, LimitObservation,
    LimitRow, MessageKey, QuotaSource, ReduceError, Snapshot, UxEvent, UxEventBody,
    derive_limit_row, reduce,
};
use serde::Deserialize;

/// A scenario file, as written.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    pub about: String,
    pub snapshot: Snapshot,
    #[serde(default)]
    pub script: Vec<ScriptStep>,
    #[serde(default)]
    pub responses: Vec<Response>,
    /// A query name once; an answer's objects give each key once.
    #[serde(default, deserialize_with = "strict::queries")]
    pub queries: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub quota: Vec<QuotaAccount>,
    #[serde(default)]
    pub offline: bool,
}

/// One event of the script.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptStep {
    pub after_s: f64,
    pub event: UxEventBody,
}

/// What a scripted response answers.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Match {
    pub action: ActionKind,
    #[serde(default)]
    pub item_id: Option<String>,
    /// Keys the request's `params` must have, with these values; keys left out may be anything
    /// (such as text a person types). Each key once.
    #[serde(default, deserialize_with = "strict::params")]
    pub params: Option<serde_json::Map<String, serde_json::Value>>,
}

/// A scripted answer to one action request; each answers once, in file order.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Response {
    #[serde(rename = "match")]
    pub when: Match,
    pub response: ActionResponse,
    #[serde(default)]
    pub events: Vec<UxEventBody>,
    /// Query answers that change with this response. Each replaces the one of its name.
    #[serde(default, deserialize_with = "strict::queries")]
    pub queries: BTreeMap<String, serde_json::Value>,
}

/// An account whose limit rows the Mock derives from observations.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaAccount {
    pub account: String,
    pub vendor: String,
    pub unobserved_source: QuotaSource,
    pub concurrency_cap: Option<i64>,
    pub observations: Vec<LimitObservation>,
}

/// Why a scenario cannot be loaded or played.
#[derive(Debug)]
#[non_exhaustive]
pub enum ScenarioError {
    /// The file cannot be read, or the name given to [`MockEngine::load`] is not a scenario
    /// name.
    Read(String),
    Parse(String),
    /// The script or the clock cannot play: `after_s` goes back, a time is not finite, or
    /// `seq` is negative or would pass `i64::MAX`.
    Script(String),
    /// The reducer refused an event of the scenario.
    Reduce {
        event: Box<UxEvent>,
        error: ReduceError,
    },
    /// A limit row the scenario writes that the Mock would not derive (DESIGN.md §33).
    LimitRow {
        /// The scenario file's name; `None` for a scenario not loaded by name.
        scenario: Option<String>,
        account: String,
        reason: String,
    },
}

impl fmt::Display for ScenarioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(e) => write!(f, "cannot read the scenario: {e}"),
            Self::Parse(e) => write!(f, "bad scenario JSON: {e}"),
            Self::Script(e) => write!(f, "bad script: {e}"),
            Self::Reduce { event, error } => write!(
                f,
                "the reducer refuses event seq {} ({}): {error}",
                event.seq,
                serde_json::to_string(&event.body).unwrap_or_default()
            ),
            Self::LimitRow {
                scenario,
                account,
                reason,
            } => {
                if let Some(name) = scenario {
                    write!(f, "scenario {name}: ")?;
                }
                write!(f, "the limit row of account {account} {reason}")
            }
        }
    }
}

impl std::error::Error for ScenarioError {}

/// The folder of the scenario files.
#[must_use]
pub fn scenario_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scenarios")
}

/// The names of all scenario files, sorted.
pub fn scenario_names() -> Result<Vec<String>, ScenarioError> {
    let mut names = Vec::new();
    let dir = std::fs::read_dir(scenario_dir()).map_err(|e| ScenarioError::Read(e.to_string()))?;
    for entry in dir {
        let path = entry
            .map_err(|e| ScenarioError::Read(e.to_string()))?
            .path();
        if path.extension().is_some_and(|e| e == "json")
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            names.push(stem.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

/// The fake engine.
#[derive(Clone, Debug)]
pub struct MockEngine {
    scenario: Scenario,
    start: f64,
    now: f64,
    /// Script steps not yet sent.
    next_step: usize,
    used: Vec<bool>,
    initial: Snapshot,
    state: Snapshot,
    sent: Vec<UxEvent>,
    requests: Vec<ActionRequest>,
    /// Challenges the Mock gave: id to (`expires_at`, used).
    challenges: BTreeMap<String, (f64, bool)>,
    /// The accounts whose limit rows the Mock derives: the scenario's `quota`, changed by the
    /// scripted limit rows sent so far.
    quota: Vec<QuotaAccount>,
}

impl MockEngine {
    /// Load `scenarios/<name>.json`. `name` is a file name without `.json` (ASCII letters,
    /// digits, `_` and `-`), never a path: a name with `/`, `\`, `.` or another character is a
    /// `Read` error, so no name reads a file outside [`scenario_dir`].
    pub fn load(name: &str) -> Result<Self, ScenarioError> {
        if !is_scenario_name(name) {
            return Err(ScenarioError::Read(format!(
                "{name:?} is not a scenario name (ASCII letters, digits, `_` and `-`)"
            )));
        }
        let path = scenario_dir().join(format!("{name}.json"));
        let text = std::fs::read_to_string(&path)
            .map_err(|e| ScenarioError::Read(format!("{}: {e}", path.display())))?;
        Self::from_named(&text, name)
    }

    /// The scenario `text` of the file `name`: its errors name the scenario.
    fn from_named(text: &str, name: &str) -> Result<Self, ScenarioError> {
        Self::build(parse(text)?, Some(name))
    }

    pub fn from_json(text: &str) -> Result<Self, ScenarioError> {
        Self::new(parse(text)?)
    }

    pub fn new(scenario: Scenario) -> Result<Self, ScenarioError> {
        Self::build(scenario, None)
    }

    fn build(mut scenario: Scenario, name: Option<&str>) -> Result<Self, ScenarioError> {
        if scenario.snapshot.contract_version == "current" {
            scenario.snapshot.contract_version = orch_contract::CONTRACT_VERSION.to_owned();
        }
        check_limit_rows(&scenario).map_err(|(account, reason)| ScenarioError::LimitRow {
            scenario: name.map(str::to_owned),
            account,
            reason,
        })?;
        let start = scenario.snapshot.at;
        if !start.is_finite() {
            return Err(ScenarioError::Script(format!(
                "the snapshot's at {start} is not a finite time"
            )));
        }
        if scenario.snapshot.seq < 0 {
            return Err(ScenarioError::Script(format!(
                "the snapshot's seq {} is negative",
                scenario.snapshot.seq
            )));
        }
        let mut last = 0.0;
        for step in &scenario.script {
            if !step.after_s.is_finite() || step.after_s < last {
                return Err(ScenarioError::Script(format!(
                    "after_s {} comes after {last}",
                    step.after_s
                )));
            }
            if !(start + step.after_s).is_finite() {
                return Err(ScenarioError::Script(format!(
                    "after_s {} from {start} is not a finite time",
                    step.after_s
                )));
            }
            last = step.after_s;
        }
        // The Mock compares its clock with these; JSON cannot carry a non-finite number, but a
        // scenario built in code can.
        if let Some(c) = scenario
            .responses
            .iter()
            .filter_map(|r| r.response.challenge.as_ref())
            .find(|c| !c.expires_at.is_finite())
        {
            return Err(ScenarioError::Script(format!(
                "challenge {} expires at {}, not a finite time",
                c.challenge_id, c.expires_at
            )));
        }
        if let Some(name) = scenario
            .responses
            .iter()
            .flat_map(|r| r.queries.keys())
            .chain(scenario.queries.keys())
            .find(|n| !orch_contract::QUERIES.contains(&n.as_str()))
        {
            return Err(ScenarioError::Parse(format!(
                "query `{name}` is not one of the §27.5 queries"
            )));
        }
        let mut state = scenario.snapshot.clone();
        orch_contract::prune_expired_banners(&mut state, start);
        if !scenario.quota.is_empty() {
            state.limits = quota_rows(&scenario.quota, start);
        }
        let used = vec![false; scenario.responses.len()];
        let quota = scenario.quota.clone();
        let mut mock = Self {
            scenario,
            start,
            now: start,
            next_step: 0,
            used,
            initial: state.clone(),
            state,
            sent: Vec::new(),
            requests: Vec::new(),
            challenges: BTreeMap::new(),
            quota,
        };
        mock.advance(0.0)?;
        Ok(mock)
    }

    /// The scenario's clock.
    #[must_use]
    pub fn now(&self) -> f64 {
        self.now
    }

    /// The state the screens should show now: the start snapshot with every sent event applied.
    #[must_use]
    pub fn state(&self) -> &Snapshot {
        &self.state
    }

    /// The state before any event: the scenario's snapshot with expired banners removed and
    /// limit rows derived from `quota`. `reduce_all(scenario_start, sent)` gives [`Self::state`].
    #[must_use]
    pub fn scenario_start(&self) -> Snapshot {
        self.initial.clone()
    }

    /// Every event sent so far.
    #[must_use]
    pub fn sent(&self) -> &[UxEvent] {
        &self.sent
    }

    /// The action requests received, in order.
    #[must_use]
    pub fn requests(&self) -> &[ActionRequest] {
        &self.requests
    }

    /// Whether every script step has been sent.
    #[must_use]
    pub fn finished(&self) -> bool {
        self.next_step == self.scenario.script.len()
    }

    /// Seconds from now to the last script step (0 when finished).
    #[must_use]
    pub fn remaining_s(&self) -> f64 {
        self.scenario
            .script
            .last()
            .map_or(0.0, |s| (self.start + s.after_s - self.now).max(0.0))
    }

    /// Move the clock forward and send what is due: script steps up to the new time, then the
    /// limit rows whose derivation changed. A clock that would pass the largest finite time
    /// does not move.
    pub fn advance(&mut self, seconds: f64) -> Result<(), ScenarioError> {
        let now = self.now + seconds;
        if !seconds.is_finite() || seconds < 0.0 || !now.is_finite() {
            return Err(ScenarioError::Script(format!(
                "cannot advance the clock at {} by {seconds}",
                self.now
            )));
        }
        self.now = now;
        while let Some(step) = self.scenario.script.get(self.next_step) {
            let at = self.start + step.after_s;
            if at > self.now {
                break;
            }
            let body = step.event.clone();
            self.next_step += 1;
            self.send_scripted(body, at)?;
        }
        if !self.quota.is_empty() {
            let rows = quota_rows(&self.quota, self.now);
            let key = |r: &LimitRow| (r.account.clone(), r.window.clone());
            let same_keys = rows.len() == self.state.limits.len()
                && rows
                    .iter()
                    .zip(&self.state.limits)
                    .all(|(a, b)| key(a) == key(b));
            if !same_keys {
                self.send(UxEventBody::Limits { limits: rows }, self.now)?;
            } else {
                let changed: Vec<LimitRow> = rows
                    .into_iter()
                    .zip(self.state.limits.clone())
                    .filter(|(new, old)| new != old)
                    .map(|(new, _)| new)
                    .collect();
                for limit in changed {
                    self.send(UxEventBody::LimitUpsert { limit }, self.now)?;
                }
            }
        }
        Ok(())
    }

    /// Whether the scripted answers fit the scenario: from the state after the whole script, the
    /// events of every response, in file order, go through the reducer. A test that acts in
    /// another order checks its own flow. The engine itself does not move.
    pub fn check_responses(&self) -> Result<(), ScenarioError> {
        let mut end = self.clone();
        end.play_to_end()?;
        let mut state = end.state;
        for r in &self.scenario.responses {
            for body in &r.events {
                let event = UxEvent {
                    run_id: state.run_id.clone(),
                    seq: next_seq(state.seq)?,
                    at: state.at,
                    body: body.clone(),
                };
                state = reduce(&state, &event).map_err(|error| ScenarioError::Reduce {
                    event: Box::new(event),
                    error,
                })?;
            }
        }
        Ok(())
    }

    /// The scripted responses no request has used yet, by their place in the file.
    #[must_use]
    pub fn unused_responses(&self) -> Vec<usize> {
        (0..self.used.len()).filter(|&i| !self.used[i]).collect()
    }

    /// Advance until the last script step is sent.
    pub fn play_to_end(&mut self) -> Result<(), ScenarioError> {
        let rest = self.remaining_s();
        self.advance(rest)
    }

    /// Send an event of the script or of a response. Its limit rows are the rows the Mock
    /// derives for their accounts (checked at load), so it keeps deriving those accounts.
    fn send_scripted(&mut self, body: UxEventBody, at: f64) -> Result<(), ScenarioError> {
        let (replace, rows) = match &body {
            UxEventBody::Limits { limits } => (true, limits.clone()),
            UxEventBody::LimitUpsert { limit } => (false, vec![limit.clone()]),
            _ => return self.send(body, at),
        };
        self.send(body, at)?;
        if replace {
            self.quota.clear();
        }
        for row in rows {
            let account = QuotaAccount {
                account: row.account,
                vendor: row.vendor,
                unobserved_source: row.source,
                concurrency_cap: row.concurrency_cap,
                observations: Vec::new(),
            };
            match self.quota.iter_mut().find(|a| a.account == account.account) {
                Some(known) => *known = account,
                None => self.quota.push(account),
            }
        }
        Ok(())
    }

    fn send(&mut self, body: UxEventBody, at: f64) -> Result<(), ScenarioError> {
        let event = UxEvent {
            run_id: self.state.run_id.clone(),
            seq: next_seq(self.state.seq)?,
            at,
            body,
        };
        match reduce(&self.state, &event) {
            Ok(next) => {
                self.state = next;
                self.sent.push(event);
                Ok(())
            }
            Err(error) => Err(ScenarioError::Reduce {
                event: Box::new(event),
                error,
            }),
        }
    }

    fn offline(&self) -> Result<(), ClientError> {
        if self.scenario.offline {
            Err(ClientError::Offline("the scenario has no engine".into()))
        } else {
            Ok(())
        }
    }
}

fn parse(text: &str) -> Result<Scenario, ScenarioError> {
    serde_json::from_str(text).map_err(|e| ScenarioError::Parse(e.to_string()))
}

/// A file name in [`scenario_dir`] without `.json`: never a path.
fn is_scenario_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The `seq` of the event after `seq`.
fn next_seq(seq: i64) -> Result<i64, ScenarioError> {
    seq.checked_add(1)
        .ok_or_else(|| ScenarioError::Script(format!("seq {seq} has no next number")))
}

/// The first limit row the scenario writes that the Mock would not derive, as (account, why):
/// any row in the snapshot (the start rows come from `quota`), a second row for one account in
/// a scripted `limits` set, or a scripted `limits` or `limit_upsert` row that is not the row
/// `derive_limit_row` gives for its account with no observation yet, or that names a `quota`
/// account of another vendor or with observations.
fn check_limit_rows(scenario: &Scenario) -> Result<(), (String, String)> {
    if let Some(row) = scenario.snapshot.limits.first() {
        let why = "is in the snapshot: the start rows come from `quota`";
        return Err((row.account.clone(), why.into()));
    }
    let scripted = scenario
        .script
        .iter()
        .map(|s| &s.event)
        .chain(scenario.responses.iter().flat_map(|r| &r.events));
    for body in scripted {
        let rows = match body {
            UxEventBody::Limits { limits } => limits.as_slice(),
            UxEventBody::LimitUpsert { limit } => std::slice::from_ref(limit),
            _ => continue,
        };
        let mut seen = BTreeSet::new();
        for row in rows {
            let account = LimitAccount {
                account: &row.account,
                vendor: &row.vendor,
                unobserved_source: row.source,
            };
            let derived =
                derive_limit_row(&account, None, row.concurrency_cap, scenario.snapshot.at);
            let quota = scenario.quota.iter().find(|q| q.account == row.account);
            let why = if !seen.insert(row.account.as_str()) {
                "is in the `limits` set twice: the Mock derives one row for an account with no \
                 observation"
                    .into()
            } else if *row != derived {
                format!(
                    "is not the row derive_limit_row gives for it with no observation yet ({}); \
                     observations go in `quota`",
                    serde_json::to_string(&derived).unwrap_or_default()
                )
            } else if let Some(q) = quota.filter(|q| q.vendor != row.vendor) {
                format!(
                    "has vendor {}, but `quota` gives it {}",
                    row.vendor, q.vendor
                )
            } else if quota.is_some_and(|q| !q.observations.is_empty()) {
                "has no observation, but `quota` observes the account: its rows come from those \
                 observations"
                    .into()
            } else {
                continue;
            };
            return Err((row.account.clone(), why));
        }
    }
    Ok(())
}

/// The limit rows of every account at `now`: one per observed window (the latest observation
/// at or before `now`), or one unobserved row.
fn quota_rows(accounts: &[QuotaAccount], now: f64) -> Vec<LimitRow> {
    let mut rows = Vec::new();
    for a in accounts {
        let account = LimitAccount {
            account: &a.account,
            vendor: &a.vendor,
            unobserved_source: a.unobserved_source,
        };
        let mut latest: BTreeMap<&str, &LimitObservation> = BTreeMap::new();
        for o in a.observations.iter().filter(|o| o.observed_at <= now) {
            let slot = latest.entry(o.window.as_str()).or_insert(o);
            if o.observed_at >= slot.observed_at {
                *slot = o;
            }
        }
        if latest.is_empty() {
            rows.push(derive_limit_row(&account, None, a.concurrency_cap, now));
        }
        for o in latest.values() {
            rows.push(derive_limit_row(&account, Some(o), a.concurrency_cap, now));
        }
    }
    rows
}

impl EngineClient for MockEngine {
    fn hello(&mut self) -> Result<String, ClientError> {
        self.offline()?;
        Ok(self.state.contract_version.clone())
    }

    fn snapshot(&mut self) -> Result<Snapshot, ClientError> {
        self.offline()?;
        Ok(self.state.clone())
    }

    fn events(&mut self, since_seq: i64) -> Result<Vec<UxEvent>, ClientError> {
        self.offline()?;
        Ok(self
            .sent
            .iter()
            .filter(|e| e.seq > since_seq)
            .cloned()
            .collect())
    }

    /// The first unused response that matches; none gives `rejected` with `error.refused`,
    /// except for a confirm of an open challenge (see the crate docs). A response's events go
    /// through the reducer; a scenario whose events it refuses is a broken scenario, so that is
    /// a protocol error. Every request is recorded in [`MockEngine::requests`]; an error
    /// changes nothing else.
    fn act(&mut self, request: &ActionRequest) -> Result<ActionResponse, ClientError> {
        self.offline()?;
        self.requests.push(request.clone());
        // The whole answer is worked out on a copy, which replaces the Mock only when every
        // step succeeds: a broken scenario cannot leave a challenge used, a response used up
        // or some of its events sent.
        let mut next = self.clone();
        let response = next.answer(request)?;
        *self = next;
        Ok(response)
    }

    fn query(
        &mut self,
        name: &str,
        _args: &serde_json::Value,
    ) -> Result<serde_json::Value, ClientError> {
        self.offline()?;
        self.scenario
            .queries
            .get(name)
            .cloned()
            .ok_or_else(|| ClientError::UnknownQuery(name.to_owned()))
    }
}

impl MockEngine {
    /// [`EngineClient::act`] after the request is recorded. On an error the caller drops
    /// `self`, so the steps may change it in any order.
    fn answer(&mut self, request: &ActionRequest) -> Result<ActionResponse, ClientError> {
        let mut confirms = None;
        if let ActionParams::Confirm { challenge_id } = &request.params {
            match self.challenges.get_mut(challenge_id) {
                None => {
                    return Ok(rejected(
                        &request.request_id,
                        "challenge_unknown",
                        MessageKey::ErrorChallengeUnknown,
                    ));
                }
                // A confirm passes only before `expires_at` (DESIGN.md §27.13); the TUI and
                // the Python reference also take `expires_at` itself as late.
                Some((expires_at, used)) if *used || self.now >= *expires_at => {
                    return Ok(rejected(
                        &request.request_id,
                        "confirm_expired",
                        MessageKey::ErrorConfirmExpired,
                    ));
                }
                Some((_, used)) => {
                    *used = true;
                    confirms = Some(challenge_id);
                }
            }
        }
        let params = serde_json::to_value(&request.params)
            .map_err(|e| ClientError::Protocol(e.to_string()))?;
        let found = self
            .scenario
            .responses
            .iter()
            .enumerate()
            .position(|(i, r)| {
                !self.used[i]
                    && r.when.action == request.action
                    && r.when
                        .item_id
                        .as_ref()
                        .is_none_or(|id| request.item_id.as_ref() == Some(id))
                    && r.when
                        .params
                        .as_ref()
                        .is_none_or(|want| want.iter().all(|(k, v)| params.get(k) == Some(v)))
            });
        let Some(i) = found else {
            if let Some(challenge_id) = confirms {
                return Err(ClientError::Protocol(format!(
                    "the scenario has no answer for the confirm of open challenge {challenge_id}"
                )));
            }
            return Ok(rejected(
                &request.request_id,
                "refused",
                MessageKey::ErrorRefused,
            ));
        };
        self.used[i] = true;
        let Response {
            response,
            events,
            queries,
            ..
        } = self.scenario.responses[i].clone();
        if let Some(c) = &response.challenge {
            let Entry::Vacant(slot) = self.challenges.entry(c.challenge_id.clone()) else {
                return Err(ClientError::Protocol(format!(
                    "the scenario reuses challenge id {}",
                    c.challenge_id
                )));
            };
            slot.insert((c.expires_at, false));
        }
        for body in events {
            self.send_scripted(body, self.now)
                .map_err(|e| ClientError::Protocol(e.to_string()))?;
        }
        self.scenario.queries.extend(queries);
        Ok(ActionResponse {
            request_id: request.request_id.clone(),
            ..response
        })
    }
}

fn rejected(request_id: &str, code: &str, key: MessageKey) -> ActionResponse {
    ActionResponse {
        request_id: request_id.to_owned(),
        status: orch_contract::ActionStatus::Rejected,
        receipt: None,
        error: Some(orch_contract::ActionError {
            code: code.into(),
            message: orch_contract::MessageRef {
                key,
                args: BTreeMap::new(),
                text_args: BTreeMap::new(),
            },
        }),
        challenge: None,
        effects: Vec::new(),
        result: None,
    }
}

#[cfg(test)]
mod tests {
    use super::{MockEngine, scenario_dir};

    #[test]
    fn a_named_scenario_names_itself_and_the_account_of_a_refused_limit_row() {
        let text = std::fs::read_to_string(scenario_dir().join("home_single_judge.json")).unwrap();
        let mut scenario: serde_json::Value = serde_json::from_str(&text).unwrap();
        // The agy row the recheck sends, with a usage share no observation gives.
        scenario.pointer_mut("/responses/2/events/0/limit").unwrap()["used_pct"] = 10.into();
        let err = MockEngine::from_named(&scenario.to_string(), "home_single_judge").unwrap_err();
        assert!(
            err.to_string()
                .starts_with("scenario home_single_judge: the limit row of account acct-agy "),
            "{err}"
        );
    }
}
