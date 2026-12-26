//! Goal actions use the current session, goal and briefing (§24.3, §25).
use orch_contract::{
    ActionParams as P, ActionRequest, ActionResult, ActionStatus, ApprovalMode, BlueprintRef,
    Expect, GoalPhase, Snapshot, TargetRef, ids::Kind,
};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkError, Sync};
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

fn connected(mock: MockEngine) -> EngineLink<MockEngine> {
    let mut link = EngineLink::new(mock);
    link.connect().unwrap();
    link
}

fn replying(snapshot: &Snapshot, action: &str, response: Value) -> EngineLink<MockEngine> {
    with_events(snapshot, action, response, json!([]))
}

fn with_events(
    snapshot: &Snapshot,
    action: &str,
    mut response: Value,
    events: Value,
) -> EngineLink<MockEngine> {
    response["request_id"] = json!("");
    let data = json!({"about":"Goal decisions","snapshot":snapshot,
        "responses":[{"match":{"action":action},"response":response,"events":events}]});
    connected(MockEngine::from_json(&data.to_string()).unwrap())
}

#[test]
fn cancel_needs_a_unique_intake_or_questioning_session() {
    let mut mock = MockEngine::load("s0_three_questions").unwrap();
    let intake = mock.scenario_start();
    mock.play_to_end().unwrap();
    let mut cancel = request(P::Phase0Cancel {});
    for snapshot in [&intake, mock.state()] {
        let mut link = replying(snapshot, "phase0_cancel", json!({"status":"done"}));
        assert_eq!(link.act(&cancel).unwrap().status, ActionStatus::Done);
    }

    let mut two = intake;
    let mut other = two.goals[0].clone();
    other.goal_id = "G2".into();
    two.goals.push(other);
    let mut session = two.phase0[0].clone();
    session.goal_id = "G2".into();
    two.phase0.push(session);
    let mut link = replying(&two, "phase0_cancel", json!({"status":"done"}));
    assert_eq!(link.act(&cancel), Err(LinkError::InvalidAction));
    cancel.target = Some(TargetRef::new(Kind::Goal, "G2").unwrap());
    assert_eq!(link.act(&cancel).unwrap().status, ActionStatus::Done);
    assert_eq!(link.client_mut().requests().len(), 1);

    let mut link = connected(MockEngine::load("s1_web").unwrap());
    assert_eq!(
        link.act(&request(P::Phase0Cancel {})),
        Err(LinkError::InvalidAction)
    );
    assert!(link.client_mut().requests().is_empty());
}

fn approval(goal_id: &str) -> ActionRequest {
    request(P::GoalSetApprovalMode {
        goal_id: goal_id.into(),
        mode: ApprovalMode::Auto,
    })
}

fn approval_dialog(snapshot: &Snapshot, events: Value) -> EngineLink<MockEngine> {
    with_events(
        snapshot,
        "goal_set_approval_mode",
        json!({
            "status":"needs_confirm","challenge":{"challenge_id":"mode","op":"goal_set_approval_mode",
            "op_label":{"key":"action.goal_set_approval_mode.label"},"human_only":false,"expires_at":snapshot.at+120.0}
        }),
        events,
    )
}

#[test]
fn cancel_and_approval_reject_unrelated_expectations_before_sending() {
    let intake = MockEngine::load("s0_three_questions")
        .unwrap()
        .scenario_start();
    let running = MockEngine::load("s5_web").unwrap().scenario_start();
    let cancel = request(P::Phase0Cancel {});
    let mut cancel_link = replying(&intake, "phase0_cancel", json!({"status":"done"}));
    let mut mode_link = approval_dialog(&running, json!([]));
    for (link, valid, expected) in [
        (&mut cancel_link, cancel, ActionStatus::Done),
        (&mut mode_link, approval("G3"), ActionStatus::NeedsConfirm),
    ] {
        let mut merge = valid.clone();
        merge.expect.merge_id = Some("M1".into());
        let mut revision = valid.clone();
        revision.expect.blueprint = Some(BlueprintRef {
            goal_id: link.snapshot().unwrap().goals[0].goal_id.clone(),
            version: 1,
            hash: "stale".into(),
        });
        for invalid in [merge, revision] {
            assert_eq!(link.act(&invalid), Err(LinkError::InvalidAction));
        }
        assert!(link.client_mut().requests().is_empty());
        assert_eq!(link.act(&valid).unwrap().status, expected);
    }
}

#[test]
fn changing_approval_requires_a_challenge_even_in_the_running_goal_menu() {
    let snapshot = MockEngine::load("s5_web").unwrap().scenario_start();
    assert_eq!(snapshot.goals[0].phase, GoalPhase::Running);
    let mut link = approval_dialog(&snapshot, json!([]));
    let mut wrong = approval("G3");
    wrong.target = Some(TargetRef::new(Kind::Goal, "G1").unwrap());
    for bad in [wrong, approval("C00009"), approval("G1")] {
        assert_eq!(link.act(&bad), Err(LinkError::InvalidAction));
    }
    assert_eq!(
        link.act(&approval("G3")).unwrap().status,
        ActionStatus::NeedsConfirm
    );
    assert_eq!(link.client_mut().requests().len(), 1);

    let mut link = replying(
        &snapshot,
        "goal_set_approval_mode",
        json!({"status":"done"}),
    );
    assert_eq!(link.act(&approval("G3")), Err(LinkError::Protocol));
    assert!(link.snapshot().is_none());
}

