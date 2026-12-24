//! Hold recovery is offered by a diagnosis, reached through a versioned todo query.
use orch_client::EngineClient;
use orch_contract::{
    ActionKind, ActionParams as P, ActionRequest, ActionStatus, CardState, Expect, HoldBrief,
    HoldKind, TodoItem,
};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkError};
use serde_json::{Value, json};

const CARD: &str = "C00011";
const ROUTE: &str = "worker.alt";

fn scenario() -> Value {
    let mut mock = MockEngine::load("s3_arena").unwrap();
    mock.play_to_end().unwrap();
    mock.act(&ActionRequest {
        request_id: "launch".into(),
        action: ActionKind::LaunchNow,
        target: None,
        item_id: None,
        params: P::LaunchNow {},
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    })
    .unwrap();
    let mut snapshot = mock.state().clone();
    let now = snapshot.at;
    let card = &mut snapshot.cards[0];
    assert_eq!(card.card_id, CARD);
    card.state = CardState::Held;
    card.hold = Some(HoldBrief {
        hold_kind: HoldKind::Strikes,
        strikes: 3,
        since: now,
    });
    card.attempt_id = None;
    card.attempt_mode = None;
    card.arena_peer = None;
    let title = json!({"key":"todo.unhold.title"});
    let action = |op: &str, human: bool| {
        json!({
            "action":op,"key":op,"label":{"key":format!("action.{op}.label")},
            "human_only":human,"needs_confirm":true,"destructive":false
        })
    };
    let report = json!({
        "card_id":CARD,"lineage_id":card.lineage_id,"lineage_name":card.lineage_name,
        "hold_kind":"strikes","strikes":3,"summary":[title,title,title],
        "judge_notes":[],"attempts":[],"log_tail":[],
        "diff":{"base_short":"aaa","head_short":"bbb","files":[],"truncated":false},
        "routes":[{"offering_id":ROUTE,"vendor":"fake","label":title}],
        "actions":[action("hold_retry_route",true),action("hold_retry_hint",true),
            action("hold_skip_card",false)],
        "blocked_dependents":0,"recommended_route":null,"recommended_reason":null,
        "premise_report":null,"same_gate":null
    });
    snapshot.todo.decide_now = vec![
        serde_json::from_value(json!({
            "item_id":"unhold:C00011","version":4,"kind":"unhold","urgency":"decide_now",
            "level":"warn","target":{"kind":"C","id":CARD},"created_at":now,"title":title,
            "detail":null,"actions":[{"query":"diagnosis","key":"enter","label":title,
                "human_only":false,"needs_confirm":false,"destructive":false}]
        }))
        .unwrap(),
    ];
    let challenge = |op: &str, human: bool| {
        json!({
            "match":{"action":op},"response":{"request_id":"","status":"needs_confirm",
                "challenge":{"challenge_id":"ch","op":op,"op_label":title,"human_only":human,
                    "expires_at":now+120.0}}
        })
    };
    json!({
        "about":"Recovery options on the selected held card", "snapshot":snapshot,
        "queries":{"diagnosis":report},
        "responses":[challenge("hold_retry_route",true),challenge("hold_skip_card",false),
            {"match":{"action":"confirm","params":{"challenge_id":"ch"}},
             "response":{"request_id":"","status":"accepted"}}]
    })
}

fn connected(data: &Value) -> (EngineLink<MockEngine>, TodoItem) {
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    let item = link.snapshot().unwrap().todo.decide_now[0].clone();
    (link, item)
}

fn route(card: &str, offering: &str) -> P {
    P::HoldRetryRoute {
        card_id: card.into(),
        offering_id: offering.into(),
    }
}

#[test]
fn route_and_skip_keep_their_confirmation_across_a_heartbeat() {
    let skip = P::HoldSkipCard {
        card_id: CARD.into(),
    };
    for (params, human) in [(route(CARD, ROUTE), true), (skip, false)] {
        let mut data = scenario();
        data["script"] = json!([{"after_s":1.0,"event":{"kind":"heartbeat"}}]);
        let (mut link, item) = connected(&data);
        let d = link.diagnosis(&item).unwrap();
        assert_eq!(d.report().card_id, CARD);
        assert!(link.client_mut().requests().is_empty());
        let reply = link
            .act_on_diagnosis("try".into(), &d, params.clone())
            .unwrap();
        assert_eq!(reply.status, ActionStatus::NeedsConfirm);
        let req = &link.client_mut().requests()[0];
        assert_eq!(req.params, params);
        assert_eq!(req.target, item.target);
        assert_eq!(req.item_id.as_ref(), Some(&item.item_id));
        assert_eq!(req.expect.item_version, Some(item.version));
        link.client_mut().play_to_end().unwrap();
        link.poll().unwrap();
        assert_eq!(link.challenge().unwrap().human_only, human);
        let now = link.snapshot().unwrap().at;
        assert_eq!(
            link.confirm("ch", "ok".into(), now).unwrap().status,
            ActionStatus::Accepted
        );
    }
}

