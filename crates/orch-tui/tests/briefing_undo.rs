use orch_contract::{
    ActionKind, ActionParams, ActionStatus, BriefingScope, HoldKind, TargetRef, ids::Kind,
};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkError};
use serde_json::{Value, json};

fn connected() -> EngineLink<MockEngine> {
    let mut link = EngineLink::new(MockEngine::load("s5_undo").unwrap());
    link.connect().unwrap();
    link
}

#[test]
fn undoing_the_displayed_merge_requires_confirmation_and_opens_a_human_undo_diagnosis() {
    let mut link = connected();
    link.client_mut().play_to_end().unwrap();
    link.poll().unwrap();
    let displayed = link.briefing("B7").unwrap();
    let reply = link
        .request_undo_last_merge("undo".into(), &displayed)
        .unwrap();
    assert_eq!(reply.status, ActionStatus::NeedsConfirm);
    let challenge = reply.challenge.unwrap();
    assert!(!challenge.human_only);
    let req = &link.client_mut().requests()[0];
    assert_eq!(req.target, Some(TargetRef::new(Kind::Goal, "G3").unwrap()));
    assert_eq!(
        req.params,
        ActionParams::UndoLastMerge {
            goal_id: Some("G3".into()),
            repo_id: None
        }
    );
    assert_eq!(req.expect.merge_id.as_deref(), Some("M9"));

    let now = link.snapshot().unwrap().at;
    assert_eq!(
        link.confirm(&challenge.challenge_id, "accept".into(), now)
            .unwrap()
            .status,
        ActionStatus::Accepted
    );
    link.poll().unwrap();
    let item = link
        .snapshot()
        .unwrap()
        .todo
        .decide_now
        .iter()
        .find(|i| i.item_id == "unhold:C00029")
        .unwrap()
        .clone();
    let diagnosis = link.diagnosis(&item).unwrap();
    assert_eq!(diagnosis.report().hold_kind, HoldKind::HumanUndo);
    assert_eq!(diagnosis.report().strikes, 0);

    assert_eq!(
        link.request_undo_last_merge("again".into(), &displayed)
            .unwrap()
            .status,
        ActionStatus::Stale
    );
    assert!(link.challenge().is_none());
    assert_eq!(link.client_mut().requests().len(), 3);
}

#[test]
fn only_the_current_completion_briefing_can_offer_a_merge_to_undo() {
    let mut link = connected();
    let displayed = link.briefing("B7").unwrap();
    assert_eq!(
        link.request_undo_last_merge("early".into(), &displayed),
        Err(LinkError::InvalidAction)
    );
    link.client_mut().play_to_end().unwrap();
    link.poll().unwrap();

    let mut stale = displayed.clone();
    stale.briefing_id = "B8".into();
    let mut other_goal = displayed.clone();
    other_goal.goal_id = Some("G4".into());
    let mut away = displayed.clone();
    away.scope = BriefingScope::Away;
    let mut missing = displayed.clone();
    missing.undo_merge_id = None;
    let mut wrong_kind = displayed.clone();
    wrong_kind.undo_merge_id = Some("C00029".into());
    let mut no_offer = displayed.clone();
    no_offer
        .actions
        .retain(|s| s.action != Some(ActionKind::UndoLastMerge));
    let mut ambiguous = displayed.clone();
    ambiguous.actions.extend(
        displayed
            .actions
            .iter()
            .filter(|s| s.action == Some(ActionKind::UndoLastMerge))
            .cloned(),
    );
    let mut reversed = displayed.clone();
    reversed.period_from = reversed.period_to + 1.0;
    for invalid in [
        stale, other_goal, away, missing, wrong_kind, no_offer, ambiguous, reversed,
    ] {
        assert_eq!(
            link.request_undo_last_merge("invalid".into(), &invalid),
            Err(LinkError::InvalidAction)
        );
    }
    assert!(link.client_mut().requests().is_empty());

    link.request_undo_last_merge("valid".into(), &displayed)
        .unwrap();
    let mut request = link.client_mut().requests()[0].clone();
    link.cancel();
    for id in ["G3", "M0", "other"] {
        request.expect.merge_id = Some(id.into());
        assert_eq!(link.act(&request), Err(LinkError::InvalidAction));
    }
    assert_eq!(link.client_mut().requests().len(), 1);
}

