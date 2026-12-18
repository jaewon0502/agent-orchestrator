//! Feedback acknowledgements and progress are distinct from snapshot updates (§25.5).
use orch_contract::{
    ActionParams, ActionResponse, ActionStatus, GoalPhase, Scalar, TargetRef, ids::Kind,
};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, FeedbackState, LinkError, Sync};
use serde_json::{Value, json};

fn connected(responses: Value) -> EngineLink<MockEngine> {
    let mut snapshot = MockEngine::load("s3_arena").unwrap().scenario_start();
    snapshot.phase0.clear();
    snapshot.goals[0].phase = GoalPhase::Running;
    for (id, phase) in [("G2", GoalPhase::Running), ("G3", GoalPhase::Done)] {
        let mut goal = snapshot.goals[0].clone();
        goal.goal_id = id.into();
        goal.phase = phase;
        snapshot.goals.push(goal);
    }
    let data =
        json!({"about":"Feedback on running goals", "snapshot":snapshot, "responses":responses});
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    link
}

fn accepted(goal: &str, id: &str, events: Value) -> Value {
    json!({
        "match":{"action":"feedback_submit","params":{"goal_id":goal}},
        "response":{"request_id":"","status":"accepted","receipt":{
            "receipt_id":id,"message":{"key":"action.feedback_submit.label"}
        }},
        "events":events
    })
}

fn signal(goal: &str, id: &str, state: &str, cards: &[&str]) -> Value {
    json!({
        "kind":"receipt", "goal_id":goal, "receipt_id":id, "state":state, "affected_cards":cards,
        "message":{"key":"action.feedback_submit.label","args":{"state":state}}
    })
}

#[test]
fn submission_preserves_the_selected_goal_and_text_until_the_engine_reports_application() {
    let mut link = connected(json!([accepted(
        "G2",
        "F12",
        json!([
            signal("G2", "F12", "received", &[]),
            signal("G2", "F12", "applied", &["C00015", "C00016"])
        ])
    )]));
    let text = "  G1은 그대로 두고\n검색을 추가해 줘  ";
    let before = link.snapshot().unwrap().seq;
    let reply = link.submit_feedback("ask".into(), "G2", text).unwrap();
    assert_eq!(reply.status, ActionStatus::Accepted);
    let req = &link.client_mut().requests()[0];
    assert_eq!(req.request_id, "ask");
    assert_eq!(req.target, Some(TargetRef::new(Kind::Goal, "G2").unwrap()));
    assert_eq!(
        req.params,
        ActionParams::FeedbackSubmit {
            goal_id: "G2".into(),
            text: text.into()
        }
    );
    assert_eq!(link.snapshot().unwrap().seq, before);
    assert_eq!(link.feedback().len(), 1);
    let received = &link.feedback()[0];
    assert_eq!(received.goal_id, "G2");
    assert_eq!(received.receipt_id, "F12");
    assert_eq!(received.state, FeedbackState::Received);
    assert!(received.affected_cards.is_empty());
    assert_eq!(received.message, reply.receipt.unwrap().message);

    assert_eq!(link.poll(), Ok(Sync::Events(2)));
    assert_eq!(link.feedback().len(), 1);
    let applied = &link.feedback()[0];
    assert_eq!(applied.state, FeedbackState::Applied);
    assert_eq!(applied.affected_cards, ["C00015", "C00016"]);
    assert_eq!(applied.message.args["state"], Scalar::Str("applied".into()));
    assert_eq!(link.poll(), Ok(Sync::Events(0)));
    assert_eq!(link.feedback()[0].state, FeedbackState::Applied);
}

#[test]
fn archiving_one_receipt_leaves_the_other_goal_alone_and_reconnect_clears_both() {
    let mut link = connected(json!([
        accepted("G1", "F1", json!([])),
        accepted(
            "G2",
            "F2",
            json!([
                signal("G1", "D7", "received", &[]),
                signal("G1", "F1", "archived", &[])
            ])
        )
    ]));
    link.submit_feedback("a".into(), "G1", "first").unwrap();
    link.submit_feedback("b".into(), "G2", "second").unwrap();
    assert_eq!(link.poll(), Ok(Sync::Events(2)));
    assert_eq!(link.feedback().len(), 2);
    for (id, state) in [
        ("F1", FeedbackState::Archived),
        ("F2", FeedbackState::Received),
    ] {
        let update = link.feedback().iter().find(|u| u.receipt_id == id).unwrap();
        assert_eq!(update.state, state);
        assert!(update.affected_cards.is_empty());
    }
    assert_eq!(link.connect(), Ok(Sync::Snapshot));
    assert!(link.feedback().is_empty());
}

