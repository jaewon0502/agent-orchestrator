//! Fields added after the contract was fixed (DESIGN.md §27.1 '판 고정 뒤 더한 칸'), both ways:
//! a peer built before a field reads what a newer peer writes while the field is `None`, and a
//! newer peer reads what an older one wrote. Today these are `TodoItem.proof` (§27.4, change
//! note `20261216-todo-proof-ref.md`) and `TodoItem.control_apply` (§27.4, change note
//! `20261217-todo-control-apply-ref.md`).

mod common;

use common::samples;
use orch_contract::*;
use serde::Deserialize;
use serde_json::{Value, json};

/// `TodoItem` as a peer built before `proof` reads it: the same keys and the same refusal of an
/// unknown one.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct TodoItemBeforeProof {
    item_id: String,
    version: i64,
    kind: TodoKind,
    urgency: Urgency,
    level: Level,
    target: Option<TargetRef>,
    title: MessageRef,
    detail: Option<DisplayText>,
    created_at: f64,
    actions: Vec<ActionSpec>,
    #[serde(default)]
    premise_report: Option<PremiseReport>,
    #[serde(default)]
    one_way: Vec<OneWayFlag>,
    #[serde(default)]
    package: Option<PackageRequest>,
}

fn proof_row(proof: Option<ProofFailedRef>) -> TodoItem {
    TodoItem {
        item_id: "proof_failed:G1".into(),
        kind: TodoKind::ProofFailed,
        target: Some(TargetRef::new(ids::Kind::Goal, "G1").unwrap()),
        premise_report: None,
        one_way: Vec::new(),
        package: None,
        proof,
        control_apply: None,
        covers: None,
        repo_changes: None,
        route_off: None,
        violations: None,
        ..samples::todo_item()
    }
}

fn b1() -> ProofFailedRef {
    ProofFailedRef {
        bundle_id: "b1".into(),
        milestone: Milestone::M1,
    }
}

#[test]
fn a_row_without_a_ref_writes_no_key_and_an_older_peer_reads_it() {
    let row = proof_row(None);
    let v = serde_json::to_value(&row).unwrap();
    let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert!(!keys.contains(&"proof"), "{keys:?}");
    // Only the field added later leaves its key out; every other `None` is still `null`.
    assert_eq!(v["premise_report"], Value::Null);
    assert_eq!(v["package"], Value::Null);
    serde_json::from_value::<TodoItemBeforeProof>(v.clone()).unwrap();
    assert_eq!(serde_json::from_value::<TodoItem>(v).unwrap(), row);

    // The same holds inside what the engine sends: a `todo_upsert` event and a snapshot's board
    // when the connection's contract version differs from `CONTRACT_VERSION`.
    let event = UxEvent {
        body: UxEventBody::TodoUpsert { item: row.clone() },
        ..samples::ux_event()
    };
    let v = serde_json::to_value(&event).unwrap();
    assert_eq!(v["body"]["kind"], "todo_upsert");
    assert!(
        !v["body"]["item"].as_object().unwrap().contains_key("proof"),
        "todo_upsert must omit the `proof` key when None"
    );
    serde_json::from_value::<TodoItemBeforeProof>(v["body"]["item"].clone()).unwrap();
    let mut snapshot = samples::snapshot();
    snapshot.contract_version = "2.3".into();
    assert_ne!(snapshot.contract_version, CONTRACT_VERSION);
    snapshot.todo = TodoBoard {
        decide_now: vec![row.clone()],
        fyi: vec![row],
    };
    let v = serde_json::to_value(&snapshot).unwrap();
    for list in ["decide_now", "fyi"] {
        assert!(
            !v["todo"][list][0]
                .as_object()
                .unwrap()
                .contains_key("proof"),
            "snapshot todo.{list} must omit the `proof` key when None"
        );
        serde_json::from_value::<TodoItemBeforeProof>(v["todo"][list][0].clone()).unwrap();
    }
}

#[test]
fn an_older_peer_refuses_a_row_with_a_ref_or_a_null() {
    // Why the engine sends a value only to a peer of its own contract version and never writes
    // `null` for this field.
    let mut v = serde_json::to_value(proof_row(Some(b1()))).unwrap();
    assert_eq!(v["proof"], json!({"bundle_id": "b1", "milestone": "M1"}));
    let err = serde_json::from_value::<TodoItemBeforeProof>(v.clone()).unwrap_err();
    assert!(err.to_string().contains("unknown field `proof`"), "{err}");
    v["proof"] = Value::Null;
    let err = serde_json::from_value::<TodoItemBeforeProof>(v).unwrap_err();
    assert!(err.to_string().contains("unknown field `proof`"), "{err}");
}

#[test]
fn a_newer_peer_reads_a_row_an_older_engine_wrote() {
    let mut v = serde_json::to_value(proof_row(Some(b1()))).unwrap();
    let full: TodoItem = serde_json::from_value(v.clone()).unwrap();
    assert_eq!(full, proof_row(Some(b1())));
    v.as_object_mut().unwrap().remove("proof");
    let old: TodoItem = serde_json::from_value(v.clone()).unwrap();
    assert_eq!(old, proof_row(None));
    v["proof"] = Value::Null;
    assert_eq!(
        serde_json::from_value::<TodoItem>(v).unwrap(),
        proof_row(None)
    );
}

