//! Model changes use contract IDs and routes, never plan slugs or display labels (§27.14).
use super::{id_number, require_id, workflow::current_goal};
use orch_contract::{
    ActionParams as P, ActionRequest, CardKind, CardState, GoalModelOverride, ModelPreset,
    RoleRouteView, Snapshot, ids::Kind,
};

// An issued ID can be visible both in the plan and in the card table during launch.
pub(super) fn card_identity<'a>(
    s: &'a Snapshot,
    r: &ActionRequest,
    id: &str,
) -> Option<(CardKind, &'a str)> {
    // Requests must use the canonical spelling. Count aliases when checking
    // for duplicate owners in both the live table and the plan.
    let number = require_id(id, Kind::Card).ok()?;
    let matches = |value: &str| id_number(value, Kind::Card) == Some(number);
    let mut rows = s.cards.iter().filter(|c| matches(&c.card_id));
    let row = rows.next();
    if rows.next().is_some()
        || row.is_some_and(|c| {
            c.card_id != id || matches!(c.state, CardState::Merged | CardState::Cancelled)
        })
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
        .filter(|(_, c)| c.card_id.as_deref().is_some_and(matches));
    if let Some((session, card)) = planned.next() {
        if planned.next().is_some()
            || card.card_id.as_deref() != Some(id)
            || row.is_some_and(|c| c.goal_id != session.goal_id || c.kind != card.kind)
            || current_goal(s, r, &session.goal_id)? != session.phase
        {
            return None;
        }
        return Some((card.kind, &session.goal_id));
    }
    let card = row?;
    current_goal(s, r, &card.goal_id)?;
    Some((card.kind, &card.goal_id))
}

fn route<'a>(s: &'a Snapshot, role: &str) -> Option<&'a RoleRouteView> {
    let mut routes = s.orchestration.roles.iter().filter(|r| r.role == role);
    let route = routes.next()?;
    routes.next().is_none().then_some(route)
}

pub(super) fn identifier(id: &str) -> bool {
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
            let role = match card_identity(s, r, card_id).map(|(kind, _)| kind) {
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
