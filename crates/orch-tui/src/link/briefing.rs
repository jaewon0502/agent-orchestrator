//! Read historical briefings without acknowledging them on behalf of the user (§26.6).
use super::{EngineLink, LinkError, proof};
use orch_client::EngineClient;
use orch_contract::{
    ActionKind, ActionParams, ActionResponse, ActionSpec, Briefing, BriefingScope,
    LandingStateKind, LandingTarget, TargetRef,
    ids::{Kind, parse_id},
};
use serde_json::json;

// A past goal need not be in the current snapshot. Its identity must still be valid.
pub(super) fn valid_context(briefing: &Briefing) -> bool {
    briefing
        .goal_id
        .as_ref()
        .is_none_or(|id| parse_id(id, Some(Kind::Goal)).is_ok())
        && briefing
            .undo_merge_id
            .as_ref()
            .is_none_or(|id| parse_id(id, Some(Kind::Merge)).is_ok())
        && briefing.period_from <= briefing.period_to
        && (briefing.scope == BriefingScope::GoalDone || briefing.trusted_base.is_none())
        && super::insights::valid_lessons(&briefing.lessons)
        && briefing.proof.as_ref().is_none_or(|bundle| {
            proof::valid_bundle(bundle)
                && bundle.card_id.is_none()
                && briefing
                    .goal_id
                    .as_ref()
                    .is_none_or(|id| *id == bundle.goal_id)
        })
}

/// The briefing `id` from a raw reply, if it can be shown.
pub(crate) fn decode(reply: &serde_json::Value, id: &str) -> Option<Briefing> {
    let b = serde_json::from_value::<Briefing>(reply.clone()).ok()?;
    (b.briefing_id == id && valid_context(&b)).then_some(b)
}

impl<C: EngineClient> EngineLink<C> {
    /// Fetch only the requested briefing, including when the link is read-only.
    pub fn briefing(&mut self, id: &str) -> Result<Briefing, LinkError> {
        super::require_id(id, Kind::Briefing)?;
        self.checked_query("briefing", &json!({"briefing_id": id}), |reply| {
            decode(&reply, id)
        })
    }

    /// Acknowledge the displayed entry, preserving the current todo row when one exists.
    pub fn mark_briefing_read(
        &mut self,
        request_id: String,
        displayed: &Briefing,
    ) -> Result<ActionResponse, LinkError> {
        if !valid_context(displayed) {
            return Err(LinkError::InvalidAction);
        }
        let target = TargetRef::new(Kind::Briefing, &displayed.briefing_id)
            .map_err(|_| LinkError::InvalidAction)?;
        self.act_on(
            request_id,
            target,
            ActionParams::BriefingMarkRead {
                briefing_id: displayed.briefing_id.clone(),
            },
            None,
        )
    }

    fn completion_action<'b>(
        &self,
        displayed: &'b Briefing,
        action: ActionKind,
    ) -> Result<(&'b str, &'b ActionSpec), LinkError> {
        let invalid = LinkError::InvalidAction;
        let goal_id = displayed.goal_id.as_deref().ok_or(invalid)?;
        let snapshot = self.snapshot().ok_or(LinkError::Offline)?;
        if displayed.scope != BriefingScope::GoalDone
            || !valid_context(displayed)
            || parse_id(&displayed.briefing_id, Some(Kind::Briefing)).is_err()
            || !snapshot.goals.iter().any(|g| {
                g.goal_id == goal_id && g.briefing_id.as_ref() == Some(&displayed.briefing_id)
            })
        {
            return Err(invalid);
        }
        let mut actions = displayed
            .actions
            .iter()
            .filter(|a| a.action == Some(action));
        let spec = actions.next().ok_or(invalid)?;
        if actions.next().is_some() {
            return Err(invalid);
        }
        Ok((goal_id, spec))
    }

    /// Request a challenge for an option on the current goal's completion briefing.
    /// The engine owns all git operations. Only confirm() can accept the challenge.
    pub fn request_landing(
        &mut self,
        request_id: String,
        displayed: &Briefing,
        target: LandingTarget,
    ) -> Result<ActionResponse, LinkError> {
        let (goal_id, spec) = self.completion_action(displayed, ActionKind::LandingApply)?;
        if displayed.landing.as_ref().is_some_and(|l| {
            !matches!(
                l.state,
                LandingStateKind::NotLanded | LandingStateKind::Failed | LandingStateKind::Reverted
            )
        }) {
            return Err(LinkError::InvalidAction);
        }
        self.act_on(
            request_id,
            TargetRef::new(Kind::Goal, goal_id).map_err(|_| LinkError::InvalidAction)?,
            ActionParams::LandingApply {
                goal_id: goal_id.to_owned(),
                target,
                branch: None,
            },
            Some(spec),
        )
    }

    /// Ask for confirmation of the exact merge shown in the completion briefing (§25.6).
    pub fn request_undo_last_merge(
        &mut self,
        request_id: String,
        displayed: &Briefing,
    ) -> Result<ActionResponse, LinkError> {
        let (goal_id, spec) = self.completion_action(displayed, ActionKind::UndoLastMerge)?;
        let merge_id = displayed
            .undo_merge_id
            .as_ref()
            .ok_or(LinkError::InvalidAction)?;
        let mut request = self.request_on(
            request_id,
            TargetRef::new(Kind::Goal, goal_id).map_err(|_| LinkError::InvalidAction)?,
            ActionParams::UndoLastMerge {
                goal_id: Some(goal_id.to_owned()),
                repo_id: None,
            },
        )?;
        request.expect.merge_id = Some(merge_id.clone());
        self.act_from(&request, Some(spec))
    }
}
