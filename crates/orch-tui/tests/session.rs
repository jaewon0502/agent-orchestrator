//! Foreground session actions use only the current engine state (§26.6–7).
use orch_contract::{
    ActionParams, ActionRequest, ActionStatus, EngineState, Expect, GoalPhase, LeaseState,
    RecoveryBanner, RunMode, Snapshot, StopState, TargetRef, ids::Kind,
};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, ExitChoice, LinkError};
use serde_json::{Value, json};

fn interrupted() -> Snapshot {
    let mut s = MockEngine::load("s3_arena").unwrap().scenario_start();
    s.phase0.clear();
    s.engine.state = EngineState::Paused;
    s.engine.paused_reason = Some("lease_lost".into());
    s.engine.lease = LeaseState::Lost;
    s.goals[0].phase = GoalPhase::Running;
    s.goals[0].interrupted = true;
    s.recovery = Some(RecoveryBanner {
        cause: "lease_lost".into(),
        goal_ids: vec!["G1".into()],
        cards_left: 1,
    });
    s
}

fn connected(s: &Snapshot, events: Value) -> EngineLink<MockEngine> {
    let data = json!({
        "about": "The foreground session lost its lease", "snapshot": s, "script": events,
        "responses": [
            {"match":{"action":"recovery_resume"}, "response":{"request_id":"","status":"done"}},
            {"match":{"action":"exit_choice"}, "response":{"request_id":"","status":"done"}}
        ]
    });
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    assert!(link.client_mut().requests().is_empty());
    link
}

fn raw(params: ActionParams) -> ActionRequest {
    ActionRequest {
        request_id: "req".into(),
        action: params.action(),
        item_id: None,
        target: None,
        params,
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    }
}

fn recover(ids: &[&str]) -> ActionRequest {
    raw(ActionParams::RecoveryResume {
        goal_ids: ids.iter().map(|id| (*id).to_owned()).collect(),
    })
}

#[test]
fn only_an_explicit_request_resumes_the_current_interrupted_goals() {
    let mut s = interrupted();
    for (id, phase) in [("G2", GoalPhase::Preparing), ("G3", GoalPhase::Launching)] {
        let mut goal = s.goals[0].clone();
        goal.goal_id = id.into();
        goal.phase = phase;
        s.goals.push(goal);
        s.recovery.as_mut().unwrap().goal_ids.push(id.into());
    }
    for lease in [LeaseState::Lost, LeaseState::Held] {
        s.engine.lease = lease;
        let mut link = connected(&s, json!([]));
        let banner = s.recovery.as_ref().unwrap();
        let mut old = banner.clone();
        old.goal_ids.pop();
        assert_eq!(
            link.resume_interrupted("old".into(), &old),
            Err(LinkError::InvalidAction)
        );
        let response = link.resume_interrupted("req".into(), banner).unwrap();
        assert_eq!(response.status, ActionStatus::Done);
        let mut expected = recover(&["G1", "G2", "G3"]);
        expected.expect.snapshot_seq = Some(s.seq);
        assert_eq!(link.client_mut().requests(), &[expected]);
        assert_eq!(link.snapshot(), Some(&s));
    }
}

