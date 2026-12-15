//! Decisions about external effects use the current structured item, never its description.
use orch_contract::{ActionKind, ActionParams, ActionRequest, ActionStatus, Expect, TodoKind};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkError, Se4Decision};
use serde_json::{Value, json};

fn scenario(kind: TodoKind, decisions: &[&str], human: bool) -> Value {
    let snap = MockEngine::load("confirm_modal_human_only")
        .unwrap()
        .scenario_start();
    let choices: Vec<_> = decisions
        .iter()
        .map(|d| {
            json!({
                "value":d, "label":{"key":"action.se4_decide.label"}
            })
        })
        .collect();
    let mut data = json!({"about":"External decision", "snapshot":snap,
        "responses":[{"match":{"action":"se4_decide"}, "response":{
            "request_id":"", "status":"needs_confirm",
            "challenge":{"challenge_id":"ack","op":"se4_decide","human_only":human,
                "op_label":{"key":"action.se4_decide.label"},"expires_at":snap.at+90.0}
        }},{"match":{"action":"confirm"}, "response":{"request_id":"","status":"done"}}]});
    let row = &mut data["snapshot"]["todo"]["decide_now"][0];
    row["item_id"] = json!(format!("{}:7", kind.as_str()));
    row["kind"] = json!(kind);
    row["title"] = json!({"key":format!("todo.{}.title",kind.as_str())});
    row["actions"] = json!([{
        "action":"se4_decide","key":"enter","label":{"key":"action.se4_decide.label"},
        "human_only":false, "needs_confirm":true,"destructive":true,
        "params":[{"name":"decision","type":"choice","required":true,"choices":choices}]
    }]);
    data
}

fn connected(data: Value) -> EngineLink<MockEngine> {
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    link
}

fn raw(link: &EngineLink<MockEngine>, decision: &str) -> ActionRequest {
    let board = &link.snapshot().unwrap().todo;
    let item = board
        .decide_now
        .first()
        .or_else(|| board.fyi.first())
        .unwrap();
    ActionRequest {
        request_id: "decide".into(),
        action: ActionKind::Se4Decide,
        item_id: Some(item.item_id.clone()),
        target: item.target.clone(),
        params: ActionParams::Se4Decide {
            item_id: item.item_id.clone(),
            decision: decision.into(),
        },
        expect: Expect {
            snapshot_seq: None,
            item_version: Some(item.version),
            blueprint: None,
            merge_id: None,
        },
    }
}

#[test]
fn raw_decisions_require_a_current_actionable_item_and_an_offered_choice() {
    for fault in ["fyi", "wrong list", "not offered", "bad type", "ambiguous"] {
        let mut data = scenario(TodoKind::Se4Approval, &["approve"], true);
        let board = &mut data["snapshot"]["todo"];
        let row = &mut board["decide_now"][0];
        match fault {
            "fyi" => row["urgency"] = json!("fyi"),
            "wrong list" => {
                board["fyi"] = board["decide_now"].take();
                board["decide_now"] = json!([]);
            }
            "not offered" => {
                row["actions"][0]["params"][0]["choices"][0]["value"] = json!("reject")
            }
            "bad type" => row["actions"][0]["params"][0]["type"] = json!("text"),
            _ => row["actions"] = json!([row["actions"][0], row["actions"][0]]),
        }
        let mut link = connected(data);
        assert_eq!(
            link.act(&raw(&link, "approve")),
            Err(LinkError::InvalidAction),
            "{fault}"
        );
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn each_decision_is_bound_to_its_row_and_requires_one_explicit_confirmation() {
    for (kind, choice, value, human) in [
        (TodoKind::Se4Approval, Se4Decision::Approve, "approve", true),
        (TodoKind::Se4Approval, Se4Decision::Reject, "reject", false),
        (TodoKind::Se4Unknown, Se4Decision::Done, "done", true),
        (TodoKind::Se4Unknown, Se4Decision::NotDone, "not_done", true),
    ] {
        let mut data = scenario(kind, &[value], human);
        if !human {
            let row = &mut data["snapshot"]["todo"]["decide_now"][0];
            let mut approval = row["actions"][0].clone();
            approval["params"][0]["choices"][0]["value"] = json!("approve");
            approval["human_only"] = json!(true);
            row["actions"] = json!([approval, row["actions"][0]]);
        }
        let mut link = connected(data);
        let shown = link.snapshot().unwrap().todo.decide_now[0].clone();
        let now = link.snapshot().unwrap().at;
        let expected = raw(&link, value);
        let mut old = shown.clone();
        old.version += 1;
        assert_eq!(
            link.decide_se4("old".into(), &old, choice),
            Err(LinkError::InvalidAction)
        );
        assert_eq!(
            link.decide_se4("decide".into(), &shown, choice)
                .unwrap()
                .status,
            ActionStatus::NeedsConfirm
        );
        assert_eq!(link.challenge().unwrap().human_only, human);
        assert_eq!(link.client_mut().requests(), &[expected]);
        assert_eq!(
            link.confirm("ack", "yes".into(), now).unwrap().status,
            ActionStatus::Done
        );
        assert_eq!(
            link.confirm("ack", "again".into(), now),
            Err(LinkError::NoConfirmation)
        );
        assert_eq!(link.client_mut().requests().len(), 2);
    }
}

#[test]
fn an_offered_decision_cannot_cross_the_approval_and_outcome_types() {
    for (kind, choice) in [
        (TodoKind::Se4Approval, "done"),
        (TodoKind::Se4Unknown, "approve"),
    ] {
        let mut link = connected(scenario(kind, &[choice], true));
        assert_eq!(link.act(&raw(&link, choice)), Err(LinkError::InvalidAction));
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn a_response_cannot_skip_or_downgrade_the_required_challenge() {
    for (kind, choice) in [
        (TodoKind::Se4Approval, "approve"),
        (TodoKind::Se4Approval, "reject"),
        (TodoKind::Se4Unknown, "done"),
        (TodoKind::Se4Unknown, "not_done"),
    ] {
        for status in ["accepted", "done", "needs_confirm"] {
            if status == "needs_confirm" && choice == "reject" {
                continue;
            }
            let mut data = scenario(kind, &[choice], false);
            if status != "needs_confirm" {
                data["responses"][0]["response"] = json!({"request_id":"", "status":status});
            }
            let mut link = connected(data);
            assert_eq!(link.act(&raw(&link, choice)), Err(LinkError::Protocol));
            assert!(link.challenge().is_none());
            assert!(!link.writable());
        }
    }
}

#[test]
fn a_replaced_menu_cancels_the_challenge_even_if_the_version_is_reused() {
    let mut data = scenario(TodoKind::Se4Approval, &["approve"], true);
    let mut changed = data["snapshot"]["todo"]["decide_now"][0].clone();
    changed["actions"][0]["params"][0]["choices"][0]["value"] = json!("reject");
    data["script"] = json!([{"after_s":1.0,"event":{"kind":"todo_upsert","item":changed}}]);
    let mut link = connected(data);
    let now = link.snapshot().unwrap().at;
    link.act(&raw(&link, "approve")).unwrap();
    assert!(link.challenge().is_some());
    link.client_mut().play_to_end().unwrap();
    link.poll().unwrap();
    assert_eq!(
        link.confirm("ack", "too-late".into(), now + 1.0),
        Err(LinkError::NoConfirmation)
    );
    assert_eq!(link.client_mut().requests().len(), 1);
}
