//! Screens 2 and 3 consume progress, recovery menus and launch events through the link.
use orch_contract::{
    ActionKind, ActionParams as P, ActionRequest, ActionStatus, AttemptMode, Expect, GoalPhase,
    Milestone, PrepareStep, Snapshot, StepStatus, TargetRef, TodoKind, ids::Kind,
};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkError, Sync};
use serde_json::json;

type Link = EngineLink<MockEngine>;

fn connected(name: &str) -> Link {
    let mut link = Link::new(MockEngine::load(name).unwrap());
    assert_eq!(link.connect(), Ok(Sync::Snapshot));
    link
}

fn poll_changes(link: &mut Link) {
    assert!(matches!(link.poll(), Ok(Sync::Events(n)) if n > 0));
    let expected = link.client_mut().state().clone();
    assert_eq!(link.snapshot(), Some(&expected));
    assert_eq!(link.poll(), Ok(Sync::Events(0)));
}

fn at_prompt(name: &str) -> Link {
    let mut link = connected(name);
    link.client_mut().play_to_end().unwrap();
    poll_changes(&mut link);
    link
}

fn request(s: &Snapshot, params: P) -> ActionRequest {
    let target = Some(TargetRef::new(Kind::Goal, &s.goals[0].goal_id).unwrap());
    let action = params.action();
    let row = s.todo.decide_now.iter().chain(&s.todo.fyi).find(|item| {
        item.target == target && item.actions.iter().any(|a| a.action == Some(action))
    });
    ActionRequest {
        request_id: action.as_str().into(),
        action,
        item_id: row.map(|item| item.item_id.clone()),
        target,
        params,
        expect: Expect {
            snapshot_seq: Some(s.seq),
            item_version: row.map(|item| item.version),
            blueprint: None,
            merge_id: None,
        },
    }
}

fn refused(link: &mut Link, req: ActionRequest) {
    assert_eq!(
        link.act(&req),
        Err(LinkError::InvalidAction),
        "{:?}",
        req.action
    );
    assert!(link.client_mut().requests().is_empty());
}

fn submit(link: &mut Link, params: P) {
    let before = link.snapshot().unwrap().clone();
    let req = request(&before, params);
    let mut wrong_goal = req.clone();
    wrong_goal.target = Some(TargetRef::new(Kind::Goal, "G2").unwrap());
    refused(link, wrong_goal);
    assert_eq!(link.act(&req).unwrap().status, ActionStatus::Accepted);
    assert_eq!(link.client_mut().requests(), &[req]);
    assert_eq!(link.snapshot(), Some(&before));
    poll_changes(link);
}

