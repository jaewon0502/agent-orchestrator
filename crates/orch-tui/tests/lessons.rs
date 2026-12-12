use orch_contract::{
    ActionKind, ActionParams, ActionResult, ActionStatus, GoalPhase, PlaybookKind, TodoItem,
    TodoKind, Urgency,
};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LessonDecision, LinkError};
use serde_json::json;

fn connected(mock: MockEngine) -> EngineLink<MockEngine> {
    let mut link = EngineLink::new(mock);
    link.connect().unwrap();
    link
}

fn lesson(link: &EngineLink<MockEngine>, id: &str) -> TodoItem {
    link.snapshot()
        .unwrap()
        .todo
        .fyi
        .iter()
        .find(|row| {
            row.kind == TodoKind::LessonSuggest && row.target.as_ref().is_some_and(|t| t.id == id)
        })
        .unwrap()
        .clone()
}

#[test]
fn the_official_lessons_accept_the_gardening_goal_and_dismiss_the_other_suggestion() {
    let mut link = connected(MockEngine::load("s5_lesson_suggest").unwrap());
    link.client_mut().play_to_end().unwrap();
    link.poll().unwrap();
    let n3 = lesson(&link, "N3");
    let n4 = lesson(&link, "N4");
    let accepted = link
        .decide_lesson("accept".into(), &n3, LessonDecision::Accept)
        .unwrap();
    assert_eq!(accepted.status, ActionStatus::Accepted);
    assert_eq!(
        accepted.result,
        Some(ActionResult::Goal {
            goal_id: "G4".into()
        })
    );
    let req = &link.client_mut().requests()[0];
    assert_eq!(req.item_id.as_ref(), Some(&n3.item_id));
    assert_eq!(req.expect.item_version, Some(n3.version));
    assert_eq!(req.target, n3.target);
    assert_eq!(
        req.params,
        ActionParams::LessonAccept {
            lesson_id: "N3".into()
        }
    );
    link.poll().unwrap();
    assert!(
        link.snapshot()
            .unwrap()
            .goals
            .iter()
            .any(|goal| goal.goal_id == "G4"
                && goal.playbook == PlaybookKind::Gardening
                && goal.phase == GoalPhase::Preparing)
    );
    assert_eq!(
        link.decide_lesson("late".into(), &n3, LessonDecision::Dismiss),
        Err(LinkError::InvalidAction)
    );
    let dismissed = link
        .decide_lesson("dismiss".into(), &n4, LessonDecision::Dismiss)
        .unwrap();
    assert_eq!(dismissed.status, ActionStatus::Done);
    assert!(dismissed.result.is_none());
    link.poll().unwrap();
    assert!(
        !link
            .snapshot()
            .unwrap()
            .todo
            .fyi
            .iter()
            .any(|i| i.item_id == n3.item_id || i.item_id == n4.item_id)
    );
    assert_eq!(link.client_mut().requests().len(), 2);
}

#[test]
fn raw_lesson_requests_must_match_the_displayed_version_target_and_lesson() {
    let mut link = connected(MockEngine::load("s5_lesson_suggest").unwrap());
    let row = lesson(&link, "N3");
    link.decide_lesson("accept".into(), &row, LessonDecision::Accept)
        .unwrap();
    let good = link.client_mut().requests()[0].clone();
    let mut crossed = good.clone();
    crossed.params = ActionParams::LessonAccept {
        lesson_id: "N4".into(),
    };
    let mut rowless = crossed.clone();
    rowless.target = None;
    rowless.item_id = None;
    rowless.expect.item_version = None;
    let mut wrong_version = good.clone();
    wrong_version.expect.item_version = Some(row.version + 1);
    let mut target_only = good.clone();
    target_only.item_id = None;
    target_only.expect.item_version = None;
    let mut mismatched_action = good.clone();
    mismatched_action.action = ActionKind::LessonDismiss;
    let mut missing_target = good;
    missing_target.target = None;
    for invalid in [
        crossed,
        rowless,
        wrong_version,
        target_only,
        mismatched_action,
        missing_target,
    ] {
        assert_eq!(link.act(&invalid), Err(LinkError::InvalidAction));
    }
    assert_eq!(link.client_mut().requests().len(), 1);
}