fn undo_scenario() -> Value {
    serde_json::from_reader(
        std::fs::File::open(orch_mock::scenario_dir().join("s5_undo.json")).unwrap(),
    )
    .unwrap()
}

#[test]
fn a_refresh_and_another_goals_new_briefing_keep_the_displayed_undo_open() {
    let mut data = undo_scenario();
    let mut original = MockEngine::load("s5_undo").unwrap();
    original.play_to_end().unwrap();
    let mut refresh = original.state().goals[0].clone();
    refresh.updated_at += 1.0;
    let mut other = refresh.clone();
    other.goal_id = "G4".into();
    other.briefing_id = None;
    data["snapshot"]["goals"]
        .as_array_mut()
        .unwrap()
        .push(json!(other));
    other.briefing_id = Some("B8".into());
    data["responses"][0]["events"] = json!([
        {"kind":"goal_upsert","goal":refresh},
        {"kind":"goal_upsert","goal":other},
        {"kind":"briefing_ready","goal_id":"G4","briefing_id":"B9","scope":"goal_done"}
    ]);
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    link.client_mut().play_to_end().unwrap();
    link.poll().unwrap();
    let displayed = link.briefing("B7").unwrap();
    let challenge = link
        .request_undo_last_merge("undo".into(), &displayed)
        .unwrap()
        .challenge
        .unwrap();
    link.poll().unwrap();
    assert_eq!(link.challenge(), Some(&challenge));
    let now = link.snapshot().unwrap().at;
    assert_eq!(
        link.confirm(&challenge.challenge_id, "confirm".into(), now)
            .unwrap()
            .status,
        ActionStatus::Accepted
    );
    let requests = link.client_mut().requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].action, ActionKind::Confirm);
}

#[test]
fn replacing_the_completion_briefing_retires_its_open_undo_confirmation() {
    let official = undo_scenario();
    let mut original = MockEngine::load("s5_undo").unwrap();
    original.play_to_end().unwrap();
    let mut changed = original.state().goals[0].clone();
    changed.briefing_id = None;
    for replacement in [
        json!({"kind":"briefing_ready","goal_id":"G3","briefing_id":"B8","scope":"goal_done"}),
        json!({"kind":"goal_upsert","goal":changed}),
    ] {
        let mut data = official.clone();
        data["responses"][0]["events"] = json!([replacement]);
        let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
        link.connect().unwrap();
        link.client_mut().play_to_end().unwrap();
        link.poll().unwrap();
        let displayed = link.briefing("B7").unwrap();
        let challenge = link
            .request_undo_last_merge("undo".into(), &displayed)
            .unwrap()
            .challenge
            .unwrap();
        link.poll().unwrap();
        let now = link.snapshot().unwrap().at;
        assert_eq!(
            link.confirm(&challenge.challenge_id, "late".into(), now),
            Err(LinkError::NoConfirmation)
        );
        assert_eq!(link.client_mut().requests().len(), 1);
    }
}

#[test]
fn undo_never_accepts_another_actions_result_or_a_success_with_an_error() {
    for (step, field, value) in [
        (0, "result", json!({"kind":"goal","goal_id":"G3"})),
        (
            1,
            "result",
            json!({"kind":"workspace_path","path":"/tmp/work"}),
        ),
        (
            1,
            "error",
            json!({"code":"refused","message":{"key":"error.refused"}}),
        ),
    ] {
        let mut data = undo_scenario();
        data["responses"][step]["response"][field] = value;
        let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
        link.connect().unwrap();
        link.client_mut().play_to_end().unwrap();
        link.poll().unwrap();
        let briefing = link.briefing("B7").unwrap();
        let reply = link.request_undo_last_merge("undo".into(), &briefing);
        let result = if step == 0 {
            reply
        } else {
            let ch = reply.unwrap().challenge.unwrap();
            let now = link.snapshot().unwrap().at;
            link.confirm(&ch.challenge_id, "ok".into(), now)
        };
        assert_eq!(result, Err(LinkError::Protocol));
        assert!(link.snapshot().is_none());
        assert!(link.challenge().is_none());
        assert_eq!(link.client_mut().requests().len(), step + 1);
    }
}
