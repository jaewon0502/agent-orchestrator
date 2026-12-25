//! Which model works on a goal or a card (DESIGN.md §25.2 `w`, §25.4 `Space`): the lookup
//! `orchestration{goal_id, override?}` or `orchestration{card_id}` that shows what a choice comes
//! to before it is made, and `goal_set_models` and `card_set_model`, which take it. Both ask
//! [`crate::manager::chosen`], so nothing is taken that the lookup shows as impossible.

use orch_contract::ids::{Kind, parse_canonical_id};
use orch_contract::{
    ActionRequest, ActionResponse, GoalModelOverride, MessageKey, ModelPreset, OrchestrationView,
};
use orch_store::{Connection, StoreError, v4};
use serde_json::{Map, Value};

use super::{
    ErrorCode, WireError, bad_request_response, conflict_response, done_with_goal_effect, message,
    not_found_response, refused, refused_for,
};
use crate::manager::apply::applied_config;
use crate::manager::chosen::{self, Chosen};
use crate::manager::ports::Clock as _;
use crate::manager::runtime::WallClock;
use crate::phase0::blueprint::load_blueprint;
use crate::policy::control::ControlConfig;
use crate::policy::routes::VENDORS;
use crate::uxview::orchestration;

/// What `orchestration` is asked about, when it is not the settings alone.
enum About<'a> {
    Goal(&'a str, Option<GoalModelOverride>),
    Card(&'a str),
}

fn about(args: &Map<String, Value>) -> Option<About<'_>> {
    let id = |key, kind| {
        let id = args.get(key)?.as_str()?;
        parse_canonical_id(id, Some(kind)).ok().map(|_| id)
    };
    match (args.len(), args.get("override")) {
        (1, None) if args.contains_key("card_id") => Some(About::Card(id("card_id", Kind::Card)?)),
        (1, None) => Some(About::Goal(id("goal_id", Kind::Goal)?, None)),
        (2, Some(models)) => {
            let models = serde_json::from_value(models.clone()).ok()?;
            Some(About::Goal(id("goal_id", Kind::Goal)?, Some(models)))
        }
        _ => None,
    }
}

/// `view` with the roles as they are for the goal or the card in `args`.
pub(super) fn query(
    conn: &Connection,
    args: &Map<String, Value>,
    mut view: OrchestrationView,
) -> Result<OrchestrationView, WireError> {
    let about = about(args).ok_or_else(|| WireError::new(ErrorCode::BadRequest))?;
    let internal = |_: StoreError| WireError::new(ErrorCode::Internal);
    let gone = || WireError::new(ErrorCode::NotFound);
    let config = applied_config(conn).ok_or_else(gone)?;
    let now = WallClock.now();
    view.roles = match about {
        About::Card(id) => {
            let card = orchestration::of_card(conn, &config, id, now).map_err(internal)?;
            vec![card.ok_or_else(gone)?.1]
        }
        About::Goal(id, models) => {
            if v4::get_goal_v4_meta(conn, id).map_err(internal)?.is_none() {
                return Err(gone());
            }
            let (chosen, alone) = match models {
                None => (Chosen::of_goal(conn, id).map_err(internal)?, false),
                Some(models) if !fits(&config, &models) => {
                    return Err(WireError::new(ErrorCode::BadRequest));
                }
                Some(models) => {
                    let next = Chosen::settled(&config, models);
                    let alone = chosen::leaves_no_judge(conn, &config, id, &next);
                    (next, alone.map_err(internal)?)
                }
            };
            orchestration::of_goal(conn, &config, id, &chosen, alone, now).map_err(internal)?
        }
    };
    Ok(view)
}

/// Whether every company that `models` names is one the control files can name, and every route is
/// one of its role.
fn fits(config: &ControlConfig, models: &GoalModelOverride) -> bool {
    let vendors = &models.enabled_vendors;
    let once =
        |(i, v): (usize, &String)| !vendors[..i].contains(v) && VENDORS.contains(&v.as_str());
    !vendors.is_empty()
        && vendors.iter().enumerate().all(once)
        && models
            .role_pins
            .iter()
            .all(|(role, id)| config.role(role).iter().any(|o| o.id == *id))
        // Saving the limits spends no money instead (`U17`).
        && !(models.preset == ModelPreset::SaveLimit && models.allow_api)
}

fn malformed(req: &ActionRequest) -> bool {
    req.item_id.is_some() || req.expect.item_version.is_some() || req.expect.merge_id.is_some()
}