#[test]
fn invalid_feedback_stays_local_and_rejections_leave_no_receipt() {
    let mut link = connected(json!([]));
    for (id, text) in [
        ("G1", " \n "),
        ("G3", "finished"),
        ("G4", "missing"),
        ("C00001", "card"),
    ] {
        assert_eq!(
            link.submit_feedback("bad".into(), id, text),
            Err(LinkError::InvalidAction)
        );
    }
    assert!(link.client_mut().requests().is_empty());
    let reply = link
        .submit_feedback("reject".into(), "G1", "first")
        .unwrap();
    assert_eq!(reply.status, ActionStatus::Rejected);
    let mut req = link.client_mut().requests()[0].clone();
    req.target = Some(TargetRef::new(Kind::Goal, "G2").unwrap());
    assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
    assert_eq!(link.client_mut().requests().len(), 1);
    assert!(link.feedback().is_empty());
}

#[test]
fn success_requires_a_feedback_receipt() {
    for response in [
        json!({"match":{"action":"feedback_submit"}, "response":{"request_id":"","status":"done"}}),
        accepted("G1", "D7", json!([])),
        accepted("G1", "F0", json!([])),
    ] {
        let mut link = connected(json!([response]));
        assert_eq!(
            link.submit_feedback("ask".into(), "G1", "first"),
            Err(LinkError::Protocol)
        );
        assert!(link.feedback().is_empty());
        assert!(!link.writable());
    }
}

fn confirmable(events: Value, receipt: Value) -> EngineLink<MockEngine> {
    connected(confirmation_steps(events, receipt))
}

fn confirmation_steps(events: Value, receipt: Value) -> Value {
    let now = MockEngine::load("s3_arena").unwrap().scenario_start().at;
    json!([
        {"match":{"action":"feedback_submit"},"response":{
            "request_id":"","status":"needs_confirm","challenge":{
                "challenge_id":"feedback","op":"feedback_submit","human_only":true,
                "op_label":{"key":"action.feedback_submit.label"},"expires_at":now + 120.0
            }
        },"events":events},
        {"match":{"action":"confirm","params":{"challenge_id":"feedback"}},
            "response":{"request_id":"","status":"accepted","receipt":receipt}}
    ])
}

fn refused() -> Value {
    json!({"code":"refused","message":{"key":"error.refused"}})
}

fn with_reply(step: &Value, confirmed: bool) -> EngineLink<MockEngine> {
    if !confirmed {
        return connected(json!([step]));
    }
    let mut steps = confirmation_steps(json!([]), Value::Null);
    steps[1]["response"] = step["response"].clone();
    connected(steps)
}

fn submit(link: &mut EngineLink<MockEngine>, confirmed: bool) -> Result<ActionResponse, LinkError> {
    let first = link.submit_feedback("ask".into(), "G1", "new idea");
    if !confirmed {
        return first;
    }
    assert_eq!(first.unwrap().status, ActionStatus::NeedsConfirm);
    link.confirm("feedback", "ok".into(), link.snapshot().unwrap().at)
}

fn assert_invalid_reply(mut link: EngineLink<MockEngine>, confirmed: bool) {
    let result = submit(&mut link, confirmed);
    assert_eq!(result, Err(LinkError::Protocol));
    assert!(link.feedback().is_empty() && link.challenge().is_none());
    assert!(link.snapshot().is_none() && !link.writable());
    assert_eq!(
        link.client_mut().requests().len(),
        if confirmed { 2 } else { 1 }
    );
}

