//! Global pause and the row-bound plan for applying a settings change (§27.4–5).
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

fn with_hashes(reply: Value, params: Value) -> EngineLink<MockEngine> {
    with_row(reply, params, |_| {})
}

fn with_row(
    mut reply: Value,
    params: Value,
    edit: impl FnOnce(&mut Value),
) -> EngineLink<MockEngine> {
    let mut snapshot = json!(
        MockEngine::load("control_apply_review")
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
    edit(&mut snapshot["todo"]["decide_now"][0]);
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
    let hash = "a".repeat(64);
    let mut link = with_plan(challenge(true), &hash);
    let mut stale = apply(&hash);
    stale.expect.item_version = Some(2);
    let unbound = request(P::ControlApply {
        plan_hash: hash.clone(),
    });
    let mut missing = with_hashes(challenge(true), json!([]));
    assert_eq!(missing.act(&apply(&hash)), Err(LinkError::InvalidAction));
    assert!(missing.client_mut().requests().is_empty());
    let mut targeted = apply(&hash);
    targeted.target = Some(TargetRef::new(Kind::Goal, "G1").unwrap());
    for bad in [
        stale,
        unbound,
        targeted,
        apply(""),
        apply(" "),
        apply("a\nb"),
        apply(&"b".repeat(64)),
    ] {
        assert_eq!(link.act(&bad), Err(LinkError::InvalidAction));
    }
    assert!(link.client_mut().requests().is_empty());
    assert!(link.challenge().is_none() && link.writable());
    assert_eq!(
        link.act(&apply(&hash)).unwrap().status,
        ActionStatus::NeedsConfirm
    );
}

fn with_plan(reply: Value, hash: &str) -> EngineLink<MockEngine> {
    with_row(reply, json!([]), |row| {
        row["detail"] = json!({"text":"policy.toml: 20 -> 30", "origin":"human",
            "tainted":false,"truncated":false});
        row["control_apply"] = json!({"plan_hash":hash});
    })
}

/// The row still offers the action, and the hash is the one of its plan.
#[test]
fn a_plan_whose_changes_are_cut_is_not_applied() {
    let hash = "a".repeat(64);
    for cut in [true, false] {
        let mut link = with_row(challenge(true), json!([]), |row| {
            row["detail"] = json!({"text":"policy.toml: 20 -> 30", "origin":"human",
                "tainted":false,"truncated":cut});
            row["control_apply"] = json!({"plan_hash":hash});
        });
        let answer = link.act(&apply(&hash));
        if cut {
            assert_eq!(answer, Err(LinkError::InvalidAction));
            assert!(link.client_mut().requests().is_empty() && link.challenge().is_none());
        } else {
            assert_eq!(answer.unwrap().status, ActionStatus::NeedsConfirm);
        }
    }
}

#[test]
fn even_a_matching_plan_must_be_a_lowercase_sha256() {
    for hash in [
        "a".repeat(63),
        "a".repeat(65),
        "A".repeat(64),
        "g".repeat(64),
    ] {
        let mut link = with_plan(challenge(true), &hash);
        assert_eq!(link.act(&apply(&hash)), Err(LinkError::InvalidAction));
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn control_apply_never_accepts_a_bypassed_human_confirmation() {
    let hash = "a".repeat(64);
    for reply in [challenge(false), json!({"status":"done"})] {
        let mut link = with_plan(reply, &hash);
        assert_eq!(link.act(&apply(&hash)), Err(LinkError::Protocol));
        assert!(link.challenge().is_none() && !link.writable());
    }
}
