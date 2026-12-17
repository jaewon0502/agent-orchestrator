//! Fields added after the contract was fixed (DESIGN.md §27.1 '판 고정 뒤 더한 칸'), both ways:
//! a peer built before a field reads what a newer peer writes while the field is `None`, and a
//! newer peer reads what an older one wrote. Today the one such field is `TodoItem.proof`
//! (§27.4, change note `20261216-todo-proof-ref.md`).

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