#[test]
fn preparation_advances_through_six_steps_without_input() {
    let mut link = connected("s2_progress_ok");
    link.client_mut().advance(1.0).unwrap();
    poll_changes(&mut link);
    let s = link.snapshot().unwrap();
    assert_eq!(
        s.phase0[0].prepare.as_ref().unwrap().steps,
        [(PrepareStep::Canonical, StepStatus::Running)]
    );
    let early = request(s, P::PrepareRetry {});
    refused(&mut link, early);
    link.client_mut().play_to_end().unwrap();
    poll_changes(&mut link);
    let session = &link.snapshot().unwrap().phase0[0];
    assert_eq!(session.phase, GoalPhase::Planning);
    let expected: Vec<_> = PrepareStep::ALL
        .iter()
        .map(|s| (*s, StepStatus::Ok))
        .collect();
    assert_eq!(session.prepare.as_ref().unwrap().steps, expected);
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn preparation_recovery_uses_only_the_current_failure_menu() {
    for (name, failed, unavailable, allowed) in [
        (
            "s2_local_fail",
            PrepareStep::Baseline,
            P::PrepareRetry {},
            P::PrepareFixAuto {},
        ),
        (
            "s2_metric_docker_down",
            PrepareStep::Environment,
            P::PrepareFixAuto {},
            P::PrepareRetry {},
        ),
    ] {
        let mut link = at_prompt(name);
        let session = &link.snapshot().unwrap().phase0[0];
        assert_eq!(session.phase, GoalPhase::PrepFailed);
        assert_eq!(
            session.prepare.as_ref().unwrap().steps.last(),
            Some(&(failed, StepStatus::Failed))
        );
        for params in [unavailable, P::LaunchNow {}] {
            let req = request(link.snapshot().unwrap(), params);
            refused(&mut link, req);
        }
        submit(&mut link, allowed);
        let s = link.snapshot().unwrap();
        assert_eq!(s.phase0[0].phase, GoalPhase::Planning);
        assert!(s.phase0[0].failure.is_none() && s.todo.decide_now.is_empty());
        if failed == PrepareStep::Baseline {
            assert_eq!(s.phase0[0].blueprint.as_ref().unwrap().version, 2);
        }
    }
}

#[test]
fn a_todo_row_cannot_restore_an_action_removed_from_the_failure_menu() {
    for name in ["s2_local_fail", "s3_plan_failed"] {
        let mut link = at_prompt(name);
        let mut s = link.snapshot().unwrap().clone();
        let req = request(&s, P::PrepareBackToBlueprint {});
        assert!(req.item_id.is_some());
        // The menu offers this path, but neither scenario scripts a reply for it.
        assert_eq!(link.act(&req).unwrap().status, ActionStatus::Rejected);
        assert_eq!(link.client_mut().requests(), std::slice::from_ref(&req));
        let menu = s.phase0[0].failure.as_mut().unwrap();
        menu.actions.retain(|a| a.action != Some(req.action));
        let data = serde_json::json!({"about": "outdated todo actions", "snapshot": s});
        let mut link = Link::new(MockEngine::from_json(&data.to_string()).unwrap());
        assert_eq!(link.connect(), Ok(Sync::Snapshot));
        refused(&mut link, req);
    }
}

#[test]
fn automatic_launch_waits_for_the_engine_event() {
    let mut link = connected("s3_launch_countdown");
    let early = request(link.snapshot().unwrap(), P::LaunchNow {});
    refused(&mut link, early);
    link.client_mut().advance(10.0).unwrap();
    poll_changes(&mut link);
    let deadline = link.client_mut().now() + 20.0;
    let session = &link.snapshot().unwrap().phase0[0];
    assert_eq!(session.phase, GoalPhase::Launching);
    assert_eq!(session.countdown_deadline, Some(deadline));
    assert_eq!(
        session.plan.as_ref().unwrap().cards[0].milestone,
        Milestone::M1
    );
    link.client_mut().advance(19.0).unwrap();
    assert_eq!(link.poll(), Ok(Sync::Events(0)));
    link.client_mut().advance(1.0).unwrap();
    assert_eq!(
        link.snapshot().unwrap().goals[0].phase,
        GoalPhase::Launching
    );
    poll_changes(&mut link);
    let s = link.snapshot().unwrap();
    assert_eq!(s.goals[0].phase, GoalPhase::Running);
    assert!(s.phase0.is_empty());
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn failed_plan_requires_an_offered_action_and_a_card_array() {
    let mut link = connected("s3_plan_failed");
    let replace = |json: &str| P::LaunchReplaceCards {
        cards_json: json.into(),
        base_hash: None,
    };
    let cards = replace(r#"[{"slug":"add-due-test","kind":"test"}]"#);
    let early = request(link.snapshot().unwrap(), cards.clone());
    refused(&mut link, early);
    link.client_mut().play_to_end().unwrap();
    poll_changes(&mut link);
    let s = link.snapshot().unwrap();
    assert_eq!(s.todo.decide_now[0].kind, TodoKind::PlanFailed);
    let plan = s.phase0[0].plan.as_ref().unwrap();
    assert_eq!((plan.review_rounds, plan.violations.len()), (3, 1));
    for params in [
        P::PrepareRetry {},
        P::LaunchNow {},
        replace(" \n "),
        replace("["),
        replace("{}"),
    ] {
        let req = request(link.snapshot().unwrap(), params);
        refused(&mut link, req);
    }
    submit(&mut link, cards);
    let s = link.snapshot().unwrap();
    assert_eq!(s.phase0[0].phase, GoalPhase::Launching);
    assert!(s.phase0[0].plan.as_ref().unwrap().violations.is_empty());
    assert!(s.phase0[0].countdown_deadline.is_some() && s.todo.decide_now.is_empty());
}

#[test]
fn retry_can_omit_the_revision_text_only_when_the_menu_allows_it() {
    let mut link = at_prompt("s3_plan_failed");
    let revise = |text| P::LaunchRevise { text };
    let too_long = request(link.snapshot().unwrap(), revise("가".repeat(2001)));
    refused(&mut link, too_long);
    // This scenario only scripts card replacement, so forwarding a retry gets a rejection.
    for text in [String::new(), "가".repeat(2000)] {
        let mut retry = request(link.snapshot().unwrap(), revise(text));
        retry.request_id = format!("retry-{}", link.client_mut().requests().len());
        assert_eq!(link.act(&retry).unwrap().status, ActionStatus::Rejected);
        assert_eq!(link.client_mut().requests().last(), Some(&retry));
    }

    let mut link = at_prompt("s3_arena");
    let empty = request(link.snapshot().unwrap(), revise("   ".into()));
    refused(&mut link, empty);
}

#[test]
fn manual_launch_starts_arena_attempts_and_surfaces_the_split_decision() {
    let mut link = at_prompt("s3_arena");
    let plan = link.snapshot().unwrap().phase0[0].plan.as_ref().unwrap();
    assert_eq!(plan.cards.iter().filter(|c| c.arena).count(), 1);
    submit(&mut link, P::LaunchNow {});
    let s = link.snapshot().unwrap();
    assert_eq!(s.goals[0].phase, GoalPhase::Running);
    assert!(
        s.cards
            .iter()
            .any(|c| c.attempt_mode == Some(AttemptMode::Arena) && c.arena_peer.is_some())
    );
    assert_eq!(s.todo.decide_now[0].kind, TodoKind::ArenaResult);
    let now = s.at;
    let row = s.todo.decide_now[0].clone();
    let req = request(s, pick("G1", 1));
    assert_eq!(link.act(&req).unwrap().status, ActionStatus::NeedsConfirm);
    let challenge = link.challenge().unwrap().clone();
    assert_eq!(challenge.op, ActionKind::ArenaPick);
    assert!(!challenge.human_only);
    assert_eq!(link.snapshot().unwrap().todo.decide_now[0], row);
    let reply = link
        .confirm(&challenge.challenge_id, "confirm".into(), now + 1.0)
        .unwrap();
    assert_eq!(reply.status, ActionStatus::Done);
    assert!(link.challenge().is_none());
    poll_changes(&mut link);
    let todo = &link.snapshot().unwrap().todo;
    assert!(!todo.decide_now.iter().any(|i| i.item_id == row.item_id));
    assert!(
        todo.fyi
            .iter()
            .any(|i| i.item_id == row.item_id && i.version > row.version)
    );
}

fn pick(goal: &str, option: i64) -> P {
    P::ArenaPick {
        goal_id: goal.into(),
        option,
    }
}

fn drop_graft(goal: &str) -> P {
    P::ArenaDropGraft {
        goal_id: goal.into(),
    }
}

fn arena_snapshot() -> Snapshot {
    let mut link = at_prompt("s3_arena");
    submit(&mut link, P::LaunchNow {});
    let mut s = link.snapshot().unwrap().clone();
    let row = &mut s.todo.decide_now[0];
    let mut drop = row
        .actions
        .iter()
        .find(|a| a.action == Some(ActionKind::ArenaPick))
        .unwrap()
        .clone();
    drop.action = Some(ActionKind::ArenaDropGraft);
    drop.params.clear();
    row.actions.push(drop);
    s
}

fn scripted_link(s: &Snapshot, responses: serde_json::Value) -> Link {
    let data = json!({"about":"Scripted actions", "snapshot":s, "responses":responses});
    let mut link = Link::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    link
}

#[test]
fn arena_decisions_require_the_current_row_goal_and_offered_option() {
    let mut s = arena_snapshot();
    let mut other = s.goals[0].clone();
    other.goal_id = "G2".into();
    s.goals.push(other);
    let choices = &mut s.todo.decide_now[0]
        .actions
        .iter_mut()
        .find(|a| a.action == Some(ActionKind::ArenaPick))
        .unwrap()
        .params[0]
        .choices;
    // Even a malformed menu cannot authorize a third option.
    choices[1].value = "2".into();
    let mut link = scripted_link(&s, json!([]));
    for option in [-1, 1, 2] {
        refused(&mut link, request(&s, pick("G1", option)));
    }
    for params in [pick("G2", 0), drop_graft("G2")] {
        refused(&mut link, request(&s, params));
    }
    for params in [pick("G1", 0), drop_graft("G1")] {
        let mut req = request(&s, params);
        req.expect.item_version = Some(999);
        refused(&mut link, req.clone());
        req.item_id = None;
        req.expect.item_version = None;
        req.target = None;
        refused(&mut link, req);
    }
    s.todo.decide_now[0].kind = TodoKind::PlanFailed;
    let mut link = scripted_link(&s, json!([]));
    for params in [pick("G1", 0), drop_graft("G1")] {
        refused(&mut link, request(&s, params));
    }
}

#[test]
fn arena_decisions_require_confirmation_even_if_the_row_downgrades_it() {
    let mut s = arena_snapshot();
    let mut row = s.todo.decide_now.pop().unwrap();
    for spec in &mut row.actions {
        spec.needs_confirm = false;
    }
    s.todo.fyi.push(row);
    for params in [pick("G1", 0), pick("G1", 1), drop_graft("G1")] {
        let req = request(&s, params);
        let op = req.action.as_str();
        let done = json!({"request_id":"", "status":"done"});
        let mut link = scripted_link(&s, json!([{"match":{"action":op},"response":done}]));
        assert_eq!(link.act(&req), Err(LinkError::Protocol));
        assert!(!link.writable());

        let mut link = scripted_link(
            &s,
            json!([
                {"match":{"action":op},"response":{"request_id":"","status":"needs_confirm","challenge":{
                    "challenge_id":"pick","op":op,"human_only":false,"expires_at":s.at+120.0,
                    "op_label":{"key":format!("action.{op}.label"),"args":{},"text_args":{}}
                }}},
                {"match":{"action":"confirm","params":{"challenge_id":"pick"}},"response":done}
            ]),
        );
        assert_eq!(link.act(&req).unwrap().status, ActionStatus::NeedsConfirm);
        assert_eq!(link.client_mut().requests(), &[req]);
        assert_eq!(
            link.confirm("pick", "confirm".into(), s.at + 1.0)
                .unwrap()
                .status,
            ActionStatus::Done
        );
        assert!(link.challenge().is_none());
    }
}

#[test]
fn dropping_both_the_goal_and_row_cannot_bypass_the_item_version() {
    for (name, params) in [
        ("s2_local_fail", P::PrepareFixAuto {}),
        (
            "s3_plan_failed",
            P::LaunchRevise {
                text: String::new(),
            },
        ),
    ] {
        let mut link = at_prompt(name);
        let mut req = request(link.snapshot().unwrap(), params);
        assert!(req.item_id.take().is_some());
        req.expect.item_version = None;
        refused(&mut link, req.clone());
        req.target = None;
        refused(&mut link, req);
    }
}

#[test]
fn a_plan_with_violations_remains_editable_but_cannot_launch() {
    let mut s = at_prompt("s3_plan_failed").snapshot().unwrap().clone();
    s.phase0[0].phase = GoalPhase::Launching;
    s.phase0[0].failure = None;
    s.goals[0].phase = GoalPhase::Launching;
    s.todo.decide_now.clear();
    let data = serde_json::json!({"about":"Revising a plan", "snapshot":s});
    let mut link = Link::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    refused(&mut link, request(&s, P::LaunchNow {}));
    let edit = request(
        &s,
        P::LaunchRevise {
            text: "fix the plan".into(),
        },
    );
    assert_eq!(link.act(&edit).unwrap().status, ActionStatus::Rejected);
    assert_eq!(link.client_mut().requests(), &[edit]);
}

#[test]
fn launch_does_not_accept_an_error_or_a_result_from_another_action() {
    let s = at_prompt("s3_arena").snapshot().unwrap().clone();
    for params in [P::LaunchNow {}, P::LaunchHold {}, P::LaunchSeedOnly {}] {
        let req = request(&s, params);
        for response in [
            json!({"request_id":"","status":"accepted","error":{"code":"refused","message":{"key":"error.refused"}}}),
            json!({"request_id":"","status":"done","result":{"kind":"goal","goal_id":"G2"}}),
            json!({"request_id":"","status":"stale","result":{"kind":"violations","violations":[]}}),
        ] {
            let mut link = scripted_link(
                &s,
                json!([{"match":{"action":req.action},"response":response}]),
            );
            assert_eq!(
                link.act(&req),
                Err(LinkError::Protocol),
                "{:?} {response}",
                req.action
            );
            assert!(!link.writable());
            assert_eq!(link.client_mut().requests(), std::slice::from_ref(&req));
        }
    }
}

#[test]
fn launch_confirmation_cannot_turn_an_unrelated_result_into_success() {
    let s = at_prompt("s3_arena").snapshot().unwrap().clone();
    let req = request(&s, P::LaunchNow {});
    let mut link = scripted_link(
        &s,
        json!([
            {"match":{"action":"launch_now"},"response":{"request_id":"","status":"needs_confirm","challenge":{
                "challenge_id":"launch","op":"launch_now","human_only":false,"expires_at":s.at+120.0,
                "op_label":{"key":"action.launch_now.label"}
            }}},
            {"match":{"action":"confirm","params":{"challenge_id":"launch"}},
             "response":{"request_id":"","status":"done","result":{"kind":"goal","goal_id":"G2"}}}
        ]),
    );
    assert_eq!(link.act(&req).unwrap().status, ActionStatus::NeedsConfirm);
    assert_eq!(
        link.confirm("launch", "yes".into(), s.at + 1.),
        Err(LinkError::Protocol)
    );
    assert!(!link.writable());
    assert_eq!(link.client_mut().requests().len(), 2);
}

#[test]
fn blueprint_violations_are_only_a_rejection() {
    let s = at_prompt("s1_web").snapshot().unwrap().clone();
    let bp = s.phase0[0].blueprint.as_ref().unwrap();
    let displayed = orch_contract::BlueprintRef {
        goal_id: bp.goal_id.clone(),
        version: bp.version,
        hash: bp.hash.clone(),
    };
    for status in ["rejected", "done", "accepted"] {
        let mut link = scripted_link(
            &s,
            json!([{"match":{"action":"blueprint_confirm"},
                "response":{"request_id":"","status":status,"result":{"kind":"violations","violations":[]}}
            }]),
        );
        let reply = link.confirm_blueprint("bp".into(), &displayed);
        if status == "rejected" {
            let reply = reply.unwrap();
            assert_eq!(reply.status, ActionStatus::Rejected);
            assert!(matches!(
                reply.result,
                Some(orch_contract::ActionResult::Violations { .. })
            ));
            assert!(link.writable());
        } else {
            assert_eq!(reply, Err(LinkError::Protocol));
            assert!(!link.writable());
        }
        assert_eq!(link.client_mut().requests().len(), 1);
    }
}

#[test]
fn launches_preserve_clean_replies_and_never_resubmit_on_stale() {
    let s = at_prompt("s3_arena").snapshot().unwrap().clone();
    for params in [P::LaunchNow {}, P::LaunchHold {}, P::LaunchSeedOnly {}] {
        let req = request(&s, params);
        for status in [
            ActionStatus::Done,
            ActionStatus::Accepted,
            ActionStatus::Rejected,
            ActionStatus::Stale,
        ] {
            let mut response = json!({"request_id":"","status":status});
            if matches!(status, ActionStatus::Rejected | ActionStatus::Stale) {
                response["error"] = json!({"code":"refused","message":{"key":"error.refused"}});
            }
            let mut link = scripted_link(
                &s,
                json!([{"match":{"action":req.action},"response":response}]),
            );
            assert_eq!(link.act(&req).unwrap().status, status);
            assert!(link.writable());
            assert_eq!(link.client_mut().requests(), std::slice::from_ref(&req));
        }
    }
}
