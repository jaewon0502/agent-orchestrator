//! Screen-side protocol driver. The client (real transport or scenario engine) owns I/O.
//! Call the synchronous methods from the engine task, not a terminal render callback.
use crate::state::{ScreenState, Update};
use orch_client::{ClientError, EngineClient, same_major};
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionResponse, ActionSpec, ActionStatus,
    CONTRACT_VERSION, ConfirmChallenge, EngineState, Expect, QUERIES, Snapshot, TargetRef,
    UxEventBody,
    ids::{Kind, format_id, parse_id},
};
use serde_json::Value;
use std::sync::{Arc, Mutex, PoisonError, Weak};

/// Refuse a malformed request id, or an alias such as `G01`, before anything is sent.
/// Replies echo the request and are compared as strings, so only the `format_id` spelling
/// avoids a false mismatch. Returns the id's number for matching snapshot rows.
fn require_id(id: &str, kind: Kind) -> Result<u64, LinkError> {
    match parse_id(id, Some(kind)) {
        Ok((_, n)) if format_id(kind, n).as_deref() == Some(id) => Ok(n),
        _ => Err(LinkError::InvalidAction),
    }
}

/// The number of a well-formed id in a reply or snapshot row.
fn id_number(id: &str, kind: Kind) -> Option<u64> {
    parse_id(id, Some(kind)).ok().map(|(_, n)| n)
}

/// A repository-relative name, kept and compared unchanged. Never resolved on this host.
fn valid_relative_path(path: &str) -> bool {
    !path.chars().any(char::is_control)
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

// Read-only views that share the typed query checks below.
pub(crate) mod history;
mod insights;
mod planning;
pub use history::DiffTarget;

mod autocomplete;
pub(crate) mod briefing;
mod decisions;
mod diagnosis;
mod doctor;
mod feedback;
mod folder;
mod inspect;
pub(crate) mod peek;
mod proof;
mod proof_failure;
mod screenshot;
mod session;
mod settings;
mod skills;
mod validate;
mod watch;
mod workflow;

mod models;
mod providers;

pub use autocomplete::{Completions, InputFrame};
pub use decisions::{PackageDecision, Se4Decision};
pub use diagnosis::Diagnosis;
pub use feedback::{FeedbackState, FeedbackUpdate};
pub use peek::LivePeek;
pub use proof::ProofTarget;
pub use proof_failure::ProofDecision;
pub use session::{ExitChoice, Left, left};
use validate::{Confirmation, Pending};
pub use watch::{ForegroundFrame, ForegroundWatch};
pub(crate) use workflow::design_failed;

pub use screenshot::{ProofOpen, VerifiedProofPath};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkError {
    Offline,
    Protocol,
    UnknownQuery,
    ReadOnly,
    InvalidAction,
    /// The selected content changed locally before a skill approval could be sent.
    StaleSkills,
    NoConfirmation,
    Expired,
    /// The request went out and no answer came. It may have been carried out. Never sent again.
    NoAnswer,
    /// A lookup got no answer in time, or an action could not be handed over at all. Nothing
    /// was sent that changes anything, so the person may try again.
    Late,
}

/// The two choices after a hillclimb goal exhausts its experiment budget (§25.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HillclimbChoice {
    More,
    Finish,
}

/// Accept the suggested gardening work or dismiss the lesson (§26.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LessonDecision {
    Accept,
    Dismiss,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sync {
    Snapshot,
    Events(usize),
}

/// Permissions on this connection. A snapshot can describe a foreground
/// lease held by a different terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkAccess {
    ReadOnly,
    StopOnly,
    Operate { leased: bool },
}

impl LinkAccess {
    fn permits(self, action: ActionKind) -> bool {
        match self {
            Self::Operate { .. } => true,
            Self::StopOnly => action == ActionKind::Stop,
            Self::ReadOnly => false,
        }
    }
}

pub struct EngineLink<C> {
    client: C,
    state: Option<ScreenState>,
    compatible: bool,
    contract_match: bool,
    read_access: Option<fn(&C) -> LinkAccess>,
    input_grant: Mutex<(LinkAccess, Arc<()>)>,
    pending: Option<(Weak<()>, Pending)>,
    resume_rows: validate::ResumeRows,
    feedback: feedback::FeedbackLog,
    proofs: proof_failure::Failures,
}

