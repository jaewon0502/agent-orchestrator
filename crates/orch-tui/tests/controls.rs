//! Global pause. Applying a pending settings change stays closed until the contract
//! says how a row supplies its plan hash (§27.4–5).
use orch_contract::{ActionParams as P, ActionRequest, ActionStatus, Expect, TargetRef, ids::Kind};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkError};
use serde_json::{Value, json};

fn request(params: P) -> ActionRequest {
    ActionRequest {
        request_id: "request".into(),
        action: params.action(),
        target: None,
        item_id: None,
        params,
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    }
}

fn connected(reply: Value) -> EngineLink<MockEngine> {
    with_hashes(
        reply,
        json!([{"name":"plan_hash","type":"choice","required":true,
        "choices":[{"value":"abc","label":{"key":"action.control_apply.label"}}]}]),
    )
}

fn with_hashes(mut reply: Value, params: Value) -> EngineLink<MockEngine> {
    let mut snapshot = json!(
        MockEngine::load("settings_default")
            .unwrap()
            .scenario_start()
    );
    snapshot["todo"]["decide_now"] = json!([{
        "item_id":"policy", "version":3, "kind":"control_apply","urgency":"decide_now",
        "target":null,"detail":null,
        "level":"info","title":{"key":"todo.control_apply.title"},"created_at":snapshot["at"],
        "actions":[{"action":"control_apply","key":"enter","label":{"key":"action.control_apply.label"},
            "human_only":true,"needs_confirm":true,"destructive":false,"params":params}]
    }]);
    reply["request_id"] = json!("");
    let data = json!({"about":"Global controls", "snapshot":snapshot, "responses":[
        {"match":{"action":"pause"},"response":{"request_id":"","status":"done"}},
        {"match":{"action":"control_apply"},"response":reply}
    ]});
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    link
}

#[test]
fn pause_only_accepts_the_whole_queue_without_a_target() {
    let mut link = connected(json!({"status":"rejected"}));
    let pause = |scope: &str, target: Option<&str>| {
        request(P::Pause {
            scope: scope.into(),
            target: target.map(str::to_owned),
        })
    };
    let mut mixed = pause("all", None);
    mixed.target = Some(TargetRef::new(Kind::Goal, "G1").unwrap());
    for bad in [
        pause("", None),
        pause("card", Some("C00001")),
        pause("all", Some("G1")),
        mixed,
    ] {
        assert_eq!(link.act(&bad), Err(LinkError::InvalidAction));
    }
    assert!(link.client_mut().requests().is_empty());
    assert_eq!(
        link.act(&pause("all", None)).unwrap().status,
        ActionStatus::Done
    );
}

fn apply(hash: &str) -> ActionRequest {
    let mut r = request(P::ControlApply {
        plan_hash: hash.into(),
    });
    r.item_id = Some("policy".into());
    r.expect.item_version = Some(3);
    r
}

fn challenge(human_only: bool) -> Value {
    json!({"status":"needs_confirm","challenge":{
        "op":"control_apply","challenge_id":"apply", "op_label":{"key":"action.control_apply.label"},
        "expires_at":1900000000.0,"human_only":human_only
    }})
}

#[test]
fn control_apply_is_refused_even_with_a_proposed_choice_row() {
    // Whatever the engine would answer, nothing is sent and nothing counts as success.
    for reply in [challenge(true), challenge(false), json!({"status":"done"})] {
        let mut link = connected(reply);
        assert_eq!(link.act(&apply("abc")), Err(LinkError::InvalidAction));
        assert!(link.client_mut().requests().is_empty());
        assert!(link.challenge().is_none() && link.writable());
    }
}

#[test]
fn control_apply_stays_closed_when_unbound_or_invalid() {
    let mut link = connected(challenge(true));
    let mut stale = apply("abc");
    stale.expect.item_version = Some(2);
    let unbound = request(P::ControlApply {
        plan_hash: "abc".into(),
    });
    let mut missing = with_hashes(challenge(true), json!([]));
    assert_eq!(missing.act(&apply("abc")), Err(LinkError::InvalidAction));
    assert!(missing.client_mut().requests().is_empty());
    for bad in [
        stale,
        unbound,
        apply(""),
        apply(" "),
        apply("a\nb"),
        apply("different"),
    ] {
        assert_eq!(link.act(&bad), Err(LinkError::InvalidAction));
    }
    assert!(link.client_mut().requests().is_empty());
    assert!(link.challenge().is_none() && link.writable());
}
