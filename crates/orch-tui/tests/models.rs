//! Exercise §27.14 through the public action boundary. The base scenario supplies
//! running cards and a second goal's launch preview, but no model-change replies.
use orch_contract::{
    ActionParams as P, ActionRequest, ActionStatus, BlueprintRef, CardKind, CardState, Expect,
    GoalModelOverride, GoalPhase, ModelPreset, Snapshot, TargetRef, ids::Kind,
};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkError};
use serde_json::json;

fn snapshot() -> Snapshot {
    let mut s = MockEngine::load("home_metric_isolation_weak")
        .unwrap()
        .scenario_start();
    // The Mock derives quota rows on load. This fixture does not replay quota.
    s.limits.clear();
    s
}

fn connected(snapshot: &Snapshot) -> EngineLink<MockEngine> {
    let scenario = json!({"about":"Model changes","snapshot":snapshot,"responses":[
        {"match":{"action":"card_set_model"},"response":{"request_id":"","status":"done"}},
        {"match":{"action":"goal_set_models"},"response":{"request_id":"","status":"done"}}
    ]});
    let mut link = EngineLink::new(MockEngine::from_json(&scenario.to_string()).unwrap());
    link.connect().unwrap();
    link
}

fn request(params: P) -> ActionRequest {
    ActionRequest {
        request_id: params.action().as_str().into(),
        action: params.action(),
        item_id: None,
        target: None,
        params,
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    }
}

fn card(id: &str, offering: &str) -> ActionRequest {
    request(P::CardSetModel {
        card_id: id.into(),
        offering_id: offering.into(),
    })
}

fn goal(id: &str, models: GoalModelOverride) -> ActionRequest {
    request(P::GoalSetModels {
        goal_id: id.into(),
        r#override: models,
    })
}

fn models() -> GoalModelOverride {
    GoalModelOverride {
        preset: ModelPreset::Balanced,
        enabled_vendors: vec!["anthropic".into(), "google".into()],
        allow_api: false,
        allow_free_tier: true,
        role_pins: Default::default(),
        auto_adjusted: vec![],
        downgraded_same_vendor: false,
    }
}

#[test]
fn card_change_requires_a_current_card_and_its_own_active_role() {
    let mut link = connected(&snapshot());
    let mut wrong = card("C00034", "claude-build");
    wrong.target = Some(TargetRef::new(Kind::Card, "C00035").unwrap());
    for invalid in [
        wrong,
        card("C00991", "claude-build"),
        card("C00031", "claude-build"), // merged
        card("C00034", "claude-test"),
        card("C00034", " "),
        card("C00034", "unknown"),
    ] {
        assert_eq!(link.act(&invalid), Err(LinkError::InvalidAction));
    }
    let good = card("C00034", "claude-build");
    assert_eq!(link.act(&good).unwrap().status, ActionStatus::Done);
    assert_eq!(link.client_mut().requests(), &[good]);
}