#[test]
fn approval_tracks_the_selected_goals_phase_mode_and_revision() {
    let mut mock = MockEngine::load("s1_web").unwrap();
    mock.play_to_end().unwrap();
    let snapshot = mock.state();
    let mut session = snapshot.phase0[0].clone();
    let bp = session.blueprint.as_mut().unwrap();
    let mut req = approval(&bp.goal_id);
    req.expect.blueprint = Some(BlueprintRef {
        goal_id: bp.goal_id.clone(),
        version: bp.version,
        hash: bp.hash.clone(),
    });
    bp.version += 1;
    let mut goal = snapshot.goals[0].clone();
    goal.approval_mode = ApprovalMode::Auto;
    let mut moved_session = snapshot.phase0[0].clone();
    moved_session.phase = GoalPhase::Preparing;
    assert_ne!(moved_session.phase, snapshot.goals[0].phase);
    for events in [
        json!([{"kind":"goal_phase","goal_id":goal.goal_id,"prev":goal.phase,"phase":"cancelled"}]),
        // Restoring the original mode later in the same poll must not revive the dialog.
        json!([{"kind":"goal_upsert","goal":goal},{"kind":"goal_upsert","goal":snapshot.goals[0]}]),
        json!([{"kind":"phase0_update","session":session}]),
        // A restored session phase cannot revive approval, even with the same blueprint.
        json!([{"kind":"phase0_update","session":moved_session},{"kind":"phase0_update","session":snapshot.phase0[0]}]),
    ] {
        let count = events.as_array().unwrap().len();
        let mut link = approval_dialog(snapshot, events);
        assert_eq!(link.act(&req).unwrap().status, ActionStatus::NeedsConfirm);
        assert_eq!(link.poll(), Ok(Sync::Events(count)));
        assert_eq!(
            link.confirm("mode", "ack".into(), snapshot.at),
            Err(LinkError::NoConfirmation)
        );
        assert_eq!(link.client_mut().requests().len(), 1);
    }
    goal.goal_id = "G2".into();
    let mut link = approval_dialog(snapshot, json!([{"kind":"goal_upsert","goal":goal}]));
    link.act(&req).unwrap();
    assert_eq!(link.poll(), Ok(Sync::Events(1)));
    assert!(link.challenge().is_some());
}

