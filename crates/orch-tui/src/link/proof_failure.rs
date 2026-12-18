//! A failure row names its bundle. Older rows need a signal from this subscription (§27.4).
use super::{Confirmation, EngineLink, LinkError, decisions, proof, validate};
use orch_client::EngineClient;
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionResponse, ActionStatus, BriefingScope,
    CONTRACT_VERSION, Milestone, ProofFailedRef, Snapshot, TodoItem, TodoKind, Urgency,
    UxEventBody as Event, ids::Kind,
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

// A removed row can return during reordering. Its last reference is used only
// for comparison, never as a source of a bundle for a decision.
struct ProofRevision {
    version: i64,
    reference: Option<ProofFailedRef>,
    blocked: bool,
}

#[derive(Default)]
pub(super) struct Failures {
    // A signal can bind only a subsequent failure in the same subscription.
    signals: HashMap<String, Signal>,
    // Accepted or inconsistent versions stay blocked across reconnect and replay in a run.
    revisions: HashMap<String, ProofRevision>,
    run_id: String,
    contract_match: bool,
}

fn failed_goal(item: &TodoItem) -> Option<&str> {
    let target = item.target.as_ref()?;
    (item.kind == TodoKind::ProofFailed && target.kind == Kind::Goal).then_some(target.id.as_str())
}

impl Failures {
    pub(super) fn reconnect(&mut self, hello: &str, snapshot: &Snapshot) {
        self.signals.clear();
        self.contract_match =
            hello == CONTRACT_VERSION && snapshot.contract_version == CONTRACT_VERSION;
        if self.run_id != snapshot.run_id {
            self.revisions.clear();
            self.run_id.clone_from(&snapshot.run_id);
        }
        for row in snapshot.todo.decide_now.iter().chain(&snapshot.todo.fyi) {
            self.remember(row);
        }
    }

    pub(super) fn remember(&mut self, row: &TodoItem) {
        if failed_goal(row).is_none() {
            return;
        }
        if let Some(last) = self.revisions.get_mut(&row.item_id)
            && row.version <= last.version
        {
            // §27.4 requires a new version for a new bundle or milestone.
            // Replaying an older row must not replace a newer observation.
            if row.version == last.version && row.proof != last.reference {
                last.blocked = true;
            }
            return;
        }
        self.revisions.insert(
            row.item_id.clone(),
            ProofRevision {
                version: row.version,
                reference: row.proof.clone(),
                blocked: false,
            },
        );
    }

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
                        self.signals.get(goal_id),
                        Some(Signal {
                            stage: Stage::Bound(..),
                            ..
                        })
                    )
                {
                    return;
                }
                let prior = self.signals.remove(goal_id);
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
                self.signals.insert(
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
                        self.signals.remove(goal);
                    }
                }
                if let Some(goal) = failed_goal(item)
                    && let Some(signal) = self.signals.get_mut(goal)
                {
                    if item.proof.is_some()
                        || item.urgency != Urgency::DecideNow
                        || !matches!(signal.stage, Stage::Ready)
                        || before.todo.decide_now.iter().any(|other| {
                            other.item_id != item.item_id && failed_goal(other) == Some(goal)
                        })
                    {
                        self.signals.remove(goal);
                    } else {
                        signal.stage = Stage::Bound(item.item_id.clone(), item.version);
                    }
                }
            }
            Event::TodoRemoved { item_id } => {
                if let Some(goal) = validate::item(before, item_id).and_then(failed_goal) {
                    self.signals.remove(goal);
                }
            }
            Event::M1PreviewReady { goal_id, .. }
            | Event::BriefingReady {
                goal_id: Some(goal_id),
                scope: BriefingScope::GoalDone,
                ..
            } => {
                self.signals.remove(goal_id);
            }
            _ => {}
        }
    }
}

impl<C: EngineClient> EngineLink<C> {
    /// Prefer the current row even after reconnect. Only an absent ref allows a live signal.
    pub fn failed_proof_id(&self, displayed: &TodoItem) -> Option<&str> {
        let snapshot = self.snapshot()?;
        let row = validate::item(snapshot, &displayed.item_id)?;
        let goal = failed_goal(row)?;
        let revision = self.proofs.revisions.get(&row.item_id)?;
        if revision.blocked
            || row.version != revision.version
            || row != displayed
            || !decisions::actionable(snapshot, row)
            || !row.actions.iter().any(|a| {
                matches!(
                    a.action,
                    Some(ActionKind::ProofRerun | ActionKind::ProofFixCard)
                )
            })
            || !snapshot.goals.iter().any(|g| g.goal_id == goal)
        {
            return None;
        }
        if let Some(reference) = &row.proof {
            return (self.proofs.contract_match && proof::valid_id(&reference.bundle_id))
                .then_some(reference.bundle_id.as_str());
        }
        let signal = self.proofs.signals.get(goal)?;
        let Stage::Bound(id, version) = &signal.stage else {
            return None;
        };
        (id == &row.item_id && *version == row.version).then_some(signal.bundle_id.as_str())
    }

    // A current failure names a goal milestone, never a card candidate. Use the
    // same binding as a decision, including a live signal for pre-reference rows.
    pub(super) fn matches_failure(&self, bundle: &orch_contract::ProofBundle) -> bool {
        let Some(snapshot) = self.snapshot() else {
            return false;
        };
        snapshot.todo.decide_now.iter().all(|row| {
            let Some(goal) = failed_goal(row) else {
                return true;
            };
            if self.failed_proof_id(row) != Some(bundle.bundle_id.as_str()) {
                return true;
            }
            let milestone = match &row.proof {
                Some(reference) => Some(reference.milestone),
                None => self.proofs.signals.get(goal).map(|signal| signal.milestone),
            };
            bundle.card_id.is_none()
                && goal == bundle.goal_id
                && milestone == Some(bundle.milestone)
        })
    }

    pub fn decide_proof(
        &mut self,
        request_id: String,
        displayed: &TodoItem,
        bundle_id: &str,
        decision: ProofDecision,
    ) -> Result<ActionResponse, LinkError> {
        self.snapshot().ok_or(LinkError::Offline)?;
        // The caller's selection must still match the bundle on the synchronized row.
        let bundle_id = self
            .failed_proof_id(displayed)
            .filter(|current| *current == bundle_id)
            .ok_or(LinkError::InvalidAction)?
            .to_owned();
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
        let id = row.item_id.clone();
        let version = row.version;
        let reply = self.send(request, Confirmation::Never, None)?;
        if matches!(reply.status, ActionStatus::Accepted | ActionStatus::Done) {
            if let Some(revision) = self.proofs.revisions.get_mut(&id) {
                revision.blocked = true;
            }
            if matches!(request.params, ActionParams::ProofRerun { .. }) {
                if let Some(signal) = self.proofs.signals.get_mut(&goal) {
                    signal.stage = Stage::Rerunning(id, version);
                }
            } else {
                self.proofs.signals.remove(&goal);
            }
        }
        Ok(reply)
    }
}