#[test]
fn an_engine_or_goal_change_can_retire_a_still_visible_banner() {
    let s = interrupted();
    let banner = s.recovery.as_ref().unwrap();
    let mut engine = s.engine.clone();
    engine.paused_reason = Some("human".into());
    let mut other_run = s.engine.clone();
    other_run.run_id = "run-2".into();
    let mut goal = s.goals[0].clone();
    goal.interrupted = false;
    for event in [
        json!({"kind":"engine_health","engine":engine}),
        json!({"kind":"engine_health","engine":other_run}),
        json!({"kind":"goal_upsert","goal":goal}),
        json!({"kind":"goal_phase","goal_id":"G1","prev":"running","phase":"briefing"}),
    ] {
        let mut link = connected(&s, json!([{"after_s":1.0,"event":event}]));
        link.client_mut().play_to_end().unwrap();
        link.poll().unwrap();
        assert_eq!(
            link.resume_interrupted("late".into(), banner),
            Err(LinkError::InvalidAction)
        );
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn invalid_missing_or_ambiguous_goal_rows_cannot_authorize_recovery() {
    let mut invalid = interrupted();
    invalid.goals[0].goal_id = "G0".into();
    invalid.recovery.as_mut().unwrap().goal_ids = vec!["G0".into()];
    let mut missing = interrupted();
    missing.goals.clear();
    let mut ambiguous = interrupted();
    ambiguous.goals.push(ambiguous.goals[0].clone());
    for s in [invalid, missing, ambiguous] {
        let mut link = connected(&s, json!([]));
        assert_eq!(
            link.resume_interrupted("resume".into(), s.recovery.as_ref().unwrap()),
            Err(LinkError::InvalidAction)
        );
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn explicit_exit_choices_use_the_foreground_session_and_current_sequence() {
    let mut s = MockEngine::load("s3_arena").unwrap().scenario_start();
    for (choice, word) in [
        (ExitChoice::Background, "background"),
        (ExitChoice::Pause, "pause"),
        (ExitChoice::StopAll, "stop_all"),
    ] {
        let mut link = connected(&s, json!([]));
        let result = link.exit_choice("req".into(), choice).unwrap();
        assert_eq!(result.status, ActionStatus::Done);
        let mut expected = raw(ActionParams::ExitChoice {
            choice: word.into(),
        });
        expected.expect.snapshot_seq = Some(s.seq);
        assert_eq!(link.client_mut().requests(), &[expected]);
        assert_eq!(link.snapshot(), Some(&s));
    }
    s.modes.run_mode = RunMode::Unattended;
    let mut link = connected(&s, json!([]));
    assert_eq!(
        link.exit_choice("exit".into(), ExitChoice::Background),
        Err(LinkError::InvalidAction)
    );
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn session_actions_cannot_open_a_confirmation() {
    for action in ["exit_choice", "recovery_resume"] {
        let data = json!({"about":"Unexpected confirmation", "snapshot":interrupted(),
        "responses":[{"match":{"action":action}, "response":{
            "request_id":"","status":"needs_confirm",
            "challenge":{"op":action,"challenge_id":"bad","human_only":true,
                "op_label":{"key":format!("action.{action}.label")},"expires_at":1800000000.0}
        }}]});
        let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
        link.connect().unwrap();
        let request = if action == "exit_choice" {
            raw(ActionParams::ExitChoice {
                choice: "pause".into(),
            })
        } else {
            recover(&["G1"])
        };
        assert_eq!(link.act(&request), Err(LinkError::Protocol));
        assert!(link.challenge().is_none() && link.snapshot().is_none());
    }
}

#[test]
fn a_lease_banner_never_authorizes_a_human_stop_or_a_restart() {
    let mut snapshots = Vec::new();
    for reason in [None, Some("human"), Some("backpressure")] {
        let mut s = interrupted();
        s.engine.paused_reason = reason.map(str::to_owned);
        snapshots.push(s);
    }
    let mut stopped = interrupted();
    stopped.engine.stops.push(StopState {
        scope: "all".into(),
        targets: vec![],
        since: stopped.at,
    });
    let mut restarted = interrupted();
    restarted.recovery.as_mut().unwrap().cause = "restart".into();
    let mut unpaused = interrupted();
    unpaused.engine.state = EngineState::Running;
    let mut missing = interrupted();
    missing.recovery = None;
    let mut background = interrupted();
    background.modes.run_mode = RunMode::Unattended;
    let mut released = interrupted();
    released.engine.lease = LeaseState::Released;
    snapshots.extend([stopped, restarted, unpaused, missing, background, released]);
    for s in snapshots {
        let mut link = connected(&s, json!([]));
        assert_eq!(link.act(&recover(&["G1"])), Err(LinkError::InvalidAction));
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn raw_session_requests_reject_forged_ids_targets_and_choices() {
    let mut s = interrupted();
    let mut other = s.goals[0].clone();
    other.goal_id = "G2".into();
    s.goals.push(other);
    let mut link = connected(&s, json!([]));
    for ids in [&[][..], &["G1", "G1"], &["G1", "G2"], &["C00011"], &["G8"]] {
        assert_eq!(link.act(&recover(ids)), Err(LinkError::InvalidAction));
    }
    let exit = |choice: &str| {
        raw(ActionParams::ExitChoice {
            choice: choice.into(),
        })
    };
    assert_eq!(link.act(&exit("resume")), Err(LinkError::InvalidAction));
    for mut req in [recover(&["G1"]), exit("pause")] {
        req.target = Some(TargetRef::new(Kind::Goal, "G1").unwrap());
        assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
        req.target = None;
        req.expect.merge_id = Some("M1".into());
        assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
    }
    assert!(link.client_mut().requests().is_empty());
    assert_eq!(
        link.act(&recover(&["G1"])).unwrap().status,
        ActionStatus::Done
    );
}