#[test]
fn a_feedback_receipt_cannot_override_an_error_or_an_unrelated_result() {
    for status in [ActionStatus::Accepted, ActionStatus::Done] {
        for (field, value) in [
            ("error", refused()),
            ("result", json!({"kind":"goal","goal_id":"G1"})),
        ] {
            let mut direct = accepted("G1", "F12", json!([]));
            direct["response"]["status"] = json!(status);
            direct["response"][field] = value;
            for confirmed in [false, true] {
                assert_invalid_reply(with_reply(&direct, confirmed), confirmed);
            }
        }
    }
}

#[test]
fn a_feedback_prompt_cannot_also_report_an_outcome() {
    let accepted = accepted("G1", "F12", json!([]));
    for (field, value) in [
        ("receipt", accepted["response"]["receipt"].clone()),
        ("error", refused()),
        ("result", json!({"kind":"goal","goal_id":"G1"})),
    ] {
        let mut steps = confirmation_steps(json!([]), Value::Null);
        steps[0]["response"][field] = value;
        assert_invalid_reply(connected(steps), false);
    }
}

#[test]
fn declined_feedback_accepts_an_error_but_no_receipt() {
    for status in [ActionStatus::Rejected, ActionStatus::Stale] {
        let mut step = accepted("G1", "F12", json!([]));
        step["response"]["status"] = json!(status);
        step["response"]["error"] = refused();
        for confirmed in [true, false] {
            assert_invalid_reply(with_reply(&step, confirmed), confirmed);
        }

        step["response"]["receipt"] = Value::Null;
        for confirmed in [false, true] {
            let mut link = with_reply(&step, confirmed);
            let reply = submit(&mut link, confirmed).unwrap();
            assert_eq!(reply.status, status);
            assert_eq!(reply.error.unwrap().code, "refused");
            assert!(link.writable() && link.feedback().is_empty());
        }
    }
}

#[test]
fn done_can_acknowledge_feedback_with_a_receipt() {
    let mut step = accepted("G1", "F12", json!([]));
    step["response"]["status"] = json!("done");
    for confirmed in [false, true] {
        let mut link = with_reply(&step, confirmed);
        assert_eq!(
            submit(&mut link, confirmed).unwrap().status,
            ActionStatus::Done
        );
        assert_eq!(link.feedback().len(), 1);
        assert_eq!(link.feedback()[0].receipt_id, "F12");
        assert_eq!(link.feedback()[0].state, FeedbackState::Received);
    }
}

#[test]
fn confirmed_feedback_checks_the_final_receipt_against_the_original_goal() {
    for id in ["F3", "D3", ""] {
        let receipt = (!id.is_empty()).then(|| {
            json!({
                "receipt_id":id, "message":{"key":"action.feedback_submit.label"}
            })
        });
        let mut link = confirmable(json!([]), json!(receipt));
        let reply = link
            .submit_feedback("ask".into(), "G2", "new idea")
            .unwrap();
        assert_eq!(reply.status, ActionStatus::NeedsConfirm);
        assert!(link.feedback().is_empty() && link.writable());
        let result = link.confirm("feedback", "ok".into(), link.snapshot().unwrap().at);
        if id == "F3" {
            assert_eq!(result.unwrap().status, ActionStatus::Accepted);
            assert_eq!(link.feedback()[0].receipt_id, id);
            assert_eq!(link.feedback()[0].goal_id, "G2");
            assert_eq!(link.feedback()[0].state, FeedbackState::Received);
        } else {
            assert_eq!(result, Err(LinkError::Protocol));
            assert!(!link.writable() && link.feedback().is_empty());
        }
    }
}

#[test]
fn feedback_confirmation_expires_when_its_goal_stops_running() {
    let mut link = confirmable(
        json!([{
            "kind":"goal_phase","goal_id":"G1","prev":"running","phase":"briefing"
        }]),
        Value::Null,
    );
    link.submit_feedback("ask".into(), "G1", "new idea")
        .unwrap();
    assert_eq!(link.poll(), Ok(Sync::Events(1)));
    assert_eq!(
        link.confirm("feedback", "ok".into(), link.snapshot().unwrap().at),
        Err(LinkError::NoConfirmation)
    );
    assert_eq!(link.client_mut().requests().len(), 1);
    assert!(link.writable());
}
