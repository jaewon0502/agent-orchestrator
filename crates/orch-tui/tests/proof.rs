//! Proof references must survive a round trip through the read-only query surface.
use orch_client::{ClientError, EngineClient};
use orch_contract::{ActionRequest, ActionResponse, Milestone, Snapshot, TextOrigin, UxEvent};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkError, ProofTarget};
use serde_json::{Value, json};

fn scenario() -> Value {
    let snapshot = MockEngine::load("settings_default")
        .unwrap()
        .scenario_start();
    let label = json!({"key":"action.proof_open.label"});
    json!({"about":"Historical CLI and screenshot evidence", "snapshot":snapshot,
        "queries":{"proof":{"bundle_id":"bundle-7","goal_id":"G7","card_id":null,
            "milestone":"M1","playbook":"feature","sha":"abc123","created_at":snapshot.at,
            "unexercised_transitions":["loading->empty"],"artifacts":[{
                "artifact_id":"10","proof_id":"smoke","kind":"cli_transcript","title":label,
                "path":null,"status":"pass","required":true,"flaky":true,"sha":"abc123","how":label,
                "command":null,"file":null,"metric":null,
                "excerpt":{"text":"artifact 11","origin":"worker","tainted":true}
            },{
                "artifact_id":"11","proof_id":"image","kind":"screenshot","title":label,
                "path":"success","status":"skipped","required":false,"flaky":false,
                "sha":"abc123","how":label,"command":null,"file":"proofs/G7/11.png","metric":null,"excerpt":null
            }]},
            "proof_text":{"text":"read only","origin":"worker","tainted":true}
        }
    })
}

// The scenario engine's query fixtures are keyed only by name. Check wire arguments here.
struct Queries {
    mock: MockEngine,
    sent: Vec<(String, Value)>,
}

impl EngineClient for Queries {
    fn hello(&mut self) -> Result<String, ClientError> {
        self.mock.hello()
    }
    fn snapshot(&mut self) -> Result<Snapshot, ClientError> {
        self.mock.snapshot()
    }
    fn events(&mut self, seq: i64) -> Result<Vec<UxEvent>, ClientError> {
        self.mock.events(seq)
    }
    fn act(&mut self, _: &ActionRequest) -> Result<ActionResponse, ClientError> {
        panic!("reading proof must not send an action")
    }
    fn query(&mut self, name: &str, args: &Value) -> Result<Value, ClientError> {
        self.sent.push((name.into(), args.clone()));
        self.mock.query(name, args)
    }
}

fn connected(data: Value) -> EngineLink<Queries> {
    let mut link = EngineLink::new(Queries {
        mock: MockEngine::from_json(&data.to_string()).unwrap(),
        sent: vec![],
    });
    link.connect().unwrap();
    link
}

#[test]
fn all_proof_selectors_are_checked_even_for_historical_results() {
    let mut link = connected(scenario());
    assert!(link.snapshot().unwrap().goals.is_empty());
    let by_id = link.proof(ProofTarget::Bundle("bundle-7")).unwrap();
    assert_eq!(link.proof(ProofTarget::Goal("G7", None)).unwrap(), by_id);
    assert_eq!(
        link.proof(ProofTarget::Goal("G7", Some(Milestone::M1)))
            .unwrap(),
        by_id
    );
    assert!(by_id.artifacts[0].flaky);
    assert_eq!(
        link.client_mut().sent,
        [
            ("proof".into(), json!({"bundle_id":"bundle-7"})),
            ("proof".into(), json!({"goal_id":"G7"})),
            ("proof".into(), json!({"goal_id":"G7","milestone":"M1"})),
        ]
    );
    let mut data = scenario();
    data["queries"]["proof"]["card_id"] = json!("C00009");
    let mut card = connected(data);
    assert_eq!(
        card.proof(ProofTarget::Card("C00009"))
            .unwrap()
            .card_id
            .as_deref(),
        Some("C00009")
    );
    assert_eq!(
        card.client_mut().sent,
        [("proof".into(), json!({"card_id":"C00009"}))]
    );
    for wrong in [
        ProofTarget::Bundle("other"),
        ProofTarget::Card("C00009"),
        ProofTarget::Goal("G2", None),
        ProofTarget::Goal("G7", Some(Milestone::M2)),
    ] {
        let mut link = connected(scenario());
        assert_eq!(link.proof(wrong), Err(LinkError::Protocol));
        assert!(link.snapshot().is_none());
    }
}

#[test]
fn a_card_candidate_cannot_stand_in_for_a_goal_milestone() {
    let mut data = scenario();
    data["queries"]["proof"]["card_id"] = json!("C00009");
    for milestone in [None, Some(Milestone::M1)] {
        let mut link = connected(data.clone());
        assert_eq!(
            link.proof(ProofTarget::Goal("G7", milestone)),
            Err(LinkError::Protocol)
        );
        assert!(link.snapshot().is_none());
    }
}

