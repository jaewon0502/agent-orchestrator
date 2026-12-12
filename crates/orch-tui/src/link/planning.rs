//! Read planning evidence without confirming a revision or launching a goal (§27.5, §27.7).
use super::{EngineLink, LinkError};
use orch_client::EngineClient;
use orch_contract::{
    Blueprint, PlanPreview,
    ids::{Kind, parse_id},
};
use serde_json::json;
use std::collections::HashSet;

impl<C: EngineClient> EngineLink<C> {
    /// Request an exact revision or omit the selector for the engine's current one.
    pub fn blueprint(
        &mut self,
        goal_id: &str,
        version: Option<i64>,
    ) -> Result<Blueprint, LinkError> {
        parse_id(goal_id, Some(Kind::Goal)).map_err(|_| LinkError::InvalidAction)?;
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
        parse_id(goal_id, Some(Kind::Goal)).map_err(|_| LinkError::InvalidAction)?;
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
            .all(|id| parse_id(id, Some(Kind::Card)).is_ok_and(|id| issued.insert(id)));
        let snapshot = self.snapshot().ok_or(LinkError::Offline)?;
        if !valid
            || snapshot.cards.iter().any(|card| {
                card.goal_id != goal_id
                    && parse_id(&card.card_id, Some(Kind::Card))
                        .is_ok_and(|id| issued.contains(&id))
            })
        {
            self.disconnect();
            return Err(LinkError::Protocol);
        }
        Ok(plan)
    }
}