impl<C: EngineClient> EngineLink<C> {
    pub fn new(client: C) -> Self {
        Self {
            client,
            state: None,
            compatible: false,
            contract_match: false,
            read_access: None,
            input_grant: Mutex::new((LinkAccess::ReadOnly, Arc::new(()))),
            pending: None,
            resume_rows: validate::ResumeRows::default(),
            feedback: feedback::FeedbackLog::default(),
            proofs: proof_failure::Failures::default(),
        }
    }

    /// Read permissions from the live transport, including after a resync.
    /// Clients without separate session permissions use version checks alone.
    #[must_use]
    pub fn with_access(mut self, read_access: fn(&C) -> LinkAccess) -> Self {
        self.read_access = Some(read_access);
        if !self.writable() {
            self.cancel();
        }
        self
    }

    /// For transport maintenance, including advancing the official scenario clock.
    pub fn client_mut(&mut self) -> &mut C {
        &mut self.client
    }

    pub fn snapshot(&self) -> Option<&Snapshot> {
        self.state.as_ref().and_then(ScreenState::current)
    }

    fn access(&self) -> LinkAccess {
        self.access_grant().0
    }

    fn access_grant(&self) -> (LinkAccess, Weak<()>) {
        if !self.compatible || self.snapshot().is_none() {
            return (LinkAccess::ReadOnly, Weak::new());
        }
        self.peer_grant()
    }

    // The transport may revoke access without advancing the stream. Only the
    // link owns the grant, so a later restoration cannot revive queued input.
    fn peer_grant(&self) -> (LinkAccess, Weak<()>) {
        let access = self
            .read_access
            .map_or(LinkAccess::Operate { leased: true }, |read| {
                read(&self.client)
            });
        let mut grant = self
            .input_grant
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if grant.0 != access {
            *grant = (access, Arc::new(()));
        }
        (access, Arc::downgrade(&grant.1))
    }

    pub fn writable(&self) -> bool {
        matches!(self.access(), LinkAccess::Operate { .. })
    }

    /// Stop-only terminals can interrupt work without general write access.
    pub fn can_stop(&self) -> bool {
        self.access().permits(ActionKind::Stop)
    }

    // A read-only observation can retire the input grant between two polls.
    // Restoring write access must not restore a dialog from the old grant.
    fn pending_for(&self, grant: &Weak<()>) -> Option<&Pending> {
        let (issued, pending) = self.pending.as_ref()?;
        issued.ptr_eq(grant).then_some(pending)
    }

    pub fn challenge(&self) -> Option<&ConfirmChallenge> {
        self.pending_for(&self.access_grant().1)
            .map(|p| p.challenge.as_ref())
    }

    pub fn cancel(&mut self) {
        self.pending = None;
    }

    fn disconnect(&mut self) {
        self.state = None;
        self.compatible = false;
        self.contract_match = false;
        self.resume_rows = validate::ResumeRows::default();
        self.feedback = feedback::FeedbackLog::default();
        self.cancel();
    }

    /// Void every open confirmation and every input admitted so far. The access stays.
    fn retire_input(&mut self) {
        self.cancel();
        let grant = self
            .input_grant
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        grant.1 = Arc::new(());
    }

    fn receive<T>(&mut self, result: Result<T, ClientError>) -> Result<T, LinkError> {
        // A transport can revoke access without changing the event cursor.
        // Restoring it must never restore consent from the previous session state.
        if !self.writable() {
            self.cancel();
        }
        match result {
            Ok(value) => Ok(value),
            Err(ClientError::UnknownQuery(_)) => Err(LinkError::UnknownQuery),
            Err(e) => {
                self.disconnect();
                Err(if matches!(e, ClientError::Offline(_)) {
                    LinkError::Offline
                } else {
                    LinkError::Protocol
                })
            }
        }
    }

    /// A different major allows viewing only. Never retain the old cursor or a challenge
    /// across a new handshake, including one that fails midway.
    pub fn connect(&mut self) -> Result<Sync, LinkError> {
        self.disconnect();
        let reply = self.client.hello();
        let version = self.receive(reply)?;
        let reply = self.client.snapshot();
        let snapshot = self.receive(reply)?;
        if snapshot.engine.state == EngineState::Offline {
            return Err(LinkError::Offline);
        }
        self.compatible = same_major(&version, CONTRACT_VERSION)
            && same_major(&snapshot.contract_version, CONTRACT_VERSION);
        // Row references added after the contract was fixed require an exact match (§27.1).
        self.contract_match =
            version == CONTRACT_VERSION && snapshot.contract_version == CONTRACT_VERSION;
        self.proofs.reconnect(&snapshot);
        self.state = Some(ScreenState::new(snapshot));
        Ok(Sync::Snapshot)
    }

