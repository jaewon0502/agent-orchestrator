//! Read historical briefings without acknowledging them on behalf of the user (§26.6).
use super::{EngineLink, LinkError, proof};
use orch_client::EngineClient;
use orch_contract::{
    ActionKind, ActionParams, ActionResponse, Briefing, BriefingScope, LandingStateKind,
    LandingTarget, TargetRef,
    ids::{Kind, parse_id},
};
use serde_json::json;

// A past goal need not be in the current snapshot. Its identity must still be valid.
fn valid_context(briefing: &Briefing) -> bool {
    briefing
        .goal_id
        .as_ref()
        .is_none_or(|id| parse_id(id, Some(Kind::Goal)).is_ok())
        && briefing
            .undo_merge_id
            .as_ref()
            .is_none_or(|id| parse_id(id, Some(Kind::Merge)).is_ok())
        && briefing.proof.as_ref().is_none_or(|bundle| {
            proof::valid_bundle(bundle)
                && bundle.card_id.is_none()
                && briefing
                    .goal_id
                    .as_ref()
                    .is_none_or(|id| *id == bundle.goal_id)
        })
}

impl<C: EngineClient> EngineLink<C> {
    /// Fetch only the requested briefing, including when the link is read-only.
    pub fn briefing(&mut self, id: &str) -> Result<Briefing, LinkError> {
        parse_id(id, Some(Kind::Briefing)).map_err(|_| LinkError::InvalidAction)?;
        let reply = self.query("briefing", &json!({"briefing_id": id}))?;
        match serde_json::from_value::<Briefing>(reply) {
            Ok(b) if b.briefing_id == id && valid_context(&b) => Ok(b),
            _ => {
                self.disconnect();
                Err(LinkError::Protocol)
            }
        }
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

    /// Request a challenge for an option on the current goal's completion briefing.
    /// The engine owns all git operations. Only confirm() can accept the challenge.
    pub fn request_landing(
        &mut self,
        request_id: String,
        displayed: &Briefing,
        target: LandingTarget,
    ) -> Result<ActionResponse, LinkError> {
        let invalid = LinkError::InvalidAction;
        let goal_id = displayed.goal_id.as_deref().ok_or(invalid)?;
        let snapshot = self.snapshot().ok_or(LinkError::Offline)?;
        if displayed.scope != BriefingScope::GoalDone
            || !valid_context(displayed)
            || parse_id(&displayed.briefing_id, Some(Kind::Briefing)).is_err()
            || !snapshot.goals.iter().any(|g| {
                g.goal_id == goal_id && g.briefing_id.as_ref() == Some(&displayed.briefing_id)
            })
            || displayed.landing.as_ref().is_some_and(|l| {
                !matches!(
                    l.state,
                    LandingStateKind::NotLanded
                        | LandingStateKind::Failed
                        | LandingStateKind::Reverted
                )
            })
        {
            return Err(invalid);
        }
        let mut actions = displayed
            .actions
            .iter()
            .filter(|a| a.action == Some(ActionKind::LandingApply));
        let spec = actions.next().ok_or(invalid)?;
        if actions.next().is_some() {
            return Err(invalid);
        }
        self.act_on(
            request_id,
            TargetRef::new(Kind::Goal, goal_id).map_err(|_| invalid)?,
            ActionParams::LandingApply {
                goal_id: goal_id.to_owned(),
                target,
            },
            Some(spec),
        )
    }
}
