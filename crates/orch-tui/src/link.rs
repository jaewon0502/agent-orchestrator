//! Screen-side protocol driver. The client (real transport or scenario engine) owns I/O.
//! Call the synchronous methods from the engine task, not a terminal render callback.
use crate::state::{ScreenState, Update};
use orch_client::{ClientError, EngineClient, same_major};
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionResponse, ActionSpec, ActionStatus,
    CONTRACT_VERSION, ConfirmChallenge, Expect, QUERIES, Snapshot, TargetRef,
};
use serde_json::Value;

mod briefing;
mod decisions;
mod diagnosis;
mod feedback;
mod folder;
mod peek;
mod session;
mod settings;
mod validate;
mod watch;
mod workflow;

mod models;
mod providers;

pub use decisions::{PackageDecision, Se4Decision};
pub use diagnosis::Diagnosis;
pub use feedback::{FeedbackState, FeedbackUpdate};
pub use peek::LivePeek;
pub use session::ExitChoice;
use validate::{Confirmation, Pending};
pub use watch::{ForegroundFrame, ForegroundWatch};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkError {
    Offline,
    Protocol,
    UnknownQuery,
    ReadOnly,
    InvalidAction,
    NoConfirmation,
    Expired,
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
    read_access: Option<fn(&C) -> LinkAccess>,
    pending: Option<Pending>,
    feedback: feedback::FeedbackLog,
}

impl<C: EngineClient> EngineLink<C> {
    pub fn new(client: C) -> Self {
        Self {
            client,
            state: None,
            compatible: false,
            read_access: None,
            pending: None,
            feedback: feedback::FeedbackLog::default(),
        }
    }

    /// Read permissions from the live transport, including after a resync.
    /// Clients without separate session permissions use version checks alone.
    #[must_use]
    pub fn with_access(mut self, read_access: fn(&C) -> LinkAccess) -> Self {
        self.read_access = Some(read_access);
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
        if !self.compatible || self.snapshot().is_none() {
            return LinkAccess::ReadOnly;
        }
        self.peer_access()
    }

    fn peer_access(&self) -> LinkAccess {
        self.read_access
            .map_or(LinkAccess::Operate { leased: true }, |read| {
                read(&self.client)
            })
    }

    pub fn writable(&self) -> bool {
        matches!(self.access(), LinkAccess::Operate { .. })
    }

    /// Stop-only terminals can interrupt work without general write access.
    pub fn can_stop(&self) -> bool {
        self.access().permits(ActionKind::Stop)
    }

    pub fn challenge(&self) -> Option<&ConfirmChallenge> {
        self.pending.as_ref().map(|p| p.challenge.as_ref())
    }

    pub fn cancel(&mut self) {
        self.pending = None;
    }

    fn disconnect(&mut self) {
        self.state = None;
        self.compatible = false;
        self.feedback = feedback::FeedbackLog::default();
        self.cancel();
    }

    fn receive<T>(&mut self, result: Result<T, ClientError>) -> Result<T, LinkError> {
        // A transport can revoke access without changing the event cursor.
        // Restoring it must never restore consent from the previous session state.
        if self.pending.is_some() && !self.writable() {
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
        self.compatible = same_major(&version, CONTRACT_VERSION)
            && same_major(&snapshot.contract_version, CONTRACT_VERSION);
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
            if let Some(pending) = &self.pending
                && state
                    .current()
                    .is_some_and(|s| pending.superseded(s, &event.body))
            {
                self.pending = None;
            }
            if let Update::RequestSnapshot(_) = state.apply(&stream, event) {
                // A fresh snapshot replaces the whole batch, including its unused tail.
                return self.connect();
            }
            self.feedback.observe(&event.body);
            // A replaced or removed row invalidates its challenge immediately, even
            // when the same ID reappears later in this batch. Heartbeats do not.
            if let Some(pending) = &self.pending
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
        if name != "snapshot" && !matches!(self.peer_access(), LinkAccess::Operate { .. }) {
            self.cancel();
            return Err(LinkError::ReadOnly);
        }
        let reply = self.client.query(name, args);
        self.receive(reply)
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
        self.act_from(
            &ActionRequest {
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
            },
            menu,
        )
    }

    fn act_from(
        &mut self,
        request: &ActionRequest,
        menu: Option<&ActionSpec>,
    ) -> Result<ActionResponse, LinkError> {
        let current = self.snapshot().ok_or(LinkError::Offline)?;
        if !self.access().permits(request.action) {
            self.cancel();
            return Err(LinkError::ReadOnly);
        }
        if request.request_id.trim().is_empty()
            || request.action == ActionKind::Confirm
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
        if self.pending.is_some() {
            return Err(LinkError::InvalidAction);
        }
        let mut confirmation = validate::check(current, request, menu)?;
        if matches!(request.params, ActionParams::SettingsSet { .. }) {
            confirmation = self.setting_confirmation(request, confirmation)?;
        }
        if let ActionParams::Phase0Start { folder_choice, .. } = &request.params {
            self.check_start_folder(folder_choice)?;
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
        if !self.writable() {
            self.cancel();
            return Err(LinkError::ReadOnly);
        }
        if request_id.trim().is_empty() {
            return Err(LinkError::InvalidAction);
        }
        if self
            .challenge()
            .is_none_or(|c| c.challenge_id != displayed_id)
        {
            return Err(LinkError::NoConfirmation);
        }
        let pending = self.pending.take().ok_or(LinkError::NoConfirmation)?;
        let challenge = pending.challenge;
        if !now.is_finite() || now >= challenge.expires_at {
            return Err(LinkError::Expired);
        }
        self.send(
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
        )
    }

    fn send(
        &mut self,
        request: &ActionRequest,
        confirmation: Confirmation,
        feedback_goal: Option<&str>,
    ) -> Result<ActionResponse, LinkError> {
        // Folder and settings checks can perform I/O after the initial access check.
        if !self.access().permits(request.action) {
            return Err(LinkError::ReadOnly);
        }
        let reply = self.client.act(request);
        let response = self.receive(reply)?;
        if response.request_id != request.request_id
            || !confirmation.allows(&response)
            || (response.status == ActionStatus::NeedsConfirm) != response.challenge.is_some()
            || response.challenge.as_ref().is_some_and(|c| {
                c.op != request.action
                    || c.op == ActionKind::Confirm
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
            self.connect()?;
        } else if let Some(challenge) = &response.challenge {
            if !self.writable() {
                return Err(LinkError::ReadOnly);
            }
            let current = self.snapshot().ok_or(LinkError::Offline)?;
            self.pending = Some(Pending::new(
                challenge.clone(),
                request,
                current,
                feedback_goal,
            )?);
        }
        Ok(response)
    }
}
