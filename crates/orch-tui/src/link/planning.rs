//! Read planning evidence without confirming a revision or launching a goal (§27.5, §27.7).
use super::{EngineLink, LinkError, id_number, require_id};
use orch_client::EngineClient;
use orch_contract::{Blueprint, PlanPreview, ids::Kind};
use serde_json::json;
use std::collections::HashSet;

impl<C: EngineClient> EngineLink<C> {
    /// Request an exact revision or omit the selector for the engine's current one.
    pub fn blueprint(
        &mut self,
        goal_id: &str,
        version: Option<i64>,
    ) -> Result<Blueprint, LinkError> {
        require_id(goal_id, Kind::Goal)?;
        let mut args = json!({"goal_id":goal_id});
        if let Some(v) = version {
            if v <= 0 {
                return Err(LinkError::InvalidAction);
            }
            args["version"] = json!(v);
        }
        self.checked_query("blueprint", &args, |reply| {
            let bp = serde_json::from_value::<Blueprint>(reply).ok()?;
            (bp.goal_id == goal_id
                && bp.version > 0
                && version.is_none_or(|v| v == bp.version)
                && !bp.hash.trim().is_empty()
                && (bp.confirmed.is_none() || bp.violations.is_empty()))
            .then_some(bp)
        })
    }

    /// A rejected plan is still useful: preserve the engine's violations for review.
    pub fn plan(&mut self, goal_id: &str) -> Result<PlanPreview, LinkError> {
        let goal = require_id(goal_id, Kind::Goal)?;
        let plan = self.checked_query("plan", &json!({"goal_id":goal_id}), |reply| {
            let plan = serde_json::from_value::<PlanPreview>(reply).ok()?;
            (plan.review_rounds >= 0).then_some(plan)
        })?;

        // PlanPreview has no goal_id. Only issued card IDs can be checked against
        // the snapshot. Slugs and titles must never be used to infer a target.
        let mut issued = HashSet::new();
        let valid = plan
            .cards
            .iter()
            .filter_map(|card| card.card_id.as_deref())
            .all(|id| id_number(id, Kind::Card).is_some_and(|id| issued.insert(id)));
        let snapshot = self.snapshot().ok_or(LinkError::Offline)?;
        // An issued card can be in a preview before it appears in the card table.
        // Compare by number in both places so padding cannot hide another owner.
        let in_reply = |id: &str| id_number(id, Kind::Card).is_some_and(|n| issued.contains(&n));
        if !valid
            || snapshot.cards.iter().any(|card| {
                in_reply(&card.card_id) && id_number(&card.goal_id, Kind::Goal) != Some(goal)
            })
            || snapshot.phase0.iter().any(|session| {
                id_number(&session.goal_id, Kind::Goal) != Some(goal)
                    && session.plan.as_ref().is_some_and(|preview| {
                        preview
                            .cards
                            .iter()
                            .any(|c| c.card_id.as_deref().is_some_and(in_reply))
                    })
            })
        {
            self.disconnect();
            return Err(LinkError::Protocol);
        }
        Ok(plan)
    }
}