    pub fn poll(&mut self) -> Result<Sync, LinkError> {
        let seq = self.snapshot().ok_or(LinkError::Offline)?.seq;
        let reply = self.client.events(seq);
        let events = self.receive(reply)?;
        let state = self.state.as_mut().ok_or(LinkError::Offline)?;
        let stream = state.stream_id();
        for event in &events {
            if let Some((_, pending)) = &self.pending
                && state
                    .current()
                    .is_some_and(|s| pending.superseded(s, &event.body))
            {
                self.pending = None;
            }
            // Use the previous row version. A failed reduction reconnects and clears the binding.
            if let Some(snapshot) = state.current() {
                self.resume_rows.observe(snapshot, &event.body);
                self.proofs.observe(snapshot, &event.body);
            }
            match state.apply(&stream, event) {
                // A fresh snapshot replaces the whole batch, including its unused tail.
                Update::RequestSnapshot(_) => return self.connect(),
                Update::Ignored => continue,
                Update::Applied => {
                    // Recovery needs a new handshake. A later event in this batch
                    // cannot authorize input from the disconnected session.
                    if let UxEventBody::EngineHealth { engine } = &event.body
                        && engine.state == EngineState::Offline
                    {
                        self.disconnect();
                        return Err(LinkError::Offline);
                    }
                    if let UxEventBody::TodoUpsert { item } = &event.body {
                        self.proofs.remember(item);
                    }
                }
            }
            self.feedback.observe(&event.body);
            // A replaced or removed row invalidates its challenge immediately, even
            // when the same ID reappears later in this batch. Heartbeats do not.
            if let Some((_, pending)) = &self.pending
                && !state.current().is_some_and(|s| pending.current(s))
            {
                self.pending = None;
            }
        }
        Ok(Sync::Events(events.len()))
    }

    pub fn query(&mut self, name: &str, args: &Value) -> Result<Value, LinkError> {
        self.snapshot().ok_or(LinkError::Offline)?;
        if !QUERIES.contains(&name) {
            return Err(LinkError::UnknownQuery);
        }
        // A major mismatch disables writes, but does not downgrade the peer's queries.
        if name != "snapshot" && !matches!(self.peer_grant().0, LinkAccess::Operate { .. }) {
            self.cancel();
            return Err(LinkError::ReadOnly);
        }
        let reply = self.client.query(name, args);
        // As for an action, silence on a connection of its own says nothing about the
        // subscription.
        if matches!(reply, Err(ClientError::Offline(_))) {
            return self.receive(Ok(())).and(Err(LinkError::Late));
        }
        self.receive(reply)
    }

    // Missing queries leave the subscription intact. A bad reply invalidates it,
    // including any confirmation tied to the previous state.
    fn checked_query<T>(
        &mut self,
        name: &str,
        args: &Value,
        decode: impl FnOnce(Value) -> Option<T>,
    ) -> Result<T, LinkError> {
        let value = self.query(name, args)?;
        decode(value).ok_or_else(|| {
            self.disconnect();
            LinkError::Protocol
        })
    }

    /// Never derive a target or an operation from a displayed label. Confirmations are
    /// consumed only by the separate explicit Enter path.
    pub fn act(&mut self, request: &ActionRequest) -> Result<ActionResponse, LinkError> {
        self.act_from(request, None)
    }

    /// Emergency stop is independent of the selected row and any open dialog (§26.11).
    pub fn stop_all(&mut self, request_id: String) -> Result<ActionResponse, LinkError> {
        self.act(&ActionRequest {
            request_id,
            action: ActionKind::Stop,
            item_id: None,
            target: None,
            params: ActionParams::Stop {
                scope: "all".into(),
                target: None,
            },
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        })
    }

    // Bind a typed action to its unique matching row. Briefings can offer actions
    // independently of the todo board, including stricter confirmation policies.
    fn act_on(
        &mut self,
        request_id: String,
        target: TargetRef,
        params: ActionParams,
        menu: Option<&ActionSpec>,
    ) -> Result<ActionResponse, LinkError> {
        let request = self.request_on(request_id, target, params)?;
        self.act_from(&request, menu)
    }