/// `card_set_model`: from its next attempt on the card goes to this route and to no other.
pub(super) fn set_card(
    conn: &mut Connection,
    req: &ActionRequest,
    card_id: &str,
    offering_id: &str,
    now: f64,
) -> Result<ActionResponse, ()> {
    if malformed(req) || parse_canonical_id(card_id, Some(Kind::Card)).is_err() {
        return Ok(bad_request_response(req));
    }
    if orch_store::user_version(conn).map_err(drop)? < 4 {
        return Ok(refused(req));
    }
    let Some(config) = applied_config(conn) else {
        return Ok(refused(req));
    };
    let found = orchestration::of_card(conn, &config, card_id, now).map_err(drop)?;
    let Some((card, routes)) = found else {
        let known = orch_store::read::get_card(conn, card_id).map_err(drop)?;
        return Ok(match known {
            Some(_) => conflict_response(req),
            None => not_found_response(req),
        });
    };
    if req.target.as_ref().is_some_and(|t| {
        (t.kind, t.id.as_str()) != (Kind::Card, card_id)
            && (t.kind, &t.id) != (Kind::Goal, &card.goal_id)
    }) || !routes.order.iter().any(|id| id == offering_id)
    {
        return Ok(bad_request_response(req));
    }
    if revised(conn, req, &card.goal_id)? {
        return Ok(crate::control::stale(req.request_id.clone()));
    }
    if let Some(skip) = routes
        .skipped
        .into_iter()
        .find(|s| s.offering_id == offering_id)
    {
        return Ok(refused_for(req, ErrorCode::Conflict, skip.reason));
    }
    orch_store::write(conn, |tx| match &card.slug {
        Some(slug) => v4::set_phase0_pin(tx, &card.goal_id, slug, Some(offering_id), now),
        None => v4::set_card_pinned_offering(tx, card_id, Some(offering_id), now).map(drop),
    })
    .map_err(drop)?;
    Ok(done_with_goal_effect(req, card.goal_id))
}

/// Whether no other model could judge what this route makes of the card, where one can now and the
/// person has not let one model do both (§8.4).
pub(super) fn unjudged(conn: &Connection, card_id: &str, route: &str) -> Result<bool, ()> {
    let card = chosen::subject(conn, card_id).map_err(drop)?;
    let Some((card, config)) = card.zip(applied_config(conn)) else {
        return Ok(false);
    };
    let options = chosen::options(conn, &config, &card).map_err(drop)?;
    Ok(options.iter().any(|(o, judged)| o.id == route && !judged))
}

/// `goal_set_models`: what runs goes on to its end, and every later step of the goal takes these.
pub(super) fn set_goal(
    conn: &mut Connection,
    req: &ActionRequest,
    goal_id: &str,
    models: &GoalModelOverride,
    now: f64,
) -> Result<ActionResponse, ()> {
    let other = |t: &orch_contract::TargetRef| t.kind != Kind::Goal || t.id != goal_id;
    if malformed(req)
        || parse_canonical_id(goal_id, Some(Kind::Goal)).is_err()
        || req.target.as_ref().is_some_and(other)
    {
        return Ok(bad_request_response(req));
    }
    if orch_store::user_version(conn).map_err(drop)? < 4 {
        return Ok(refused(req));
    }
    let Some(meta) = v4::get_goal_v4_meta(conn, goal_id).map_err(drop)? else {
        return Ok(not_found_response(req));
    };
    if matches!(
        meta.phase.as_str(),
        "cancelled" | "done" | "landed" | "seed_only"
    ) {
        return Ok(conflict_response(req));
    }
    if revised(conn, req, goal_id)? {
        return Ok(crate::control::stale(req.request_id.clone()));
    }
    let Some(config) = applied_config(conn) else {
        return Ok(refused(req));
    };
    if !fits(&config, models) {
        return Ok(bad_request_response(req));
    }
    let next = Chosen::settled(&config, models.clone());
    let views = orchestration::of_goal(conn, &config, goal_id, &next, false, now).map_err(drop)?;
    let pins = next.models().into_iter().flat_map(|m| &m.role_pins);
    let skipped = |(role, id): (&String, &String)| {
        let view = views.iter().find(|view| view.role == *role)?;
        let skip = view.skipped.iter().find(|s| s.offering_id == *id)?;
        Some(skip.reason.key)
    };
    let mut pins = pins.filter_map(skipped);
    let mut roles = config.routes.iter();
    let why = if models.allow_api {
        // The settings can name no route with a key yet, nor one of a free tier.
        Some(MessageKey::DisabledNoApiKey)
    } else if models.allow_free_tier {
        Some(MessageKey::DisabledNotAvailableYet)
    } else if let Some(why) = pins.next() {
        Some(why)
    } else if roles.any(|(role, _)| next.routes(&config, role).is_empty()) {
        Some(MessageKey::RouteSkipTurnedOff)
    } else if chosen::leaves_no_judge(conn, &config, goal_id, &next).map_err(drop)? {
        Some(MessageKey::DisabledSingleJudge)
    } else {
        None
    };
    if let Some(why) = why {
        return Ok(refused_for(req, ErrorCode::Conflict, message(why)));
    }
    let stored = serde_json::to_value(next.models()).map_err(drop)?;
    orch_store::write(conn, |tx| v4::set_goal_models(tx, goal_id, &stored, now)).map_err(drop)?;
    Ok(done_with_goal_effect(req, goal_id.to_owned()))
}

/// Whether the design that the request was made from is not the newest one any more.
fn revised(conn: &Connection, req: &ActionRequest, goal_id: &str) -> Result<bool, ()> {
    let Some(named) = &req.expect.blueprint else {
        return Ok(false);
    };
    let shown = load_blueprint(conn, goal_id, None).map_err(drop)?;
    Ok(shown.is_none_or(|b| {
        (b.goal_id.as_str(), b.version, &b.hash)
            != (named.goal_id.as_str(), named.version, &named.hash)
    }))
}