#[test]
fn a_supplied_blueprint_revision_cannot_drift_across_goals() {
    let mut mock = MockEngine::load("s1_web").unwrap();
    mock.play_to_end().unwrap();
    let bp = mock.state().phase0[0].blueprint.as_ref().unwrap();
    let mut req = approval(&bp.goal_id);
    req.expect.blueprint = Some(BlueprintRef {
        goal_id: "G2".into(),
        version: bp.version,
        hash: bp.hash.clone(),
    });
    let mut link = connected(mock);
    assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn approval_rejects_duplicate_goals_duplicate_sessions_and_closed_goals() {
    let mut mock = MockEngine::load("s1_web").unwrap();
    mock.play_to_end().unwrap();
    let snapshot = mock.state().clone();
    let bp = snapshot.phase0[0].blueprint.as_ref().unwrap();
    let mut req = approval(&bp.goal_id);
    req.expect.blueprint = Some(BlueprintRef {
        goal_id: bp.goal_id.clone(),
        version: bp.version,
        hash: bp.hash.clone(),
    });
    let mut unrevised = req.clone();
    unrevised.expect.blueprint = None;
    let refused = |s: &Snapshot, req: &ActionRequest| {
        let mut link = approval_dialog(s, json!([]));
        assert_eq!(link.act(req), Err(LinkError::InvalidAction));
        assert!(link.client_mut().requests().is_empty());
    };
    assert_eq!(
        approval_dialog(&snapshot, json!([]))
            .act(&req)
            .unwrap()
            .status,
        ActionStatus::NeedsConfirm
    );

    // Two sessions that both match the displayed revision do not identify one blueprint.
    let mut sessions = snapshot.clone();
    sessions.phase0.push(sessions.phase0[0].clone());
    refused(&sessions, &req);

    let mut goals = snapshot.clone();
    goals.goals.push(goals.goals[0].clone());
    refused(&goals, &req);
    refused(&goals, &unrevised);

    for phase in [
        GoalPhase::Cancelled,
        GoalPhase::Done,
        GoalPhase::Landed,
        GoalPhase::SeedOnly,
    ] {
        let mut closed = snapshot.clone();
        closed.goals[0].phase = phase;
        refused(&closed, &unrevised);
    }
}

#[test]
fn followup_is_available_after_landing_or_completion_but_not_abandonment() {
    let mut snapshot = MockEngine::load("s5_undo_goal").unwrap().scenario_start();
    snapshot.limits.clear();
    assert_eq!(snapshot.goals[0].goal_id, "G3");
    assert_eq!(snapshot.goals[0].phase, GoalPhase::Landed);
    let req = request(P::GoalFollowup {
        goal_id: "G3".into(),
    });
    for phase in [
        GoalPhase::Landed,
        GoalPhase::Done,
        GoalPhase::Cancelled,
        GoalPhase::SeedOnly,
    ] {
        snapshot.goals[0].phase = phase;
        let mut link = replying(&snapshot, "goal_followup", json!({"status":"accepted"}));
        if matches!(phase, GoalPhase::Landed | GoalPhase::Done) {
            assert_eq!(link.act(&req).unwrap().status, ActionStatus::Accepted);
            assert_eq!(link.client_mut().requests(), std::slice::from_ref(&req));
        } else {
            assert_eq!(link.act(&req), Err(LinkError::InvalidAction), "{phase:?}");
            assert!(link.client_mut().requests().is_empty());
        }
    }
}

#[test]
fn a_refused_followup_keeps_the_completed_goal_without_starting_an_intake() {
    let mut source = connected(MockEngine::load("s5_web").unwrap());
    source.client_mut().play_to_end().unwrap();
    source.poll().unwrap();
    let before = source.snapshot().unwrap();
    let mut link = replying(
        before,
        "goal_followup",
        json!({"status":"rejected","error":{"code":"refused","message":{"key":"error.refused"}}}),
    );
    let req = request(P::GoalFollowup {
        goal_id: "G3".into(),
    });
    assert_eq!(link.act(&req).unwrap().status, ActionStatus::Rejected);
    assert_eq!(link.poll(), Ok(Sync::Events(0)));
    assert_eq!(link.snapshot(), Some(before));
    assert!(link.writable() && link.challenge().is_none());
    assert_eq!(link.client_mut().requests(), std::slice::from_ref(&req));
}

#[test]
fn a_goal_followup_cannot_open_a_confirmation() {
    let mut snapshot = MockEngine::load("s5_undo_goal").unwrap().scenario_start();
    snapshot.limits.clear();
    let reply = json!({"status":"needs_confirm","challenge":{
        "challenge_id":"follow","op":"goal_followup","human_only":false,
        "op_label":{"key":"action.goal_followup.label"},"expires_at":snapshot.at+60.0
    }});
    let mut link = replying(&snapshot, "goal_followup", reply);
    let req = request(P::GoalFollowup {
        goal_id: "G3".into(),
    });
    assert_eq!(link.act(&req), Err(LinkError::Protocol));
    assert!(link.snapshot().is_none() && link.challenge().is_none());
}

#[test]
fn followup_rejects_a_duplicated_goal_or_a_blueprint_revision() {
    let mut mock = MockEngine::load("s5_web").unwrap();
    mock.play_to_end().unwrap();
    let mut snapshot = mock.state().clone();
    // The Mock derives quota rows on load. This fixture does not replay quota.
    snapshot.limits.clear();
    let followup = request(P::GoalFollowup {
        goal_id: "G3".into(),
    });
    let accepting = |s: &Snapshot| replying(s, "goal_followup", json!({"status":"accepted"}));
    let mut revised = followup.clone();
    revised.expect.blueprint = Some(BlueprintRef {
        goal_id: "G3".into(),
        version: 1,
        hash: "shown".into(),
    });
    let mut link = accepting(&snapshot);
    assert_eq!(link.act(&revised), Err(LinkError::InvalidAction));
    assert!(link.client_mut().requests().is_empty());
    assert_eq!(link.act(&followup).unwrap().status, ActionStatus::Accepted);

    let goal = snapshot.goals.iter().find(|g| g.goal_id == "G3").unwrap();
    let duplicate = goal.clone();
    snapshot.goals.push(duplicate);
    let mut link = accepting(&snapshot);
    assert_eq!(link.act(&followup), Err(LinkError::InvalidAction));
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn followup_of_a_completed_goal_opens_a_fresh_intake() {
    let mut link = connected(MockEngine::load("s5_web").unwrap());
    let followup = request(P::GoalFollowup {
        goal_id: "G3".into(),
    });
    assert_eq!(link.act(&followup), Err(LinkError::InvalidAction));
    link.client_mut().play_to_end().unwrap();
    link.poll().unwrap();
    let mut wrong = followup.clone();
    wrong.target = Some(TargetRef::new(Kind::Goal, "G4").unwrap());
    assert_eq!(link.act(&wrong), Err(LinkError::InvalidAction));
    assert!(link.client_mut().requests().is_empty());
    let reply = link.act(&followup).unwrap();
    assert_eq!(reply.status, ActionStatus::Accepted);
    assert_eq!(
        reply.result,
        Some(ActionResult::Goal {
            goal_id: "G4".into()
        })
    );
    link.poll().unwrap();
    assert!(
        link.snapshot()
            .unwrap()
            .goals
            .iter()
            .any(|g| g.goal_id == "G4" && g.phase == GoalPhase::Intake)
    );
}