#[test]
fn diagnosis_rejects_wrong_cards_routes_missing_actions_and_empty_hints_locally() {
    let (mut link, item) = connected(&scenario());
    let d = link.diagnosis(&item).unwrap();
    for params in [
        route("C00012", ROUTE),
        route(CARD, "unavailable"),
        P::HoldOpenWorkspace {
            card_id: CARD.into(),
        },
        P::HoldRetryHint {
            card_id: CARD.into(),
            hint: "  \n ".into(),
        },
    ] {
        assert_eq!(
            link.act_on_diagnosis("bad".into(), &d, params),
            Err(LinkError::InvalidAction)
        );
    }
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn a_mismatched_report_disconnects_without_sending_an_action() {
    let mut data = scenario();
    data["queries"]["diagnosis"]["card_id"] = json!("C00012");
    let (mut link, item) = connected(&data);
    assert!(matches!(link.diagnosis(&item), Err(LinkError::Protocol)));
    assert!(!link.writable());
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn diagnosis_checks_the_embedded_diff_and_judge_origins() {
    for case in ["valid", "hunks", "note", "parent", "count"] {
        let mut data = scenario();
        let report = &mut data["queries"]["diagnosis"];
        report["diff"]["files"] = json!([{
            "path":"src/lib.rs","status":"M","added":1,"removed":0,"truncated":false,
            "hunks":{"text":"+ line","origin":"worker","tainted":true}
        }]);
        report["judge_notes"] = json!([{"text":"note","origin":"model","tainted":true}]);
        // Both origins are tainted. Only the field's own role distinguishes them.
        match case {
            "hunks" => report["diff"]["files"][0]["hunks"]["origin"] = json!("model"),
            "note" => report["judge_notes"][0]["origin"] = json!("worker"),
            "parent" => report["diff"]["files"][0]["path"] = json!("../lib.rs"),
            "count" => report["diff"]["files"][0]["added"] = json!(-1),
            _ => {}
        }
        serde_json::from_value::<orch_contract::FailureDiagnosis>(report.clone()).unwrap();
        let (mut link, item) = connected(&data);
        let reply = link.diagnosis(&item);
        if case == "valid" {
            let diagnosis = reply.unwrap();
            assert_eq!(diagnosis.report().diff.files.len(), 1);
            assert_eq!(diagnosis.report().judge_notes.len(), 1);
            assert!(link.writable());
        } else {
            assert!(matches!(reply, Err(LinkError::Protocol)), "{case}");
            assert!(link.snapshot().is_none());
        }
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn identical_rows_after_reconnect_and_new_row_versions_require_a_fresh_diagnosis() {
    for reconnect in [false, true] {
        let mut data = scenario();
        let mut newer = data["snapshot"]["todo"]["decide_now"][0].clone();
        newer["version"] = json!(5);
        data["script"] = json!([{"after_s":1.0,"event":{"kind":"todo_upsert","item":newer}}]);
        let (mut link, item) = connected(&data);
        let d = link.diagnosis(&item).unwrap();
        if reconnect {
            link.connect().unwrap();
        } else {
            link.client_mut().play_to_end().unwrap();
            link.poll().unwrap();
        }
        assert_eq!(
            link.act_on_diagnosis("old".into(), &d, route(CARD, ROUTE)),
            Err(LinkError::InvalidAction)
        );
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn a_retry_route_cannot_downgrade_human_confirmation() {
    let mut data = scenario();
    data["responses"][0]["response"]["challenge"]["human_only"] = json!(false);
    let (mut link, item) = connected(&data);
    let d = link.diagnosis(&item).unwrap();
    assert_eq!(
        link.act_on_diagnosis("try".into(), &d, route(CARD, ROUTE)),
        Err(LinkError::Protocol)
    );
    assert!(link.challenge().is_none());
}

fn row_request(item: &TodoItem, params: P) -> ActionRequest {
    ActionRequest {
        request_id: "r".into(),
        action: params.action(),
        params,
        item_id: Some(item.item_id.clone()),
        target: item.target.clone(),
        expect: Expect {
            item_version: Some(item.version),
            snapshot_seq: None,
            blueprint: None,
            merge_id: None,
        },
    }
}

fn offer(data: &mut Value, op: &str, human: bool) {
    let label = json!({"key":format!("action.{op}.label")});
    data["snapshot"]["todo"]["decide_now"][0]["actions"] = json!([{
        "action":op,"key":"enter","label":label,"human_only":false,"needs_confirm":false,"destructive":false
    }]);
    data["responses"][0]["match"]["action"] = json!(op);
    data["responses"][0]["response"]["challenge"]["op"] = json!(op);
    data["responses"][0]["response"]["challenge"]["human_only"] = json!(human);
}

#[test]
fn raw_actions_cannot_invent_a_report_option_but_explicit_row_actions_work() {
    let mut data = scenario();
    let (mut link, item) = connected(&data);
    let skip = row_request(
        &item,
        P::HoldSkipCard {
            card_id: CARD.into(),
        },
    );
    assert_eq!(link.act(&skip), Err(LinkError::InvalidAction));
    assert!(link.client_mut().requests().is_empty());
    offer(&mut data, "hold_skip_card", false);
    let (mut link, _) = connected(&data);
    assert_eq!(link.act(&skip).unwrap().status, ActionStatus::NeedsConfirm);
    data["responses"][0]["response"] = json!({"request_id":"","status":"done"});
    let (mut link, _) = connected(&data);
    assert_eq!(link.act(&skip), Err(LinkError::Protocol));
}

#[test]
fn a_new_hold_or_an_edited_card_invalidates_pending_recovery() {
    for edit in [false, true] {
        let mut data = scenario();
        let mut card = data["snapshot"]["cards"][0].clone();
        let params = if edit {
            offer(&mut data, "hold_edit_card", true);
            card["title"]["text"] = json!("new revision");
            P::HoldEditCard {
                card_id: CARD.into(),
                card_json: "{}".into(),
                base_hash: None,
            }
        } else {
            offer(&mut data, "hold_retry_hint", true);
            card["hold"]["since"] = json!(card["hold"]["since"].as_f64().unwrap() + 1.0);
            P::HoldRetryHint {
                card_id: CARD.into(),
                hint: "check input".into(),
            }
        };
        data["script"] = json!([{"after_s":1.0,"event":{"kind":"card_upsert","card":card}}]);
        let (mut link, item) = connected(&data);
        assert_eq!(
            link.act(&row_request(&item, params)).unwrap().status,
            ActionStatus::NeedsConfirm
        );
        link.client_mut().play_to_end().unwrap();
        link.poll().unwrap();
        assert!(link.challenge().is_none());
    }
}

#[test]
fn a_replan_requires_the_report_and_human_confirmation_on_the_same_card() {
    let mut data = scenario();
    offer(&mut data, "hold_accept_replan", true);
    let text = data["snapshot"]["cards"][0]["title"].clone();
    let mut mock = MockEngine::load("s3_arena").unwrap();
    mock.play_to_end().unwrap();
    let plan = mock.state().phase0[0].plan.as_ref().unwrap();
    for (id, has_plan, ok) in [
        (CARD, false, false),
        ("C00012", true, false),
        (CARD, true, true),
    ] {
        data["snapshot"]["todo"]["decide_now"][0]["premise_report"] = json!({
            "card_id":id,"attempt_id":"A21","premise":text,"evidence":text,"proposal":text,
            "reviewer":null,"replan":has_plan.then_some(plan),"weakens_acceptance":false
        });
        let (mut link, item) = connected(&data);
        let req = row_request(
            &item,
            P::HoldAcceptReplan {
                card_id: CARD.into(),
            },
        );
        if ok {
            assert_eq!(link.act(&req).unwrap().status, ActionStatus::NeedsConfirm);
            assert!(link.challenge().unwrap().human_only);
        } else {
            assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
            assert!(link.client_mut().requests().is_empty());
        }
    }
}

#[test]
fn releasing_a_one_way_hold_requires_confirmation_and_cannot_release_other_holds() {
    let mut data = scenario();
    offer(&mut data, "one_way_approve", false);
    let (mut link, item) = connected(&data);
    let req = row_request(
        &item,
        P::OneWayApprove {
            card_id: CARD.into(),
        },
    );
    assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
    data["snapshot"]["cards"][0]["hold"]["hold_kind"] = json!("one_way");
    let (mut link, _) = connected(&data);
    assert_eq!(link.act(&req).unwrap().status, ActionStatus::NeedsConfirm);
    data["responses"][0]["response"] = json!({"request_id":"","status":"accepted"});
    let (mut link, _) = connected(&data);
    assert_eq!(link.act(&req), Err(LinkError::Protocol));
}

#[test]
fn diagnosis_checks_test_names_even_in_later_attempts() {
    let mut mock = MockEngine::load("hold_three_strikes").unwrap();
    let attempts = mock
        .query("diagnosis", &json!({"card_id":"C00014"}))
        .unwrap()["attempts"]
        .clone();
    for origin in ["worker", "model", "engine"] {
        let mut data = scenario();
        let report = &mut data["queries"]["diagnosis"];
        report["attempts"] = attempts.clone();
        // Keep the first attempt valid and the middle attempt empty.
        report["attempts"][2]["failed_tests"][0]["origin"] = json!(origin);
        serde_json::from_value::<orch_contract::FailureDiagnosis>(report.clone()).unwrap();
        let (mut link, item) = connected(&data);
        let result = link.diagnosis(&item);
        if origin == "worker" {
            assert_eq!(result.unwrap().report().attempts.len(), 3);
            assert!(link.writable());
        } else {
            assert!(matches!(result, Err(LinkError::Protocol)), "{origin}");
            assert!(link.snapshot().is_none());
        }
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn a_blocked_card_opens_the_workspace_from_its_diagnosis() {
    let mut mock = MockEngine::load("hold_blocked").unwrap();
    mock.play_to_end().unwrap();
    let mut link = EngineLink::new(mock);
    link.connect().unwrap();
    let item = link
        .snapshot()
        .unwrap()
        .todo
        .decide_now
        .iter()
        .find(|i| i.item_id == "unhold:C00012")
        .unwrap()
        .clone();
    let diagnosis = link.diagnosis(&item).unwrap();
    let reply = link
        .act_on_diagnosis(
            "open".into(),
            &diagnosis,
            P::HoldOpenWorkspace {
                card_id: diagnosis.report().card_id.clone(),
            },
        )
        .unwrap();
    assert_eq!(reply.status, ActionStatus::Done);
    assert!(
        matches!(reply.result, Some(orch_contract::ActionResult::WorkspacePath { path, .. })
        if path == "/work/orch-state/human/C00012")
    );
}

#[test]
fn workspace_reply_requires_a_usable_path_only_on_success() {
    let workspace = |path: &str| json!({"kind":"workspace_path","path":path});
    for (status, result, valid) in [
        ("done", workspace("/work/state/human/C00011"), true),
        ("done", Value::Null, false),
        ("done", workspace("relative"), false),
        ("done", workspace("/work/../other"), false),
        ("done", workspace("/work/dir\nname"), false),
        ("rejected", workspace("/work/state/human/C00011"), false),
        ("stale", Value::Null, true),
        ("rejected", Value::Null, true),
    ] {
        let mut data = scenario();
        offer(&mut data, "hold_open_workspace", false);
        data["responses"][0]["response"] = json!({"request_id":"","status":status,"result":result});
        let (mut link, item) = connected(&data);
        let reply = link.act(&row_request(
            &item,
            P::HoldOpenWorkspace {
                card_id: CARD.into(),
            },
        ));
        if valid {
            assert_eq!(reply.unwrap().status.as_str(), status);
        } else {
            assert_eq!(reply, Err(LinkError::Protocol), "{status} {result}");
            assert!(link.snapshot().is_none());
        }
        assert_eq!(link.client_mut().requests().len(), 1);
    }
}

#[test]
fn retry_rejects_an_error_in_the_prompt_or_the_confirmation() {
    for step in [0, 2] {
        let mut data = scenario();
        data["responses"][step]["response"]["error"] =
            json!({"code":"refused","message":{"key":"error.refused"}});
        let (mut link, item) = connected(&data);
        let diagnosis = link.diagnosis(&item).unwrap();
        let reply = link.act_on_diagnosis("retry".into(), &diagnosis, route(CARD, ROUTE));
        let result = if step == 0 {
            reply
        } else {
            let ch = reply.unwrap().challenge.unwrap();
            let now = link.snapshot().unwrap().at;
            link.confirm(&ch.challenge_id, "ok".into(), now)
        };
        assert_eq!(result, Err(LinkError::Protocol));
        assert!(link.challenge().is_none());
        assert!(link.snapshot().is_none());
        assert_eq!(
            link.client_mut().requests().len(),
            if step == 0 { 1 } else { 2 }
        );
    }
}

#[test]
fn violations_belong_to_card_edits_but_not_workspace_completion() {
    for (op, params) in [
        (
            "hold_edit_card",
            P::HoldEditCard {
                card_id: CARD.into(),
                card_json: "{}".into(),
                base_hash: None,
            },
        ),
        (
            "hold_workspace_done",
            P::HoldWorkspaceDone {
                card_id: CARD.into(),
                note: None,
            },
        ),
    ] {
        let mut data = scenario();
        offer(&mut data, op, true);
        data["responses"][2]["response"] = json!({"request_id":"","status":"rejected",
            "result":{"kind":"violations","violations":[]}});
        let (mut link, item) = connected(&data);
        let ch = link
            .act(&row_request(&item, params))
            .unwrap()
            .challenge
            .unwrap();
        let now = link.snapshot().unwrap().at;
        let result = link.confirm(&ch.challenge_id, "ok".into(), now);
        if op == "hold_edit_card" {
            assert_eq!(result.unwrap().status, ActionStatus::Rejected);
        } else {
            assert_eq!(result, Err(LinkError::Protocol));
        }
    }
}