#[test]
fn only_structured_text_artifacts_can_request_full_text() {
    for kind in ["cli_transcript", "http_check", "dom_check", "state_chart"] {
        let mut data = scenario();
        data["queries"]["proof"]["artifacts"][0]["kind"] = json!(kind);
        data["snapshot"]["contract_version"] = json!("99.0");
        let mut link = connected(data);
        assert!(!link.writable());
        let b = link.proof(ProofTarget::Bundle("bundle-7")).unwrap();
        for wrong in ["11", "artifact 11", "proofs/G7/11.png", "unknown"] {
            assert_eq!(link.proof_text(&b, wrong), Err(LinkError::InvalidAction));
        }
        let text = link.proof_text(&b, "10").unwrap();
        assert_eq!(text.origin, TextOrigin::Worker);
        assert!(text.tainted);
        assert_eq!(
            link.client_mut().sent,
            [
                ("proof".into(), json!({"bundle_id":"bundle-7"})),
                ("proof_text".into(), json!({"artifact_id":"10"})),
            ]
        );
    }
}

#[test]
fn duplicate_artifacts_and_cross_tree_results_are_rejected() {
    for issue in ["id", "sha", "status", "excerpt", "card"] {
        let mut data = scenario();
        let bundle = &mut data["queries"]["proof"];
        match issue {
            "id" => bundle["artifacts"][1]["artifact_id"] = json!("10"),
            "sha" => bundle["artifacts"][0]["sha"] = json!("different"),
            "status" => bundle["artifacts"][0]["status"] = json!("ok"),
            "excerpt" => bundle["artifacts"][0]["excerpt"]["text"] = json!("가".repeat(1366)),
            _ => bundle["card_id"] = json!("G7"),
        }
        let mut link = connected(data);
        assert_eq!(
            link.proof(ProofTarget::Bundle("bundle-7")),
            Err(LinkError::Protocol),
            "{issue}"
        );
        assert!(link.snapshot().is_none());
    }
}

#[test]
fn invalid_selectors_stay_local_and_untrusted_output_cannot_drop_its_taint() {
    let mut data = scenario();
    data["queries"]["proof_text"]["tainted"] = json!(false);
    let mut link = connected(data);
    for bad in [
        ProofTarget::Goal("C00009", None),
        ProofTarget::Card("G7"),
        ProofTarget::Goal("G07", None),
        ProofTarget::Card("C000009"),
        ProofTarget::Bundle(" "),
        ProofTarget::Bundle("bundle\n7"),
    ] {
        assert_eq!(link.proof(bad), Err(LinkError::InvalidAction));
    }
    assert!(link.client_mut().sent.is_empty());
    let b = link.proof(ProofTarget::Bundle("bundle-7")).unwrap();
    assert_eq!(link.proof_text(&b, "10"), Err(LinkError::Protocol));
    assert!(link.snapshot().is_none());
}

#[test]
fn official_previews_and_briefings_preserve_the_origin_of_the_selected_text() {
    for (scenario, goal, briefing, artifact, origin) in [
        ("m1_preview_web", "G1", None, "53", TextOrigin::Worker),
        (
            "s5_proof_web",
            "G3",
            Some("B7"),
            "pa-32",
            TextOrigin::Engine,
        ),
        (
            "s5_proof_cli",
            "G4",
            Some("B11"),
            "pa-41",
            TextOrigin::Worker,
        ),
        (
            "s5_proof_ml",
            "G5",
            Some("B12"),
            "pa-63",
            TextOrigin::Worker,
        ),
    ] {
        let mut link = EngineLink::new(MockEngine::load(scenario).unwrap());
        link.connect().unwrap();
        let bundle = link.proof(ProofTarget::Goal(goal, None)).unwrap();
        if let Some(id) = briefing {
            assert_eq!(link.briefing(id).unwrap().proof.as_ref(), Some(&bundle));
        }
        let text = link.proof_text(&bundle, artifact).unwrap();
        assert_eq!(text.origin, origin);
        assert_eq!(text.tainted, origin.always_tainted());
        if scenario == "s5_proof_ml" {
            for id in ["pa-61", "pa-62"] {
                assert_eq!(link.proof_text(&bundle, id), Err(LinkError::InvalidAction));
            }
        }
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn the_excerpt_limit_does_not_truncate_full_text() {
    let mut data = scenario();
    data["queries"]["proof"]["artifacts"][0]["excerpt"]["text"] = json!("a".repeat(4096));
    data["queries"]["proof_text"]["text"] = json!("a".repeat(4097));
    let mut link = connected(data);
    let bundle = link.proof(ProofTarget::Bundle("bundle-7")).unwrap();
    assert_eq!(link.proof_text(&bundle, "10").unwrap().text.len(), 4097);
}
