//! Local checks against the last synchronized contract rows (§27.4–5).
//! The engine still validates the request against its own current state.
use super::LinkError;
use orch_contract::{
    ActionParams as P, ActionRequest, ActionResponse, ActionStatus, AnswerChoice, BlueprintRef,
    ConfirmChallenge, GoalPhase, Phase0Session, Snapshot, TargetRef, TodoItem, TodoKind, ids::Kind,
};

/// Keep only the identity of the proposed change, not user input or model text.
pub(super) struct Pending {
    pub challenge: ConfirmChallenge,
    item: Option<(String, i64, Option<TargetRef>)>,
    blueprint: Option<BlueprintRef>,
}

impl Pending {
    pub fn new(challenge: ConfirmChallenge, request: &ActionRequest) -> Self {
        Self {
            challenge,
            item: request
                .item_id
                .clone()
                .zip(request.expect.item_version)
                .map(|(id, version)| (id, version, request.target.clone())),
            blueprint: request.expect.blueprint.clone(),
        }
    }

    pub fn current(&self, s: &Snapshot) -> bool {
        self.item.as_ref().is_none_or(|(id, version, target)| {
            items(s).any(|i| {
                i.item_id == *id
                    && i.version == *version
                    && i.target == *target
                    && i.actions.iter().any(|a| {
                        a.action == Some(self.challenge.op)
                            && (!a.human_only || self.challenge.human_only)
                    })
            })
        }) && self
            .blueprint
            .as_ref()
            .is_none_or(|b| current_blueprint(s, b))
    }
}

fn items(s: &Snapshot) -> impl Iterator<Item = &TodoItem> {
    s.todo.decide_now.iter().chain(&s.todo.fyi)
}

fn current_blueprint(s: &Snapshot, b: &BlueprintRef) -> bool {
    !b.hash.trim().is_empty()
        && s.phase0.iter().any(|p| {
            p.phase == GoalPhase::Blueprint
                && p.goal_id == b.goal_id
                && p.blueprint.as_ref().is_some_and(|current| {
                    current.goal_id == b.goal_id
                        && current.version == b.version
                        && current.hash == b.hash
                })
        })
}

#[derive(Clone, Copy)]
pub(super) enum Confirmation {
    Optional,
    Required,
    Human,
}

impl Confirmation {
    pub(super) fn allows(self, reply: &ActionResponse) -> bool {
        match reply.status {
            ActionStatus::Done | ActionStatus::Accepted => matches!(self, Self::Optional),
            ActionStatus::NeedsConfirm => reply
                .challenge
                .as_ref()
                .is_some_and(|c| c.human_only || !matches!(self, Self::Human)),
            // Rejections and stale replies never require a confirmation.
            _ => true,
        }
    }
}

pub(super) fn check(s: &Snapshot, r: &ActionRequest) -> Result<Confirmation, LinkError> {
    let invalid = LinkError::InvalidAction;
    let row = if let Some(id) = &r.item_id {
        let item = items(s).find(|i| &i.item_id == id).ok_or(invalid)?;
        if item.target != r.target || r.expect.item_version != Some(item.version) {
            return Err(invalid);
        }
        let spec = item
            .actions
            .iter()
            .find(|a| a.action == Some(r.action))
            .ok_or(invalid)?;
        Some((item, spec))
    } else {
        // Omitting the row must not bypass its version or confirmation requirements.
        if r.expect.item_version.is_some()
            || items(s).any(|i| {
                i.target == r.target && i.actions.iter().any(|a| a.action == Some(r.action))
            })
        {
            return Err(invalid);
        }
        None
    };

    let valid = match &r.params {
        P::Phase0Start {
            text,
            folder_choice,
            ..
        } => {
            !text.trim().is_empty()
                && matches!(folder_choice.as_str(), "here" | "subdir" | "git_init")
        }
        P::Phase0Answer {
            question_id,
            choice,
            free_text,
        } => {
            let session = questioning(s, r).ok_or(invalid)?;
            let q = session
                .questions
                .iter()
                .find(|q| q.question_id == *question_id)
                .ok_or(invalid)?;
            let option = |n| free_text.is_none() && q.options.iter().any(|o| o.n == n);
            match choice {
                AnswerChoice::Opt1 => option(1),
                AnswerChoice::Opt2 => option(2),
                AnswerChoice::Opt3 => option(3),
                AnswerChoice::AiDecide => free_text.is_none(),
                AnswerChoice::Free => free_text.as_ref().is_some_and(|t| !t.trim().is_empty()),
                _ => false,
            }
        }
        P::Phase0QuestionsDone {} => questioning(s, r).is_some(),
        P::BlueprintConfirm {} => {
            let b = r.expect.blueprint.as_ref().ok_or(invalid)?;
            matches_goal(r, &b.goal_id) && current_blueprint(s, b)
        }
        P::OneWayApprove { card_id } | P::HoldAcceptReplan { card_id } => {
            row.is_some()
                && r.target
                    .as_ref()
                    .is_some_and(|t| t.kind == Kind::Card && t.id == *card_id)
        }
        P::Se4Decide { item_id, decision } => {
            let (item, _) = row.ok_or(invalid)?;
            item_id == &item.item_id
                && matches!(
                    (item.kind, decision.as_str()),
                    (TodoKind::Se4Approval, "approve" | "reject")
                        | (TodoKind::Se4Unknown, "done" | "not_done")
                )
        }
        P::UndoLastMerge { goal_id, repo_id } => {
            let (kind, id) = match (goal_id, repo_id) {
                (Some(id), None) => (Kind::Goal, id),
                (None, Some(id)) => (Kind::Repo, id),
                _ => return Err(invalid),
            };
            !id.trim().is_empty()
                && r.target
                    .as_ref()
                    .is_none_or(|t| t.kind == kind && t.id == *id)
                && r.expect
                    .merge_id
                    .as_ref()
                    .is_some_and(|id| !id.trim().is_empty())
        }
        _ => true,
    };
    if !valid {
        return Err(invalid);
    }

    let spec = row.map(|(_, spec)| spec);
    Ok(
        if r.action.always_human_only()
            || spec.is_some_and(|a| a.human_only)
            || matches!(&r.params, P::Resume { scope, .. } if scope == "all")
            || matches!(&r.params, P::Se4Decide { decision, .. } if decision != "reject")
        {
            Confirmation::Human
        } else if spec.is_some_and(|a| a.needs_confirm)
            || matches!(r.params, P::Se4Decide { .. } | P::UndoLastMerge { .. })
        {
            Confirmation::Required
        } else {
            Confirmation::Optional
        },
    )
}

fn matches_goal(r: &ActionRequest, id: &str) -> bool {
    r.target
        .as_ref()
        .is_none_or(|t| t.kind == Kind::Goal && t.id == id)
}

// Question numbers repeat across goals. Never guess which session owns an untargeted answer.
fn questioning<'a>(s: &'a Snapshot, r: &ActionRequest) -> Option<&'a Phase0Session> {
    let mut sessions = s
        .phase0
        .iter()
        .filter(|p| p.phase == GoalPhase::Questioning && matches_goal(r, &p.goal_id));
    let first = sessions.next()?;
    sessions.next().is_none().then_some(first)
}
