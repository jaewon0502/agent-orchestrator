//! Screen 0 drives the official scenarios through the same link as the terminal.
use orch_contract::{
    ActionParams, ActionRequest, ActionResult, ActionStatus, AnswerChoice, ApprovalMode, Expect,
    FolderKind, GoalPhase, Snapshot, TargetRef, ids::Kind,
};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkError, Sync};

fn connected(name: &str) -> EngineLink<MockEngine> {
    let mut link = EngineLink::new(MockEngine::load(name).unwrap());
    assert_eq!(link.connect(), Ok(Sync::Snapshot));
    link
}

fn request(id: &str, params: ActionParams) -> ActionRequest {
    ActionRequest {
        request_id: id.into(),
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

fn answer(qid: &str, choice: AnswerChoice, free: Option<&str>) -> ActionRequest {
    request(
        qid,
        ActionParams::Phase0Answer {
            question_id: qid.into(),
            choice,
            free_text: free.map(Into::into),
        },
    )
}

fn done() -> ActionRequest {
    request("done", ActionParams::Phase0QuestionsDone {})
}

fn start(text: &str, folder: &str) -> ActionRequest {
    request(
        "start",
        ActionParams::Phase0Start {
            text: text.into(),
            attachments: vec![],
            folder_choice: folder.into(),
            approval_mode: None,
        },
    )
}

fn poll_changes(link: &mut EngineLink<MockEngine>) {
    assert!(matches!(link.poll(), Ok(Sync::Events(n)) if n > 0));
    let expected = link.client_mut().state().clone();
    assert_eq!(link.snapshot(), Some(&expected));
    assert_eq!(link.poll(), Ok(Sync::Events(0)));
}

fn submit(
    link: &mut EngineLink<MockEngine>,
    req: ActionRequest,
    status: ActionStatus,
) -> Option<ActionResult> {
    let before = link.snapshot().unwrap().seq;
    let reply = link.act(&req).unwrap();
    assert_eq!(reply.status, status);
    assert_eq!(link.client_mut().requests().last(), Some(&req));
    // The acknowledgement alone must not advance the screen's event cursor.
    assert_eq!(link.snapshot().unwrap().seq, before);
    poll_changes(link);
    reply.result
}

#[test]
fn questions_and_partial_answers_reach_the_blueprint_through_events() {
    use AnswerChoice::{AiDecide, Free, Opt1};
    for (name, count, answers) in [
        ("s0_three_questions", 3, 3),
        ("s0_empty_folder", 2, 1),
        ("s0_auto_one_question", 1, 1),
    ] {
        let mut link = connected(name);
        assert_eq!(link.snapshot().unwrap().phase0[0].phase, GoalPhase::Intake);
        link.client_mut().play_to_end().unwrap();
        poll_changes(&mut link);
        let session = &link.snapshot().unwrap().phase0[0];
        assert_eq!(session.phase, GoalPhase::Questioning);
        assert_eq!(session.questions.len(), count);
        assert_eq!(
            session.approval_mode == ApprovalMode::Auto,
            name == "s0_auto_one_question"
        );
        for (i, (choice, free)) in [(Opt1, None), (Free, Some("50MB까지")), (AiDecide, None)]
            .into_iter()
            .take(answers)
            .enumerate()
        {
            let qid = &link.snapshot().unwrap().phase0[0].questions[i].question_id;
            let req = answer(qid, choice, free);
            assert_eq!(submit(&mut link, req, ActionStatus::Done), None);
            let question = &link.snapshot().unwrap().phase0[0].questions[i];
            let recorded = question.answer.as_ref().unwrap();
            assert_eq!(recorded.choice, choice);
            assert_eq!(recorded.free_text.as_ref().map(|t| t.text.as_str()), free);
        }
        assert_eq!(submit(&mut link, done(), ActionStatus::Accepted), None);
        let snapshot = link.snapshot().unwrap();
        assert_eq!(snapshot.goals[0].phase, GoalPhase::Blueprint);
        assert_eq!(snapshot.phase0[0].phase, GoalPhase::Blueprint);
        assert!(
            snapshot.phase0[0].questions[answers..]
                .iter()
                .all(|q| q.answer.is_none())
        );
    }
}

#[test]
fn plain_folder_git_init_starts_a_goal_without_questions() {
    let mut link = connected("s0_plain_folder");
    assert!(link.snapshot().unwrap().goals.is_empty());
    let req = start("이 폴더의 메모 앱에 검색을 붙여 줘", "git_init");
    let result = submit(&mut link, req, ActionStatus::Accepted);
    let session = &link.snapshot().unwrap().phase0[0];
    assert_eq!(
        result,
        Some(ActionResult::Goal {
            goal_id: session.goal_id.clone()
        })
    );
    assert_eq!(session.folder.kind, FolderKind::Plain);
    assert!(session.questions.is_empty());
    assert_eq!(session.phase, GoalPhase::Blueprint);
}

fn refused(link: &mut EngineLink<MockEngine>, req: ActionRequest) {
    assert_eq!(link.act(&req), Err(LinkError::InvalidAction), "{req:?}");
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn invalid_start_and_out_of_phase_or_malformed_answers_never_reach_the_engine() {
    use AnswerChoice::{AiDecide, Free, Opt1};
    let mut plain = connected("s0_plain_folder");
    refused(&mut plain, start("   ", "git_init"));
    refused(&mut plain, start("search", "unknown"));

    let mut link = connected("s0_three_questions");
    refused(&mut link, answer("q1", Opt1, None));
    refused(&mut link, done());
    link.client_mut().play_to_end().unwrap();
    poll_changes(&mut link);
    let id = link.snapshot().unwrap().phase0[0].questions[0]
        .question_id
        .clone();
    for req in [
        answer("Q1", Opt1, None),
        answer("q999", Opt1, None),
        answer(&id, Free, None),
        answer(&id, Free, Some("  ")),
        answer(&id, Opt1, Some("extra")),
        answer(&id, AiDecide, Some("extra")),
    ] {
        refused(&mut link, req);
    }
    for mut req in [answer(&id, Opt1, None), done()] {
        req.target = Some(TargetRef::new(Kind::Goal, "G2").unwrap());
        refused(&mut link, req);
    }
}

fn with_questions(edit: impl FnOnce(&mut Snapshot)) -> EngineLink<MockEngine> {
    let mut mock = MockEngine::load("s0_auto_one_question").unwrap();
    mock.play_to_end().unwrap();
    let mut snapshot = mock.state().clone();
    edit(&mut snapshot);
    let data = serde_json::json!({"about": "question validation", "snapshot": snapshot});
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    link
}

#[test]
fn an_option_must_be_offered_by_number() {
    let mut link = with_questions(|s| s.phase0[0].questions[0].options.retain(|o| o.n != 2));
    let qid = &link.snapshot().unwrap().phase0[0].questions[0].question_id;
    let req = answer(qid, AnswerChoice::Opt2, None);
    refused(&mut link, req);
}

#[test]
fn repeated_question_ids_require_an_explicit_goal() {
    let mut link = with_questions(|s| {
        let mut goal = s.goals[0].clone();
        let mut session = s.phase0[0].clone();
        goal.goal_id = "G2".into();
        session.goal_id = goal.goal_id.clone();
        s.goals.push(goal);
        s.phase0.push(session);
    });
    let qid = &link.snapshot().unwrap().phase0[0].questions[0].question_id;
    let mut req = answer(qid, AnswerChoice::Opt1, None);
    refused(&mut link, req.clone());
    refused(&mut link, done());
    req.target = Some(TargetRef::new(Kind::Goal, "G2").unwrap());
    // This mock has no scripted responses, so a forwarded request gets a rejection.
    assert_eq!(link.act(&req).unwrap().status, ActionStatus::Rejected);
    assert_eq!(link.client_mut().requests(), &[req]);
}
