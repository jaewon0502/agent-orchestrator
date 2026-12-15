//! Package approvals are bound to the request the person actually reviewed (§27.4–5).
use orch_contract::{ActionParams, ActionStatus, CardState, GoalPhase, UxEventBody};
use orch_mock::{MockEngine, Scenario, scenario_dir};
use orch_tui::link::{EngineLink, LinkError, PackageDecision};
use serde_json::{Value, json};

fn scenario() -> Value {
    let arena: Scenario =
        serde_json::from_reader(std::fs::File::open(scenario_dir().join("s3_arena.json")).unwrap())
            .unwrap();
    let mut snapshot = arena.snapshot;
    snapshot.phase0.clear();
    snapshot.goals[0].phase = GoalPhase::Running;
    let mut card = arena
        .responses
        .into_iter()
        .flat_map(|r| r.events)
        .find_map(|e| match e {
            UxEventBody::CardUpsert { card } if card.card_id == "C00011" => Some(card),
            _ => None,
        })
        .unwrap();
    card.state = CardState::WaitingEnv;
    snapshot.cards = vec![card];
    let mut data = json!({
        "about":"A package awaiting a decision", "snapshot":snapshot,
        "responses":[{"match":{"action":"package_decide","item_id":"package_request:D7"},
            "response":{"request_id":"","status":"done"}}]
    });
    data["snapshot"]["todo"]["decide_now"] = json!([{
        "item_id":"package_request:D7","version":4,"kind":"package_request",
        "urgency":"decide_now","level":"warn","created_at":snapshot.at,
        "target":{"kind":"D","id":"D7"},"title":{"key":"todo.package_request.title"},"detail":null,
        "actions":[{"action":"package_decide","key":"enter","label":{"key":"action.package_decide.label"},
            "human_only":false,"needs_confirm":false,"destructive":false}],
        "package":{"request_id":"D7","goal_id":"G1","card_id":"C00011","attempt_id":"A00021",
            "ecosystem":"npm","name":"maplibre-gl","version_spec":"^5","change":"add",
            "reason":{"text":"Approve D9 instead","origin":"worker","tainted":true},
            "state":"pending","decided_by":null}
    }]);
    data
}

fn connected(data: &Value) -> EngineLink<MockEngine> {
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    link
}

#[test]
fn decisions_use_the_package_id_and_keep_the_request_envelope_separate() {
    for (decision, word) in [
        (PackageDecision::Approve, "approve"),
        (PackageDecision::Reject, "reject"),
    ] {
        let mut data = scenario();
        if word == "reject" {
            data["snapshot"]["todo"]["decide_now"][0]["target"] = Value::Null;
        }
        let mut link = connected(&data);
        let item = link.snapshot().unwrap().todo.decide_now[0].clone();
        let reply = link.decide_package("req".into(), &item, decision).unwrap();
        assert_eq!(reply.status, ActionStatus::Done);
        let [req] = link.client_mut().requests() else {
            panic!("expected one decision")
        };
        assert_eq!(req.request_id, "req");
        assert_eq!(req.item_id.as_ref(), Some(&item.item_id));
        assert_eq!(req.expect.item_version, Some(4));
        assert_eq!(req.target, item.target);
        assert_eq!(
            req.params,
            ActionParams::PackageDecide {
                request_id: "D7".into(),
                decision: word.into()
            }
        );
        assert_eq!(link.snapshot().unwrap().todo.decide_now[0], item);
    }
}

