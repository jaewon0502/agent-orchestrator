//! Revision-selective reads must not mutate the active planning session.
#[path = "support/queries.rs"]
mod queries;

use orch_mock::{MockEngine, Scenario, scenario_dir};
use orch_tui::link::LinkError;
use queries::record;
use serde_json::json;

fn scenario() -> Scenario {
    let path = scenario_dir().join("s4_hillclimb_decision.json");
    serde_json::from_reader(std::fs::File::open(path).unwrap()).unwrap()
}

#[test]
fn blueprint_uses_only_the_goal_and_optional_revision() {
    let mut link = record(MockEngine::load("s4_gate_weakening").unwrap());
    let before = link.snapshot().unwrap().clone();
    for (id, version) in [
        ("C00011", None),
        ("G01", None),
        ("G1", Some(0)),
        ("G1", Some(-1)),
    ] {
        assert_eq!(link.blueprint(id, version), Err(LinkError::InvalidAction));
    }
    let bp = link.blueprint("G1", None).unwrap();
    assert_eq!(link.blueprint("G1", Some(bp.version)).unwrap(), bp);
    assert_eq!(link.snapshot(), Some(&before));
    assert_eq!(
        link.client_mut().sent,
        [
            ("blueprint".into(), json!({"goal_id":"G1"})),
            (
                "blueprint".into(),
                json!({"goal_id":"G1","version":bp.version})
            ),
        ]
    );
}

#[test]
fn a_wrong_goal_revision_or_empty_hash_retires_the_session() {
    for (goal, version) in [("G2", None), ("G1", Some(2))] {
        let mut link = record(MockEngine::load("s4_hillclimb_decision").unwrap());
        assert_eq!(link.blueprint(goal, version), Err(LinkError::Protocol));
        assert!(link.snapshot().is_none());
    }
    let failed = with_plan("s3_plan_failed");
    let violations = &failed.queries["plan"]["violations"];
    assert!(!violations.as_array().unwrap().is_empty());
    for (field, value) in [
        ("hash", json!(" ")),
        ("version", json!(0)),
        ("violations", violations.clone()),
    ] {
        let mut data = scenario();
        let blueprint = data.queries.get_mut("blueprint").unwrap();
        assert!(!blueprint["confirmed"].is_null());
        blueprint[field] = value;
        serde_json::from_value::<orch_contract::Blueprint>(blueprint.clone()).unwrap();
        let mut link = record(MockEngine::new(data).unwrap());
        assert_eq!(
            link.blueprint("G1", None),
            Err(LinkError::Protocol),
            "{field}"
        );
        assert!(link.snapshot().is_none());
    }
}

// The official scenarios carry a PlanPreview in the phase0 update, not in queries.plan.
fn with_plan(name: &str) -> Scenario {
    let mut mock = MockEngine::load(name).unwrap();
    mock.play_to_end().unwrap();
    let plan = mock.state().phase0[0].plan.as_ref().unwrap();
    let mut data = scenario();
    data.queries.insert("plan".into(), json!(plan));
    data
}

#[test]
fn plan_is_read_only_and_preserves_unissued_ids_and_violation_details() {
    for (name, failed) in [("s3_arena", false), ("s3_plan_failed", true)] {
        let mut data = with_plan(name);
        data.snapshot.contract_version = "99.0".into();
        let mut link = record(MockEngine::new(data).unwrap());
        assert!(!link.writable());
        assert_eq!(link.plan("C00011"), Err(LinkError::InvalidAction));
        // An alias would make the goal's own cards look foreign and disconnect.
        assert_eq!(link.plan("G01"), Err(LinkError::InvalidAction));
        let plan = link.plan("G1").unwrap();
        assert!(plan.cards[0].card_id.is_none());
        assert_eq!(!plan.violations.is_empty(), failed);
        assert_eq!(
            link.client_mut().sent,
            [("plan".into(), json!({"goal_id":"G1"}))]
        );
    }
}

#[test]
fn plan_rejects_ambiguous_or_foreign_card_ids_and_negative_counts() {
    for issue in ["duplicate", "alias", "goal", "kind", "rounds"] {
        let mut data = with_plan("s3_arena");
        let plan = data.queries.get_mut("plan").unwrap();
        let id = &data.snapshot.cards[0].card_id;
        plan["cards"][0]["card_id"] = json!(id);
        match issue {
            "duplicate" => plan["cards"][1]["card_id"] = json!(id),
            "alias" => plan["cards"][1]["card_id"] = json!(format!("C0{}", &id[1..])),
            "goal" => plan["cards"][0]["card_id"] = json!(format!("C0{}", &id[1..])),
            "kind" => plan["cards"][0]["card_id"] = json!("G1"),
            "rounds" => plan["review_rounds"] = json!(-1),
            _ => {}
        }
        let mut link = record(MockEngine::new(data).unwrap());
        let goal = if issue == "goal" { "G2" } else { "G1" };
        assert_eq!(link.plan(goal), Err(LinkError::Protocol), "{issue}");
        assert!(link.snapshot().is_none());
    }
}

#[test]
fn an_id_issued_only_in_a_preview_still_belongs_to_its_goal() {
    let path = scenario_dir().join("home_metric_isolation_weak.json");
    let mut data: Scenario = serde_json::from_reader(std::fs::File::open(path).unwrap()).unwrap();
    let session = &mut data.snapshot.phase0[0];
    assert_eq!(session.goal_id, "G2");
    let plan = session.plan.as_mut().unwrap();
    plan.cards[0].card_id = Some("C00991".into());
    data.queries.insert("plan".into(), json!(plan));
    let mut link = record(MockEngine::new(data).unwrap());

    // The Mock returns the same preview for either goal. Only G2 owns its issued ID.
    let own = link.plan("G2").unwrap();
    assert_eq!(own.cards[0].card_id.as_deref(), Some("C00991"));
    assert_eq!(link.plan("G1"), Err(LinkError::Protocol));
    assert!(link.snapshot().is_none());
    assert_eq!(
        link.client_mut().sent,
        [
            ("plan".into(), json!({"goal_id":"G2"})),
            ("plan".into(), json!({"goal_id":"G1"})),
        ]
    );
}

#[test]
fn a_missing_plan_does_not_disconnect() {
    let mut link = record(MockEngine::load("s4_hillclimb_decision").unwrap());
    assert_eq!(link.plan("G1"), Err(LinkError::UnknownQuery));
    assert!(link.blueprint("G1", None).is_ok());
}
