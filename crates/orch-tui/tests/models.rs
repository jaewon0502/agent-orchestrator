//! Exercise §27.14 through the public action boundary. The base scenario supplies
//! running cards and a second goal's launch preview, but no model-change replies.
use orch_contract::{
    ActionParams as P, ActionRequest, ActionStatus, BlueprintRef, Expect, GoalModelOverride,
    GoalPhase, ModelPreset, Snapshot, TargetRef, ids::Kind,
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
    let mut paid = models();
    paid.preset = ModelPreset::SaveLimit;
    paid.allow_api = true;
    for invalid in [
        wrong,
        goal("G99", models()),
        goal("G1", bad_pin),
        goal("G1", empty_vendor),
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