#[test]
fn a_lesson_requires_its_human_confirmation_and_retires_it_when_the_row_changes() {
    let mut snapshot = MockEngine::load("s5_lesson_suggest")
        .unwrap()
        .scenario_start();
    let row = snapshot
        .todo
        .fyi
        .iter_mut()
        .find(|i| i.kind == TodoKind::LessonSuggest)
        .unwrap();
    let dismiss = row
        .actions
        .iter_mut()
        .find(|a| a.action == Some(ActionKind::LessonDismiss))
        .unwrap();
    dismiss.needs_confirm = true;
    dismiss.human_only = true;
    let mut revised = row.clone();
    revised.version += 1;
    for human_only in [false, true] {
        let data = json!({
            "about":"Revising a lesson while its confirmation is open", "snapshot":snapshot,
            "responses":[{"match":{"action":"lesson_dismiss"},
                "response":{"request_id":"","status":"needs_confirm","challenge":{
                    "challenge_id":"lesson","op":"lesson_dismiss","human_only":human_only,
                    "op_label":{"key":"action.lesson_dismiss.label"}, "expires_at":snapshot.at + 60.0
                }}, "events":[{"kind":"todo_upsert","item":revised}]}]
        });
        let mut link = connected(MockEngine::from_json(&data.to_string()).unwrap());
        let displayed = lesson(&link, "N3");
        let response = link.decide_lesson("dismiss".into(), &displayed, LessonDecision::Dismiss);
        if human_only {
            assert_eq!(response.unwrap().status, ActionStatus::NeedsConfirm);
            assert!(link.challenge().unwrap().human_only);
            link.poll().unwrap();
            assert_eq!(lesson(&link, "N3").version, revised.version);
            assert_eq!(
                link.confirm("lesson", "late".into(), snapshot.at),
                Err(LinkError::NoConfirmation)
            );
        } else {
            assert_eq!(response, Err(LinkError::Protocol));
        }
        assert!(link.challenge().is_none());
        assert_eq!(link.client_mut().requests().len(), 1);
    }
}

#[test]
fn only_an_unambiguous_offer_on_a_current_fyi_lesson_row_is_actionable() {
    let baseline = MockEngine::load("s5_lesson_suggest")
        .unwrap()
        .scenario_start();
    for case in [
        "other kind",
        "wrong urgency",
        "wrong list",
        "missing offer",
        "duplicate offer",
    ] {
        let mut s = baseline.clone();
        let at = s
            .todo
            .fyi
            .iter()
            .position(|i| i.kind == TodoKind::LessonSuggest)
            .unwrap();
        let mut row = s.todo.fyi.remove(at);
        match case {
            "other kind" => row.kind = TodoKind::BriefingUnread,
            "wrong urgency" => row.urgency = Urgency::DecideNow,
            "wrong list" => s.todo.decide_now.push(row.clone()),
            "missing offer" => row
                .actions
                .retain(|a| a.action != Some(ActionKind::LessonDismiss)),
            _ => {
                let mut duplicate = row
                    .actions
                    .iter()
                    .find(|a| a.action == Some(ActionKind::LessonDismiss))
                    .unwrap()
                    .clone();
                duplicate.human_only = true;
                row.actions.push(duplicate);
            }
        }
        if case != "wrong list" {
            s.todo.fyi.push(row.clone());
        }
        let data = json!({"about":"Invalid lesson menu", "snapshot":s});
        let mut link = connected(MockEngine::from_json(&data.to_string()).unwrap());
        assert_eq!(
            link.decide_lesson("dismiss".into(), &row, LessonDecision::Dismiss),
            Err(LinkError::InvalidAction),
            "{case}"
        );
        assert!(link.client_mut().requests().is_empty());
    }
}
