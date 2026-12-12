//! Model changes use contract IDs and routes, never plan slugs or display labels (§27.14).
use super::workflow;
use orch_contract::{
    ActionParams as P, ActionRequest, CardKind, CardState, GoalModelOverride, GoalPhase,
    ModelPreset, RoleRouteView, Snapshot,
};

fn current_goal(s: &Snapshot, r: &ActionRequest, id: &str) -> Option<GoalPhase> {
    let mut goals = s.goals.iter().filter(|g| g.goal_id == id);
    let phase = goals.next()?.phase;
    if goals.next().is_some()
        || matches!(
            phase,
            GoalPhase::Cancelled | GoalPhase::Done | GoalPhase::Landed | GoalPhase::SeedOnly
        )
    {
        return None;
    }
    if let Some(revision) = &r.expect.blueprint {
        let mut sessions = s
            .phase0
            .iter()
            .filter(|p| p.goal_id == id && p.phase == phase);
        let bp = sessions.next()?.blueprint.as_ref()?;
        if sessions.next().is_some()
            || revision.goal_id != id
            || !workflow::matches_revision(bp, revision)
        {
            return None;
        }
    }
    Some(phase)
}

// An issued ID can be visible both in the plan and in the card table during launch.
fn card_kind(s: &Snapshot, r: &ActionRequest, id: &str) -> Option<CardKind> {
    let mut rows = s.cards.iter().filter(|c| c.card_id == id);
    let row = rows.next();
    if rows.next().is_some()
        || row.is_some_and(|c| matches!(c.state, CardState::Merged | CardState::Cancelled))
    {
        return None;
    }
    let mut planned = s
        .phase0
        .iter()
        .flat_map(|p| {
            p.plan
                .iter()
                .flat_map(|plan| &plan.cards)
                .map(move |c| (p, c))
        })
        .filter(|(_, c)| c.card_id.as_deref() == Some(id));
    if let Some((session, card)) = planned.next() {
        if planned.next().is_some()
            || row.is_some_and(|c| c.goal_id != session.goal_id || c.kind != card.kind)
            || current_goal(s, r, &session.goal_id)? != session.phase
        {
            return None;
        }
        return Some(card.kind);
    }
    let card = row?;
    current_goal(s, r, &card.goal_id)?;
    Some(card.kind)
}

fn route<'a>(s: &'a Snapshot, role: &str) -> Option<&'a RoleRouteView> {
    let mut routes = s.orchestration.roles.iter().filter(|r| r.role == role);
    let route = routes.next()?;
    routes.next().is_none().then_some(route)
}

fn identifier(id: &str) -> bool {
    !id.trim().is_empty() && !id.chars().any(char::is_control)
}

fn valid_override(s: &Snapshot, models: &GoalModelOverride) -> bool {
    // Saving quota excludes paid API use (U17). A diversity downgrade is a warning (U14).
    if models.preset == ModelPreset::SaveLimit && models.allow_api {
        return false;
    }
    let vendors = &models.enabled_vendors;
    vendors
        .iter()
        .enumerate()
        .all(|(i, v)| identifier(v) && !vendors[..i].contains(v))
        && models.role_pins.iter().all(|(role, offering)| {
            // A pin refers to configured order, including temporarily unavailable routes.
            identifier(role)
                && identifier(offering)
                && route(s, role).is_some_and(|r| r.order.contains(offering))
        })
}

pub(super) fn valid(s: &Snapshot, r: &ActionRequest) -> bool {
    if r.expect.merge_id.is_some() {
        return false;
    }
    match &r.params {
        P::CardSetModel {
            card_id,
            offering_id,
        } => {
            let role = match card_kind(s, r, card_id) {
                Some(CardKind::Build) => "build",
                Some(CardKind::Test) => "test",
                Some(CardKind::Chore) => "chore",
                Some(CardKind::Plan) => "plan",
                _ => return false,
            };
            identifier(offering_id)
                && route(s, role).is_some_and(|r| r.active.contains(offering_id))
        }
        P::GoalSetModels {
            goal_id,
            r#override,
        } => current_goal(s, r, goal_id).is_some() && valid_override(s, r#override),
        _ => false,
    }
}