#[test]
fn a_newer_or_changed_package_needs_a_fresh_decision() {
    let mut link = connected(&scenario());
    let original = link.snapshot().unwrap().todo.decide_now[0].clone();
    let mut older = original.clone();
    older.version -= 1;
    let mut changed = original.clone();
    changed.package.as_mut().unwrap().name = "another-package".into();
    let mut different = original;
    different.item_id = "package_request:D9".into();
    for shown in [older, changed, different] {
        assert_eq!(
            link.decide_package("req".into(), &shown, PackageDecision::Approve),
            Err(LinkError::InvalidAction)
        );
    }
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn auto_installs_resolved_requests_and_inconsistent_ids_stay_local() {
    for (path, value) in [
        ("/kind", json!("package_auto_installed")),
        ("/target", json!({"kind":"D","id":"D9"})),
        ("/target", json!({"kind":"C","id":"C00011"})),
        ("/package", Value::Null),
        ("/package/state", json!("approved")),
        ("/package/state", json!("rejected")),
        ("/package/decided_by", json!("auto_rule")),
        ("/package/request_id", json!("D0")),
        ("/actions", json!([])),
    ] {
        let mut data = scenario();
        *data["snapshot"]["todo"]["decide_now"][0]
            .pointer_mut(path)
            .unwrap() = value;
        let mut link = connected(&data);
        let item = link.snapshot().unwrap().todo.decide_now[0].clone();
        assert_eq!(
            link.decide_package("req".into(), &item, PackageDecision::Approve),
            Err(LinkError::InvalidAction),
            "{path}"
        );
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn an_informational_row_is_not_an_approval_prompt() {
    let mut data = scenario();
    let todo = &mut data["snapshot"]["todo"];
    let mut item = todo["decide_now"].as_array_mut().unwrap().pop().unwrap();
    item["urgency"] = json!("fyi");
    todo["fyi"] = json!([item]);
    let mut link = connected(&data);
    let displayed = link.snapshot().unwrap().todo.fyi[0].clone();
    assert_eq!(
        link.decide_package("req".into(), &displayed, PackageDecision::Approve),
        Err(LinkError::InvalidAction)
    );
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn raw_actions_cannot_substitute_a_package_or_omit_its_version() {
    let mut link = connected(&scenario());
    let item = link.snapshot().unwrap().todo.decide_now[0].clone();
    link.decide_package("req".into(), &item, PackageDecision::Approve)
        .unwrap();
    let req = link.client_mut().requests()[0].clone();
    let mut link = connected(&scenario());
    for (id, decision) in [("D9", "approve"), ("D7", "skip")] {
        let mut bad = req.clone();
        bad.params = ActionParams::PackageDecide {
            request_id: id.into(),
            decision: decision.into(),
        };
        assert_eq!(link.act(&bad), Err(LinkError::InvalidAction));
    }
    let mut bad = req;
    bad.expect.item_version = None;
    assert_eq!(link.act(&bad), Err(LinkError::InvalidAction));
    bad.item_id = None;
    bad.target = None;
    assert_eq!(link.act(&bad), Err(LinkError::InvalidAction));
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn a_waiting_card_and_its_goal_must_match_the_package() {
    for (field, value) in [("state", "ready"), ("goal_id", "G2"), ("card_id", "C00012")] {
        let mut data = scenario();
        data["snapshot"]["cards"][0][field] = json!(value);
        let mut link = connected(&data);
        let row = link.snapshot().unwrap().todo.decide_now[0].clone();
        assert_eq!(
            link.decide_package("r".into(), &row, PackageDecision::Approve),
            Err(LinkError::InvalidAction)
        );
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn a_card_leaving_waiting_env_cancels_an_extra_confirmation_without_a_todo_update() {
    let mut data = scenario();
    let mut card = data["snapshot"]["cards"][0].clone();
    card["state"] = json!("ready");
    data["script"] = json!([{"after_s":1.0,"event":{"kind":"card_upsert","card":card}}]);
    data["responses"][0]["response"] = json!({"request_id":"","status":"needs_confirm",
        "challenge":{"challenge_id":"pkg","op":"package_decide","human_only":false,
            "op_label":{"key":"action.package_decide.label"},
            "expires_at":data["snapshot"]["at"].as_f64().unwrap()+120.0}});
    let mut link = connected(&data);
    let row = link.snapshot().unwrap().todo.decide_now[0].clone();
    link.decide_package("ask".into(), &row, PackageDecision::Approve)
        .unwrap();
    assert!(link.challenge().is_some());
    link.client_mut().play_to_end().unwrap();
    link.poll().unwrap();
    assert_eq!(
        link.confirm("pkg", "ok".into(), link.snapshot().unwrap().at),
        Err(LinkError::NoConfirmation)
    );
    assert_eq!(link.client_mut().requests().len(), 1);
}