#[test]
fn preview_requires_an_issued_id_and_rejects_ambiguous_ownership() {
    let mut s = snapshot();
    let change = card("C00991", "agy-test");
    let mut link = connected(&s);
    let slug = &s.phase0[0].plan.as_ref().unwrap().cards[0].slug;
    assert_eq!(
        link.act(&card(slug, "agy-test")),
        Err(LinkError::InvalidAction)
    );
    assert_eq!(link.act(&change), Err(LinkError::InvalidAction));
    assert!(link.client_mut().requests().is_empty());

    s.phase0[0].plan.as_mut().unwrap().cards[0].card_id = Some("C00991".into());
    let mut link = connected(&s);
    assert_eq!(link.act(&change).unwrap().status, ActionStatus::Done);

    s.phase0[0].plan.as_mut().unwrap().cards[0].card_id = Some("C00036".into());
    let mut link = connected(&s);
    assert_eq!(
        link.act(&card("C00036", "agy-test")),
        Err(LinkError::InvalidAction)
    );
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn a_padded_preview_id_cannot_hide_a_different_card_owner() {
    let mut s = snapshot();
    // Both are build cards, so the role alone cannot distinguish G1 from G2.
    let planned = s.phase0[0]
        .plan
        .as_mut()
        .unwrap()
        .cards
        .iter_mut()
        .find(|c| c.kind == CardKind::Build)
        .unwrap();
    planned.card_id = Some("C000034".into());
    let mut link = connected(&s);
    for id in ["C00034", "C000034"] {
        assert_eq!(
            link.act(&card(id, "claude-build")),
            Err(LinkError::InvalidAction),
            "{id}"
        );
    }
    assert!(link.client_mut().requests().is_empty());
    assert!(link.snapshot().is_some());
    let other = card("C00032", "claude-build");
    assert_eq!(link.act(&other).unwrap().status, ActionStatus::Done);
    assert_eq!(link.client_mut().requests(), &[other]);
}

#[test]
fn cancelled_duplicate_and_conflicting_card_rows_cannot_select_a_model() {
    let mut s = snapshot();
    let reject = |s: &Snapshot, req: &ActionRequest| {
        let mut link = connected(s);
        assert_eq!(link.act(req), Err(LinkError::InvalidAction));
        assert!(link.client_mut().requests().is_empty());
    };
    let index = s.cards.iter().position(|c| c.card_id == "C00034").unwrap();
    let current = card("C00034", "claude-build");
    let mut cancelled = s.clone();
    cancelled.cards[index].state = CardState::Cancelled;
    reject(&cancelled, &current);
    let mut duplicate = s.clone();
    duplicate.cards.push(s.cards[index].clone());
    reject(&duplicate, &current);
    duplicate.cards.last_mut().unwrap().card_id = "C000034".into();
    reject(&duplicate, &current);
    let mut padded = s.clone();
    padded.cards[index].card_id = "C000034".into();
    reject(&padded, &card("C000034", "claude-build"));
    reject(&padded, &current);

    let preview = card("C00991", "agy-test");
    let planned = &mut s.phase0[0].plan.as_mut().unwrap().cards;
    planned[0].card_id = Some("C00991".into());
    planned.push(planned[0].clone());
    reject(&s, &preview);
    s.phase0[0].plan.as_mut().unwrap().cards.pop();
    // The row and the plan now agree on the goal and ID, but not the role.
    s.cards[index].card_id = "C00991".into();
    s.cards[index].goal_id = s.phase0[0].goal_id.clone();
    reject(&s, &preview);
    s.cards[index].kind = CardKind::Test;
    assert_eq!(
        connected(&s).act(&preview).unwrap().status,
        ActionStatus::Done
    );
}

#[test]
fn model_changes_reject_unrelated_merges_and_stale_card_revisions() {
    let mut s = snapshot();
    s.phase0[0].plan.as_mut().unwrap().cards[0].card_id = Some("C00991".into());
    let bp = s.phase0[0].blueprint.as_ref().unwrap();
    let mut planned = card("C00991", "agy-test");
    let running = card("C00032", "claude-build");
    let mut link = connected(&s);
    for (mut req, goal_id) in [
        (planned.clone(), bp.goal_id.as_str()),
        (running.clone(), "G1"),
    ] {
        req.expect.blueprint = Some(BlueprintRef {
            goal_id: goal_id.into(),
            version: bp.version,
            hash: "stale".into(),
        });
        assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
    }
    for mut req in [planned.clone(), running.clone(), goal("G1", models())] {
        req.expect.merge_id = Some("M1".into());
        assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
    }
    assert!(link.client_mut().requests().is_empty());
    planned.expect.blueprint = Some(BlueprintRef {
        goal_id: bp.goal_id.clone(),
        version: bp.version,
        hash: bp.hash.clone(),
    });
    assert_eq!(link.act(&planned).unwrap().status, ActionStatus::Done);
    assert_eq!(
        connected(&s).act(&running).unwrap().status,
        ActionStatus::Done
    );
}

#[test]
fn model_confirmation_tracks_the_selected_card_plan_and_goal() {
    let mut s = snapshot();
    s.phase0[0].plan.as_mut().unwrap().cards[0].card_id = Some("C00991".into());
    let mut revised = s.phase0[0].clone();
    revised.plan.as_mut().unwrap().cards.remove(0);
    let mut cancelled = s
        .cards
        .iter()
        .find(|card| card.card_id == "C00032")
        .unwrap()
        .clone();
    cancelled.state = CardState::Cancelled;
    let active = card("C00032", "claude-build");
    let planned = |id: &str| {
        let mut session = s.phase0[0].clone();
        session.plan.as_mut().unwrap().cards[1].card_id = Some(id.into());
        json!({"kind":"phase0_update","session":session})
    };
    let mut alias = s
        .cards
        .iter()
        .find(|c| c.card_id == "C00032")
        .unwrap()
        .clone();
    alias.card_id = "C000032".into();
    let cancel_goal =
        json!({"kind":"goal_phase","goal_id":"G1","prev":"running","phase":"cancelled"});
    let removed = json!({"kind":"card_removed","card_id":"C00032"});
    for (req, event, retained) in [
        (active.clone(), planned("C00032"), false),
        (active.clone(), planned("C000032"), false),
        (active.clone(), planned("C00992"), true),
        (
            active.clone(),
            json!({"kind":"card_upsert","card":alias}),
            false,
        ),
        (active.clone(), removed.clone(), false),
        (
            active.clone(),
            json!({"kind":"card_upsert","card":cancelled}),
            false,
        ),
        (active.clone(), cancel_goal.clone(), false),
        (goal("G1", models()), cancel_goal, false),
        (
            card("C00991", "agy-test"),
            json!({"kind":"phase0_update","session":revised}),
            false,
        ),
        (
            active,
            json!({"kind":"card_removed","card_id":"C00035"}),
            true,
        ),
        (goal("G1", models()), removed, true),
    ] {
        let data = json!({"about":"Model target changed","snapshot":s,"responses":[
            {"match":{"action":req.action},"response":{"request_id":"","status":"needs_confirm",
                "challenge":{"challenge_id":"choice","op":req.action,"human_only":false,
                    "op_label":{"key":format!("action.{}.label",req.action.as_str())},"expires_at":s.at+60.0}},
             "events":[event]},
            {"match":{"action":"confirm"},"response":{"request_id":"","status":"done"}}
        ]});
        let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
        link.connect().unwrap();
        assert_eq!(link.act(&req).unwrap().status, ActionStatus::NeedsConfirm);
        assert_eq!(link.poll().unwrap(), orch_tui::link::Sync::Events(1));
        let result = link.confirm("choice", "ack".into(), s.at);
        if retained {
            assert_eq!(result.unwrap().status, ActionStatus::Done);
        } else {
            assert_eq!(result, Err(LinkError::NoConfirmation));
            assert_eq!(link.client_mut().requests(), &[req]);
        }
    }
}

#[test]
fn plan_and_chore_cards_use_their_own_routes() {
    let mut s = snapshot();
    let mut chore = s
        .orchestration
        .roles
        .iter()
        .find(|r| r.role == "build")
        .unwrap()
        .clone();
    chore.role = "chore".into();
    chore.active = vec!["claude-chore".into()];
    chore.order.clone_from(&chore.active);
    chore.models.truncate(1);
    s.orchestration.roles.push(chore);
    for (kind, offering) in [
        (CardKind::Plan, "claude-plan"),
        (CardKind::Chore, "claude-chore"),
    ] {
        s.cards
            .iter_mut()
            .find(|c| c.card_id == "C00034")
            .unwrap()
            .kind = kind;
        let mut link = connected(&s);
        assert_eq!(
            link.act(&card("C00034", "claude-build")),
            Err(LinkError::InvalidAction)
        );
        let req = card("C00034", offering);
        assert_eq!(link.act(&req).unwrap().status, ActionStatus::Done);
        assert_eq!(link.client_mut().requests(), &[req]);
    }
}

#[test]
fn configured_pin_and_active_card_choice_have_different_scopes() {
    let mut s = snapshot();
    let build = s
        .orchestration
        .roles
        .iter_mut()
        .find(|r| r.role == "build")
        .unwrap();
    let id = build.active.pop().unwrap();
    build.models.pop().unwrap();
    let mut link = connected(&s);
    assert_eq!(
        link.act(&card("C00034", &id)),
        Err(LinkError::InvalidAction)
    );
    let mut setting = models();
    setting.role_pins.insert("build".into(), id);
    setting.downgraded_same_vendor = true;
    let good = goal("G1", setting);
    assert_eq!(link.act(&good).unwrap().status, ActionStatus::Done);
    assert_eq!(link.client_mut().requests(), &[good]);
}

#[test]
fn invalid_goal_override_never_reaches_the_engine() {
    let mut link = connected(&snapshot());
    let mut wrong = goal("G1", models());
    wrong.target = Some(TargetRef::new(Kind::Goal, "G3").unwrap());
    let mut bad_pin = models();
    bad_pin
        .role_pins
        .insert("test".into(), "claude-build".into());
    let mut empty_vendor = models();
    empty_vendor.enabled_vendors.push(" ".into());
    let mut repeated_vendor = models();
    repeated_vendor.enabled_vendors.push("anthropic".into());
    let mut paid = models();
    paid.preset = ModelPreset::SaveLimit;
    paid.allow_api = true;
    for invalid in [
        wrong,
        goal("G99", models()),
        goal("G1", bad_pin),
        goal("G1", empty_vendor),
        goal("G1", repeated_vendor),
        goal("G1", paid),
    ] {
        assert_eq!(link.act(&invalid), Err(LinkError::InvalidAction));
    }
    assert!(link.client_mut().requests().is_empty());

    let mut s = snapshot();
    s.goals[0].phase = GoalPhase::Done;
    let mut link = connected(&s);
    assert_eq!(
        link.act(&goal("G1", models())),
        Err(LinkError::InvalidAction)
    );
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn changing_blueprint_models_honors_a_supplied_revision_without_confirming() {
    let mut mock = MockEngine::load("s1_web").unwrap();
    mock.play_to_end().unwrap();
    let s = mock.state();
    let bp = s.phase0[0].blueprint.as_ref().unwrap();
    let mut link = connected(s);
    let mut change = goal(&bp.goal_id, models());
    change.expect.blueprint = Some(BlueprintRef {
        goal_id: bp.goal_id.clone(),
        version: bp.version,
        hash: "stale".into(),
    });
    assert_eq!(link.act(&change), Err(LinkError::InvalidAction));
    change
        .expect
        .blueprint
        .as_mut()
        .unwrap()
        .hash
        .clone_from(&bp.hash);
    assert_eq!(link.act(&change).unwrap().status, ActionStatus::Done);
    assert_eq!(link.client_mut().requests(), std::slice::from_ref(&change));
    assert_eq!(link.snapshot(), Some(s));

    // A second matching session makes the displayed revision ambiguous.
    let mut duplicated = s.clone();
    duplicated.phase0.push(duplicated.phase0[0].clone());
    let mut link = connected(&duplicated);
    assert_eq!(link.act(&change), Err(LinkError::InvalidAction));
    assert!(link.client_mut().requests().is_empty());
}
