//! Local checks against the last synchronized contract rows (§27.4–5).
//! The engine still validates the request against its own current state.
use super::{LinkError, workflow};
use orch_contract::{
    ActionParams as P, ActionRequest, ActionResponse, ActionSpec, ActionStatus, AnswerChoice,
    ConfirmChallenge, GoalPhase, Snapshot, TargetRef, TodoItem, TodoKind, UxEventBody as Event,
    ids::{Kind, parse_id},
};

/// Keep only the identity of the proposed change, not user input or model text.
pub(super) struct Pending {
    pub challenge: ConfirmChallenge,
    pub feedback_goal: Option<String>,
    item: Option<(String, i64, Option<TargetRef>)>,
    session_goal: Option<String>,
    landing_goal: Option<String>,
    undo: Option<(TargetRef, String)>,
}

impl Pending {
    pub fn new(
        challenge: ConfirmChallenge,
        request: &ActionRequest,
        s: &Snapshot,
        feedback_goal: Option<&str>,
    ) -> Result<Self, LinkError> {
        Ok(Self {
            challenge,
            feedback_goal: feedback_goal.map(str::to_owned),
            item: request
                .item_id
                .clone()
                .zip(request.expect.item_version)
                .map(|(id, version)| (id, version, request.target.clone())),
            session_goal: workflow::selected(s, request)?.map(|p| p.goal_id.clone()),
            landing_goal: match &request.params {
                P::LandingApply { goal_id, .. } => Some(goal_id.clone()),
                _ => None,
            },
            undo: undo_target(&request.params)?.zip(request.expect.merge_id.clone()),
        })
    }

    // Plans have no version. Compare before reducing an update without storing a second
    // copy of user text or plan contents. Countdown ticks and unrelated goals are harmless.
    pub fn superseded(&self, s: &Snapshot, event: &Event) -> bool {
        if let Some(id) = &self.session_goal {
            match event {
                Event::Phase0Update { session } if &session.goal_id == id => {
                    return s.phase0.iter().find(|p| &p.goal_id == id).is_none_or(|p| {
                        p.phase != session.phase
                            || p.blueprint != session.blueprint
                            || p.plan != session.plan
                            || p.failure != session.failure
                            || p.questions != session.questions
                    });
                }
                Event::GoalPhase { goal_id, .. } if goal_id == id => return true,
                Event::GoalUpsert { goal } if &goal.goal_id == id => {
                    return s
                        .phase0
                        .iter()
                        .any(|p| &p.goal_id == id && p.phase != goal.phase);
                }
                _ => {}
            }
        }
        if let Some(id) = &self.landing_goal {
            // The commit count, destination or completion report may have changed.
            return match event {
                Event::Landing { goal_id, .. }
                | Event::Merged { goal_id, .. }
                | Event::Undo { goal_id, .. }
                | Event::GoalPhase { goal_id, .. }
                | Event::BriefingReady {
                    goal_id: Some(goal_id),
                    ..
                } => id == goal_id,
                Event::GoalUpsert { goal } => id == &goal.goal_id && !s.goals.contains(goal),
                _ => false,
            };
        }
        match (&self.undo, event) {
            (
                Some((target, _)),
                Event::Merged {
                    goal_id, repo_id, ..
                },
            ) => {
                (target.kind == Kind::Goal && &target.id == goal_id)
                    || (target.kind == Kind::Repo && &target.id == repo_id)
            }
            (Some((_, id)), Event::Undo { merge_id, .. }) => id == merge_id,
            _ => false,
        }
    }

    pub fn current(&self, s: &Snapshot) -> bool {
        if let Some(goal_id) = &self.feedback_goal
            && !running(s, goal_id)
        {
            return false;
        }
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
        })
    }
}

fn running(s: &Snapshot, goal_id: &str) -> bool {
    s.goals
        .iter()
        .any(|g| g.goal_id == goal_id && g.phase == GoalPhase::Running)
}