    fn request_on(
        &self,
        request_id: String,
        target: TargetRef,
        params: ActionParams,
    ) -> Result<ActionRequest, LinkError> {
        let board = &self.snapshot().ok_or(LinkError::Offline)?.todo;
        let action = params.action();
        let mut rows = board.decide_now.iter().chain(&board.fyi).filter(|item| {
            item.target.as_ref() == Some(&target)
                && item.actions.iter().any(|spec| spec.action == Some(action))
        });
        let row = rows.next();
        if rows.next().is_some() {
            return Err(LinkError::InvalidAction);
        }
        Ok(ActionRequest {
            request_id,
            action,
            item_id: row.map(|item| item.item_id.clone()),
            target: Some(target),
            params,
            expect: Expect {
                snapshot_seq: None,
                item_version: row.map(|item| item.version),
                blueprint: None,
                merge_id: None,
            },
        })
    }

    fn act_from(
        &mut self,
        request: &ActionRequest,
        menu: Option<&ActionSpec>,
    ) -> Result<ActionResponse, LinkError> {
        self.act_checked(request, menu, None)
    }

    fn act_checked(
        &mut self,
        request: &ActionRequest,
        menu: Option<&ActionSpec>,
        screenshot: Option<&std::path::Path>,
    ) -> Result<ActionResponse, LinkError> {
        let current = self.snapshot().ok_or(LinkError::Offline)?;
        let (access, grant) = self.access_grant();
        if !access.permits(request.action) {
            self.cancel();
            return Err(LinkError::ReadOnly);
        }
        if request.request_id.trim().is_empty()
            || self.resume_rows.stale(request)
            || (request.action == ActionKind::ControlApply && !self.contract_match)
            || request.action == ActionKind::Confirm
            || (request.action == ActionKind::ProofOpen) != screenshot.is_some()
            || request.action != request.params.action()
            || request
                .expect
                .snapshot_seq
                .is_some_and(|seq| seq != current.seq)
        {
            return Err(LinkError::InvalidAction);
        }
        if let ActionParams::Stop { scope, target } = &request.params
            && scope == "all"
        {
            if target.is_some()
                || request.target.is_some()
                || request.item_id.is_some()
                || request.expect.item_version.is_some()
                || request.expect.blueprint.is_some()
                || request.expect.merge_id.is_some()
            {
                return Err(LinkError::InvalidAction);
            }
            // Do not leave a pre-stop resume challenge available for a later Enter.
            self.cancel();
            return self.send(request, Confirmation::Never, None);
        }
        if matches!(&request.params, ActionParams::ExitChoice { choice } if choice == "stop_all") {
            // Keep the exit's own permission and session checks before retiring consent.
            let confirmation = validate::check(current, request, menu)?;
            self.cancel();
            return self.send(request, confirmation, None);
        }
        if self.pending_for(&grant).is_some() {
            return Err(LinkError::InvalidAction);
        }
        let minimum = validate::check(current, request, menu)?;
        let confirmation = self.setting_confirmation(request, minimum)?;
        match &request.params {
            ActionParams::SkillsConfirm { .. } | ActionParams::SkillSetExcluded { .. } => {
                self.check_skills(request)?
            }
            ActionParams::Phase0Start { folder_choice, .. } => {
                self.check_start_folder(folder_choice)?
            }
            _ => {}
        }
        if let ActionParams::ProofRerun { bundle_id } | ActionParams::ProofFixCard { bundle_id } =
            &request.params
        {
            return self.send_proof_decision(request, bundle_id, confirmation);
        }
        if let Some(expected) = screenshot {
            let response = self.send(request, Confirmation::Never, None)?;
            if !screenshot::matches_file(&response, expected) {
                self.disconnect();
                return Err(LinkError::Protocol);
            }
            return Ok(response);
        }
        let feedback_goal = match &request.params {
            ActionParams::FeedbackSubmit { goal_id, .. } => Some(goal_id.as_str()),
            _ => None,
        };
        self.send(request, confirmation, feedback_goal)
    }