#[test]
fn a_ref_takes_a_bundle_and_a_known_milestone_and_nothing_else() {
    let mut v = serde_json::to_value(proof_row(Some(b1()))).unwrap();
    for (bad, why) in [
        (json!({"bundle_id": "b1"}), "missing field `milestone`"),
        (json!({"milestone": "M1"}), "missing field `bundle_id`"),
        (
            json!({"bundle_id": "b1", "milestone": "M4"}),
            "unknown variant `M4`",
        ),
        (
            json!({"bundle_id": "b1", "milestone": "M1", "card_id": null}),
            "unknown field `card_id`",
        ),
        (json!("b1"), "invalid type"),
    ] {
        v["proof"] = bad;
        let err = serde_json::from_value::<TodoItem>(v.clone()).unwrap_err();
        assert!(err.to_string().contains(why), "{err}");
    }
}

/// `TodoItem` as a peer built after `proof` and before `control_apply` reads it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct TodoItemBeforeControlApply {
    item_id: String,
    version: i64,
    kind: TodoKind,
    urgency: Urgency,
    level: Level,
    target: Option<TargetRef>,
    title: MessageRef,
    detail: Option<DisplayText>,
    created_at: f64,
    actions: Vec<ActionSpec>,
    #[serde(default)]
    premise_report: Option<PremiseReport>,
    #[serde(default)]
    one_way: Vec<OneWayFlag>,
    #[serde(default)]
    package: Option<PackageRequest>,
    #[serde(default)]
    proof: Option<ProofFailedRef>,
}

const PLAN: &str = "3f6c0a9e2b7d4185a6e0c3f9b2d7a4e1c8f5b0a3d6e9c2f7b4a1d8e5c0f3a6b9";

fn apply_row(control_apply: Option<ControlApplyRef>) -> TodoItem {
    TodoItem {
        item_id: "control_apply".into(),
        kind: TodoKind::ControlApply,
        target: None,
        premise_report: None,
        one_way: Vec::new(),
        package: None,
        proof: None,
        control_apply,
        covers: None,
        repo_changes: None,
        route_off: None,
        violations: None,
        ..samples::todo_item()
    }
}

fn plan() -> ControlApplyRef {
    ControlApplyRef {
        plan_hash: PLAN.into(),
    }
}

#[test]
fn a_control_apply_row_without_a_ref_writes_no_key_and_an_older_peer_reads_it() {
    let row = apply_row(None);
    let v = serde_json::to_value(&row).unwrap();
    let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert!(
        !keys.contains(&"control_apply") && !keys.contains(&"proof"),
        "{keys:?}"
    );
    assert_eq!(v["package"], Value::Null);
    serde_json::from_value::<TodoItemBeforeControlApply>(v.clone()).unwrap();
    serde_json::from_value::<TodoItemBeforeProof>(v.clone()).unwrap();
    assert_eq!(serde_json::from_value::<TodoItem>(v).unwrap(), row);

    let event = UxEvent {
        body: UxEventBody::TodoUpsert { item: row.clone() },
        ..samples::ux_event()
    };
    let v = serde_json::to_value(&event).unwrap();
    assert!(
        !v["body"]["item"]
            .as_object()
            .unwrap()
            .contains_key("control_apply"),
        "todo_upsert must omit the `control_apply` key when None"
    );
    serde_json::from_value::<TodoItemBeforeControlApply>(v["body"]["item"].clone()).unwrap();
    let mut snapshot = samples::snapshot();
    snapshot.todo = TodoBoard {
        decide_now: vec![row],
        fyi: Vec::new(),
    };
    let v = serde_json::to_value(&snapshot).unwrap();
    assert!(
        !v["todo"]["decide_now"][0]
            .as_object()
            .unwrap()
            .contains_key("control_apply")
    );
    serde_json::from_value::<TodoItemBeforeControlApply>(v["todo"]["decide_now"][0].clone())
        .unwrap();
}

#[test]
fn an_older_peer_refuses_a_control_apply_ref_or_a_null() {
    let mut v = serde_json::to_value(apply_row(Some(plan()))).unwrap();
    assert_eq!(v["control_apply"], json!({ "plan_hash": PLAN }));
    for _ in 0..2 {
        let err = serde_json::from_value::<TodoItemBeforeControlApply>(v.clone()).unwrap_err();
        assert!(
            err.to_string().contains("unknown field `control_apply`"),
            "{err}"
        );
        v["control_apply"] = Value::Null;
    }
}

#[test]
fn a_newer_peer_reads_a_control_apply_row_an_older_engine_wrote() {
    let mut v = serde_json::to_value(apply_row(Some(plan()))).unwrap();
    assert_eq!(
        serde_json::from_value::<TodoItem>(v.clone()).unwrap(),
        apply_row(Some(plan()))
    );
    v.as_object_mut().unwrap().remove("control_apply");
    assert_eq!(
        serde_json::from_value::<TodoItem>(v.clone()).unwrap(),
        apply_row(None)
    );
    v["control_apply"] = Value::Null;
    assert_eq!(
        serde_json::from_value::<TodoItem>(v).unwrap(),
        apply_row(None)
    );
}

#[test]
fn a_control_apply_ref_takes_a_plan_hash_and_nothing_else() {
    let mut v = serde_json::to_value(apply_row(Some(plan()))).unwrap();
    for (bad, why) in [
        (json!({}), "missing field `plan_hash`"),
        (
            json!({ "plan_hash": PLAN, "files": [] }),
            "unknown field `files`",
        ),
        (json!({ "plan_hash": 1 }), "invalid type"),
        (json!(PLAN), "invalid type"),
    ] {
        v["control_apply"] = bad;
        let err = serde_json::from_value::<TodoItem>(v.clone()).unwrap_err();
        assert!(err.to_string().contains(why), "{err}");
    }
}
