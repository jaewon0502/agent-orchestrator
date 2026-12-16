//! A milestone proof signal precedes its failure row (§27.4–6). The row has no bundle ID.
use super::{Confirmation, EngineLink, LinkError, decisions, proof, validate};
use orch_client::EngineClient;
use orch_contract::{
    ActionParams, ActionRequest, ActionResponse, ActionStatus, BriefingScope, Milestone, Snapshot,
    TodoItem, TodoKind, Urgency, UxEventBody as Event, ids::Kind,
};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProofDecision {
    Rerun,
    FixCard,
}

struct Signal {
    bundle_id: String,
    milestone: Milestone,
    stage: Stage,
}

enum Stage {
    Ready,
    Bound(String, i64),
    Rerunning(String, i64),
}

/// Keyed by goal. A signal can bind one subsequent failure version, never an earlier row.
/// Historical queries, including queries after reconnect, cannot establish this association.
#[derive(Default)]
pub(super) struct Failures(HashMap<String, Signal>);

fn failed_goal(item: &TodoItem) -> Option<&str> {
    let target = item.target.as_ref()?;
    (item.kind == TodoKind::ProofFailed && target.kind == Kind::Goal).then_some(target.id.as_str())
}

impl Failures {
    pub(super) fn observe(&mut self, before: &Snapshot, event: &Event) {
        match event {
            Event::ProofReady {
                goal_id,
                milestone,
                card_id: None,
                bundle_id,
            } => {
                // Ready is not a failure verdict. A signal while a decision is open may
                // refer to a passing milestone. Only our own rerun can replace that row.
                let mut open = before
                    .todo
                    .decide_now
                    .iter()
                    .filter(|row| failed_goal(row) == Some(goal_id));
                let row = open.next();
                // Neither an unrelated nor a malformed signal changes a bound row, so the
                // association stays; a refreshed or removed row still drops it.
                if row.is_some()
                    && matches!(
                        self.0.get(goal_id),
                        Some(Signal {
                            stage: Stage::Bound(..),
                            ..
                        })
                    )
                {
                    return;
                }
                let prior = self.0.remove(goal_id);
                if !proof::valid_id(bundle_id) {
                    return;
                }
                if let Some(row) = row {
                    let Some(Signal {
                        stage: Stage::Rerunning(id, version),
                        milestone: old,
                        bundle_id: previous,
                    }) = prior
                    else {
                        return;
                    };
                    if open.next().is_some()
                        || row.item_id != id
                        || row.version != version
                        || old != *milestone
                        || previous == *bundle_id
                    {
                        return;
                    }
                }
                self.0.insert(
                    goal_id.clone(),
                    Signal {
                        bundle_id: bundle_id.clone(),
                        milestone: *milestone,
                        stage: Stage::Ready,
                    },
                );
            }
            Event::TodoUpsert { item } => {
                if let Some(previous) = validate::item(before, &item.item_id) {
                    if previous == item {
                        return;
                    }
                    if let Some(goal) = failed_goal(previous)
                        && (item.version <= previous.version || failed_goal(item) != Some(goal))
                    {
                        self.0.remove(goal);
                    }
                }
                if let Some(goal) = failed_goal(item)
                    && let Some(signal) = self.0.get_mut(goal)
                {
                    if item.urgency != Urgency::DecideNow
                        || !matches!(signal.stage, Stage::Ready)
                        || before.todo.decide_now.iter().any(|other| {
                            other.item_id != item.item_id && failed_goal(other) == Some(goal)
                        })
                    {
                        self.0.remove(goal);
                    } else {
                        signal.stage = Stage::Bound(item.item_id.clone(), item.version);
                    }
                }
            }
            Event::TodoRemoved { item_id } => {
                if let Some(goal) = validate::item(before, item_id).and_then(failed_goal) {
                    self.0.remove(goal);
                }
            }
            Event::M1PreviewReady { goal_id, .. }
            | Event::BriefingReady {
                goal_id: Some(goal_id),
                scope: BriefingScope::GoalDone,
                ..
            } => {
                self.0.remove(goal_id);
            }
            _ => {}
        }
    }
}

impl<C: EngineClient> EngineLink<C> {
    /// Only a live milestone event can identify the bundle for a decision (§26.4).
    pub fn failed_proof_id(&self, displayed: &TodoItem) -> Option<&str> {
        self.check_displayed(displayed).ok()?;
        let goal = failed_goal(displayed)?;
        let signal = self.proofs.0.get(goal)?;
        let Stage::Bound(id, version) = &signal.stage else {
            return None;
        };
        let snapshot = self.snapshot()?;
        (id == &displayed.item_id
            && *version == displayed.version
            && decisions::actionable(snapshot, displayed)
            && snapshot.goals.iter().any(|g| g.goal_id == goal))
        .then_some(signal.bundle_id.as_str())
    }

    pub fn decide_proof(
        &mut self,
        request_id: String,
        displayed: &TodoItem,
        bundle_id: &str,
        decision: ProofDecision,
    ) -> Result<ActionResponse, LinkError> {
        self.check_displayed(displayed)?;
        let bundle_id = bundle_id.to_owned();
        let params = match decision {
            ProofDecision::Rerun => ActionParams::ProofRerun { bundle_id },
            ProofDecision::FixCard => ActionParams::ProofFixCard { bundle_id },
        };
        self.act(&decisions::request(request_id, displayed, params))
    }

    // Both the typed helper and raw act() have already passed validate::check. Neither
    // may omit the row or use a different bundle, even with the current item version.
    pub(super) fn send_proof_decision(
        &mut self,
        request: &ActionRequest,
        bundle_id: &str,
        confirmation: Confirmation,
    ) -> Result<ActionResponse, LinkError> {
        let invalid = LinkError::InvalidAction;
        let row = validate::item(
            self.snapshot().ok_or(LinkError::Offline)?,
            request.item_id.as_deref().ok_or(invalid)?,
        )
        .ok_or(invalid)?;
        if request.expect.merge_id.is_some()
            || request.expect.blueprint.is_some()
            || self.failed_proof_id(row) != Some(bundle_id)
            || !matches!(confirmation, Confirmation::Optional)
            || row
                .actions
                .iter()
                .filter(|a| a.action == Some(request.action))
                .count()
                != 1
        {
            return Err(invalid);
        }
        let goal = failed_goal(row).ok_or(invalid)?.to_owned();
        let revision = Stage::Rerunning(row.item_id.clone(), row.version);
        let reply = self.send(request, Confirmation::Never, None)?;
        if matches!(reply.status, ActionStatus::Accepted | ActionStatus::Done)
            && let Some(signal) = self.proofs.0.get_mut(&goal)
        {
            if matches!(request.params, ActionParams::ProofRerun { .. }) {
                signal.stage = revision;
            } else {
                self.proofs.0.remove(&goal);
            }
        }
        Ok(reply)
    }
}
