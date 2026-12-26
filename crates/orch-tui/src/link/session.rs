//! Foreground exit and recovery requests (§26.6–7, §27.5).
use super::{EngineLink, LinkError, validate::Confirmation};
use orch_client::EngineClient;
use orch_contract::{
    ActionParams, ActionRequest, ActionResponse, EngineState, Expect, GoalPhase, LeaseState,
    RecoveryBanner, RunMode, Snapshot,
    ids::{Kind, parse_id},
};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitChoice {
    Background,
    Pause,
    StopAll,
}

/// What a screen leaves behind when it closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Left {
    /// Nothing to ask about.
    Nothing,
    /// Goals that go on only with a choice.
    Goals(usize),
    /// Workers that a pause lets finish.
    Workers(i64),
}

/// A full stop leaves nothing, and a goal that is briefed only waits for its landing.
pub fn left(snapshot: &Snapshot) -> Left {
    let engine = &snapshot.engine;
    if snapshot.modes.run_mode != RunMode::Foreground
        || engine.stops.iter().any(|s| s.scope == "all")
    {
        return Left::Nothing;
    }
    // A stop for a changed repository has no reason: the contract has no word for it yet.
    let lets_finish = match engine.paused_reason.as_deref() {
        Some(reason) => reason == "human",
        None => engine.state == EngineState::Paused,
    };
    if lets_finish {
        return match snapshot.counters.running {
            0 => Left::Nothing,
            running => Left::Workers(running),
        };
    }
    let waits_or_ended = |phase| {
        matches!(
            phase,
            GoalPhase::Briefing
                | GoalPhase::Landed
                | GoalPhase::Done
                | GoalPhase::SeedOnly
                | GoalPhase::Cancelled
        )
    };
    let goals = snapshot.goals.iter();
    match goals.filter(|g| !waits_or_ended(g.phase)).count() {
        0 => Left::Nothing,
        count => Left::Goals(count),
    }
}

impl<C: EngineClient> EngineLink<C> {
    pub(super) fn snapshot_action(
        &mut self,
        request_id: String,
        params: ActionParams,
    ) -> Result<ActionResponse, LinkError> {
        let seq = self.snapshot().ok_or(LinkError::Offline)?.seq;
        self.act(&ActionRequest {
            request_id,
            action: params.action(),
            item_id: None,
            target: None,
            params,
            expect: Expect {
                snapshot_seq: Some(seq),
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        })
    }

    /// An explicit exit choice is distinct from the emergency stop and dropping a watch.
    pub fn exit_choice(
        &mut self,
        request_id: String,
        choice: ExitChoice,
    ) -> Result<ActionResponse, LinkError> {
        let choice = match choice {
            ExitChoice::Background => "background",
            ExitChoice::Pause => "pause",
            ExitChoice::StopAll => "stop_all",
        };
        self.snapshot_action(
            request_id,
            ActionParams::ExitChoice {
                choice: choice.into(),
            },
        )
    }

    /// A restart banner can describe work the engine has already resumed.
    /// Never infer a resume request from connecting or reading the banner.
    pub fn resume_interrupted(
        &mut self,
        request_id: String,
        displayed: &RecoveryBanner,
    ) -> Result<ActionResponse, LinkError> {
        if self.snapshot().ok_or(LinkError::Offline)?.recovery.as_ref() != Some(displayed) {
            return Err(LinkError::InvalidAction);
        }
        self.snapshot_action(
            request_id,
            ActionParams::RecoveryResume {
                goal_ids: displayed.goal_ids.clone(),
            },
        )
    }
}

fn recoverable(s: &Snapshot, ids: &[String]) -> bool {
    let Some(banner) = &s.recovery else {
        return false;
    };
    // A reconnect may already have acquired a lease. The pause reason must still
    // be lease loss, and a human stop always takes precedence.
    if s.engine.run_id != s.run_id
        || s.engine.state != EngineState::Paused
        || s.engine.paused_reason.as_deref() != Some("lease_lost")
        || !matches!(s.engine.lease, LeaseState::Lost | LeaseState::Held)
        || s.engine.stops.iter().any(|stop| stop.scope == "all")
        || banner.cause != "lease_lost"
        || ids.is_empty()
    {
        return false;
    }
    let mut seen = HashSet::new();
    ids.iter().all(|id| {
        let mut rows = s.goals.iter().filter(|goal| goal.goal_id == *id);
        parse_id(id, Some(Kind::Goal)).is_ok_and(|(_, n)| seen.insert(n))
            && banner.goal_ids.contains(id)
            && rows.next().is_some_and(|goal| {
                goal.interrupted
                    && matches!(
                        goal.phase,
                        GoalPhase::Preparing | GoalPhase::Launching | GoalPhase::Running
                    )
            })
            && rows.next().is_none()
    })
}

pub(super) fn check(s: &Snapshot, r: &ActionRequest) -> Result<Confirmation, LinkError> {
    if s.modes.run_mode != RunMode::Foreground
        || matches!(s.engine.state, EngineState::Offline | EngineState::Stopped)
        || r.item_id.is_some()
        || r.target.is_some()
        || r.expect.item_version.is_some()
        || r.expect.blueprint.is_some()
        || r.expect.merge_id.is_some()
    {
        return Err(LinkError::InvalidAction);
    }
    let valid = match &r.params {
        ActionParams::ExitChoice { choice } => {
            matches!(choice.as_str(), "background" | "pause" | "stop_all")
        }
        ActionParams::RecoveryResume { goal_ids } => recoverable(s, goal_ids),
        _ => false,
    };
    valid
        .then_some(Confirmation::Never)
        .ok_or(LinkError::InvalidAction)
}