    /// Caller supplies the clock of this session. A failed or expired challenge is never replayed.
    pub fn confirm(
        &mut self,
        displayed_id: &str,
        request_id: String,
        now: f64,
    ) -> Result<ActionResponse, LinkError> {
        let (access, grant) = self.access_grant();
        if !matches!(access, LinkAccess::Operate { .. }) {
            self.cancel();
            return Err(LinkError::ReadOnly);
        }
        if request_id.trim().is_empty() {
            return Err(LinkError::InvalidAction);
        }
        if self
            .pending_for(&grant)
            .is_none_or(|p| p.challenge.challenge_id != displayed_id)
        {
            return Err(LinkError::NoConfirmation);
        }
        let (_, pending) = self.pending.take().ok_or(LinkError::NoConfirmation)?;
        let challenge = pending.challenge;
        if !now.is_finite() || now >= challenge.expires_at {
            return Err(LinkError::Expired);
        }
        self.send_with_grant(
            &ActionRequest {
                request_id,
                action: ActionKind::Confirm,
                item_id: None,
                target: None,
                params: ActionParams::Confirm {
                    challenge_id: challenge.challenge_id.clone(),
                },
                expect: Expect {
                    snapshot_seq: None,
                    item_version: None,
                    blueprint: None,
                    merge_id: None,
                },
            },
            Confirmation::Confirmed(challenge.op),
            pending.feedback_goal.as_deref(),
            Some(&grant),
        )
    }

    fn send(
        &mut self,
        request: &ActionRequest,
        confirmation: Confirmation,
        feedback_goal: Option<&str>,
    ) -> Result<ActionResponse, LinkError> {
        self.send_with_grant(request, confirmation, feedback_goal, None)
    }

    fn send_with_grant(
        &mut self,
        request: &ActionRequest,
        confirmation: Confirmation,
        feedback_goal: Option<&str>,
        issued: Option<&Weak<()>>,
    ) -> Result<ActionResponse, LinkError> {
        // Folder and settings checks can perform I/O after the initial access check.
        let (access, grant) = self.access_grant();
        if !access.permits(request.action) {
            return Err(LinkError::ReadOnly);
        }
        // A different lease can still permit writes, but cannot inherit consent.
        if issued.is_some_and(|old| !old.ptr_eq(&grant)) {
            return Err(LinkError::NoConfirmation);
        }
        let reply = match self.client.try_act(request) {
            Ok(reply) => reply,
            // Nothing was written. Consent is void all the same: only the person tries again.
            Err(ClientError::Offline(_)) if request.action != ActionKind::ExitChoice => {
                self.retire_input();
                return Err(LinkError::Late);
            }
            Err(e) => Err(e),
        };
        // An action has a connection of its own, so silence there says nothing about the
        // subscription: the next poll tells whether that is alive. A busy engine is no
        // different, because it can also say so after it started. Consent given before is
        // void as after a loss. An exit still ends its session.
        if request.action != ActionKind::ExitChoice && matches!(reply, Err(ClientError::Offline(_)))
        {
            self.retire_input();
            return Err(LinkError::NoAnswer);
        }
        let response = self.receive(reply)?;
        if response.request_id != request.request_id
            || matches!(&request.params, ActionParams::CliRecheck { harness } if !inspect::valid_recheck(harness, &response))
            || !confirmation.allows(&response)
            || (request.action != ActionKind::ProofOpen
                && matches!(
                    response.result,
                    Some(orch_contract::ActionResult::ProofFilePath { .. })
                ))
            || (response.status == ActionStatus::NeedsConfirm) != response.challenge.is_some()
            || response.challenge.as_ref().is_some_and(|c| {
                c.op != request.action
                    || c.op == ActionKind::Confirm
                    || !settings::valid_label(&request.params, &c.op_label)
                    || c.challenge_id.trim().is_empty()
                    || !c.expires_at.is_finite()
            })
            || !providers::valid_response(request, &response)
        {
            self.disconnect();
            return Err(LinkError::Protocol);
        }
        // A challenge has no receipt yet. Confirm returns the original action's result.
        if response.challenge.is_none()
            && let Some(goal_id) = feedback_goal
            && !self.feedback.acknowledge(goal_id, &response)
        {
            self.disconnect();
            return Err(LinkError::Protocol);
        }
        if response.status == ActionStatus::Stale {
            // `Offline` means that nothing was sent.
            self.connect().map_err(|e| match e {
                LinkError::Offline if request.action != ActionKind::ExitChoice => {
                    LinkError::NoAnswer
                }
                e => e,
            })?;
        } else if let Some(challenge) = &response.challenge {
            if !self.writable() || grant.strong_count() == 0 {
                return Err(LinkError::ReadOnly);
            }
            let current = self.snapshot().ok_or(LinkError::Offline)?;
            let pending = Pending::new(challenge.clone(), request, current, feedback_goal)?;
            self.pending = Some((grant, pending));
        }
        Ok(response)
    }
}