fn items(s: &Snapshot) -> impl Iterator<Item = &TodoItem> {
    s.todo.decide_now.iter().chain(&s.todo.fyi)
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

fn undo_target(params: &P) -> Result<Option<TargetRef>, LinkError> {
    let P::UndoLastMerge { goal_id, repo_id } = params else {
        return Ok(None);
    };
    let (kind, id) = match (goal_id, repo_id) {
        (Some(id), None) => (Kind::Goal, id),
        (None, Some(id)) => (Kind::Repo, id),
        _ => return Err(LinkError::InvalidAction),
    };
    TargetRef::new(kind, id)
        .map(Some)
        .map_err(|_| LinkError::InvalidAction)
}

pub(super) fn check(
    s: &Snapshot,
    r: &ActionRequest,
    briefing: Option<&ActionSpec>,
) -> Result<Confirmation, LinkError> {
    let invalid = LinkError::InvalidAction;
    let session = workflow::selected(s, r)?;
    let undo = undo_target(&r.params)?;
    let subject = match &r.params {
        P::FeedbackSubmit { goal_id, .. } | P::LandingApply { goal_id, .. } => {
            Some((Kind::Goal, goal_id))
        }
        P::BriefingMarkRead { briefing_id } => Some((Kind::Briefing, briefing_id)),
        _ => None,
    };
    if let Some((kind, id)) = subject
        && (parse_id(id, Some(kind)).is_err()
            || r.target
                .as_ref()
                .is_some_and(|t| t.kind != kind || &t.id != id))
    {
        return Err(invalid);
    }
    let row = if let Some(id) = &r.item_id {
        let item = items(s).find(|i| &i.item_id == id).ok_or(invalid)?;
        if (subject.is_some() && item.target.is_none())
            || item.target != r.target
            || r.expect.item_version != Some(item.version)
        {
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
        let effective = r
            .target
            .as_ref()
            .or(undo.as_ref())
            .map(|t| (t.kind, &t.id))
            .or(subject)
            .or_else(|| session.map(|p| (Kind::Goal, &p.goal_id)));
        if r.expect.item_version.is_some()
            || items(s).any(|i| {
                (i.target == r.target || i.target.as_ref().map(|t| (t.kind, &t.id)) == effective)
                    && i.actions.iter().any(|a| a.action == Some(r.action))
            })
        {
            return Err(invalid);
        }
        None
    };

    let menu = workflow::check(s, r, session)?;
    let specs = [row.map(|(_, spec)| spec), menu, briefing];
    let valid = match &r.params {
        P::LandingApply { goal_id, target } => {
            let goal = s
                .goals
                .iter()
                .find(|g| g.goal_id == *goal_id)
                .ok_or(invalid)?;
            let offered = row.is_some_and(|(item, _)| item.kind == TodoKind::LandingPending);
            // An action without a target picker only offers the configured destination.
            let mut pickers = specs
                .iter()
                .flatten()
                .flat_map(|a| &a.params)
                .filter(|p| p.name == "target")
                .peekable();
            let available = if pickers.peek().is_none() {
                *target == goal.landing_target
            } else {
                pickers.all(|p| {
                    p.r#type == "choice" && p.choices.iter().any(|c| c.value == target.as_str())
                })
            };
            available
                && (offered || (row.is_none() && briefing.is_some()))
                && (matches!(goal.phase, GoalPhase::Briefing | GoalPhase::SeedOnly)
                    || (goal.phase == GoalPhase::Done && offered))
        }
        P::FeedbackSubmit { goal_id, text } => !text.trim().is_empty() && running(s, goal_id),
        P::BriefingMarkRead { .. } => {
            row.is_none_or(|(item, _)| item.kind == TodoKind::BriefingUnread)
        }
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
            let session = session.ok_or(invalid)?;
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
        P::OneWayApprove { card_id } | P::HoldAcceptReplan { card_id } => {
            row.is_some()
                && r.target
                    .as_ref()
                    .is_some_and(|t| t.kind == Kind::Card && t.id == *card_id)
        }
        P::ArenaPick { goal_id, .. } | P::ArenaDropGraft { goal_id } => {
            let (item, spec) = row.ok_or(invalid)?;
            if let P::ArenaPick { option, .. } = &r.params {
                let value = match option {
                    0 => "0",
                    1 => "1",
                    _ => return Err(invalid),
                };
                if !spec.params.iter().any(|p| {
                    p.name == "option"
                        && p.r#type == "choice"
                        && p.choices.iter().any(|c| c.value == value)
                }) {
                    return Err(invalid);
                }
            }
            item.kind == TodoKind::ArenaResult
                && item
                    .target
                    .as_ref()
                    .is_some_and(|t| t.kind == Kind::Goal && t.id == *goal_id)
                && s.goals.iter().any(|g| g.goal_id == *goal_id)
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
        P::UndoLastMerge { .. } => {
            (r.target.is_none() || r.target == undo)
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

    Ok(
        if r.action.always_human_only()
            || specs.iter().flatten().any(|a| a.human_only)
            || matches!(&r.params, P::Resume { scope, .. } if scope == "all")
            || matches!(&r.params, P::Se4Decide { decision, .. } if decision != "reject")
        {
            Confirmation::Human
        } else if specs.iter().flatten().any(|a| a.needs_confirm)
            || matches!(
                r.params,
                P::Se4Decide { .. }
                    | P::LandingApply { .. }
                    | P::UndoLastMerge { .. }
                    | P::BlueprintCancel {}
                    | P::ArenaPick { .. }
                    | P::ArenaDropGraft { .. }
            )
        {
            Confirmation::Required
        } else {
            Confirmation::Optional
        },
    )
}
