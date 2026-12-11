//! The Mock engine and its scenarios (DESIGN.md §27.13, §33): every scenario plays to its end
//! through the reducer, and the screen flows it fixes hold.

use orch_client::{ClientError, EngineClient, same_major};
use orch_contract::*;
use orch_mock::{MockEngine, ScenarioError, scenario_names};

fn request(
    id: &str,
    action: ActionKind,
    item_id: Option<&str>,
    params: ActionParams,
) -> ActionRequest {
    ActionRequest {
        request_id: id.into(),
        action,
        item_id: item_id.map(Into::into),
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

#[test]
fn every_scenario_plays_to_its_end_through_the_reducer() {
    let names = scenario_names().unwrap();
    assert!(names.len() >= 3, "{names:?}");
    for name in names {
        let mut mock = MockEngine::load(&name).unwrap_or_else(|e| panic!("{name}: {e}"));
        mock.play_to_end().unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(mock.finished(), "{name}");
        mock.check_responses()
            .unwrap_or_else(|e| panic!("{name}: responses: {e}"));
        // The state the Mock holds is the start snapshot plus every sent event.
        let replayed = reduce_all(&mock.scenario_start(), mock.sent())
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(&replayed, mock.state(), "{name}");
        if let Ok(v) = mock.hello() {
            assert_eq!(v, mock.state().contract_version, "{name}: hello");
        }
        assert!(
            same_major(&mock.state().contract_version, CONTRACT_VERSION),
            "{name}: contract_version {} against {CONTRACT_VERSION}",
            mock.state().contract_version
        );
    }
}

#[test]
fn home_quota_levels_shows_exact_lower_bound_and_unknown_and_moves_with_the_clock() {
    let mut mock = MockEngine::load("home_quota_levels").unwrap();
    let knowledge = |m: &MockEngine| -> Vec<(String, QuotaKnowledge)> {
        m.state()
            .limits
            .iter()
            .map(|r| (r.account.clone(), r.knowledge))
            .collect()
    };
    let start = mock.snapshot().unwrap();
    assert_eq!(
        knowledge(&mock),
        [
            ("acct-a".into(), QuotaKnowledge::Exact),
            ("acct-b".into(), QuotaKnowledge::LowerBound),
            ("acct-c".into(), QuotaKnowledge::Unknown),
        ]
    );
    let c = &start.limits[2];
    assert_eq!((c.window.as_deref(), c.concurrency_cap), (None, Some(1)));
    assert_eq!(c.source, QuotaSource::None);
    assert_eq!(start.limits[0].used_pct, Some(42.0));

    // 300 s old at the start: still exact at +1500, a lower bound past 30 minutes.
    mock.advance(1500.0).unwrap();
    assert_eq!(knowledge(&mock)[0].1, QuotaKnowledge::Exact);
    let before = mock.sent().len();
    mock.advance(1.0).unwrap();
    assert_eq!(knowledge(&mock)[0].1, QuotaKnowledge::LowerBound);
    let upserts: Vec<_> = mock.sent()[before..]
        .iter()
        .filter_map(|e| match &e.body {
            UxEventBody::LimitUpsert { limit } => Some(limit.account.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(upserts, ["acct-a"], "only the row whose derivation changed");

    // acct-b resets an hour after the start: then it is unknown.
    mock.advance(3600.0).unwrap();
    assert_eq!(knowledge(&mock)[1].1, QuotaKnowledge::Unknown);
    assert_eq!(
        limits::safety_from_knowledge(&mock.state().limits[1]),
        Some(LimitSafety::Unknown)
    );

    // A client that follows the events sees the same rows.
    let mut seen = start;
    for e in mock.events(seen.seq).unwrap() {
        seen = reduce(&seen, &e).unwrap();
    }
    assert_eq!(seen.limits, mock.state().limits);
}

#[test]
fn confirm_modal_human_only_needs_the_challenge_then_resumes() {
    let mut mock = MockEngine::load("confirm_modal_human_only").unwrap();
    let start = mock.snapshot().unwrap();
    assert_eq!(start.engine.state, EngineState::Paused);
    let item = &start.todo.decide_now[0];
    let spec = &item.actions[0];
    assert!(spec.human_only && spec.needs_confirm);

    let resume = request(
        "r1",
        ActionKind::Resume,
        Some(&item.item_id),
        ActionParams::Resume {
            scope: "all".into(),
            target: None,
        },
    );
    let first = mock.act(&resume).unwrap();
    assert_eq!(first.request_id, "r1");
    assert_eq!(first.status, ActionStatus::NeedsConfirm);
    let challenge = first.challenge.unwrap();
    assert!(challenge.human_only);
    assert_eq!(challenge.op, ActionKind::Resume);
    assert!(
        mock.events(start.seq).unwrap().is_empty(),
        "nothing happens before confirm"
    );

    let confirm = request(
        "r2",
        ActionKind::Confirm,
        None,
        ActionParams::Confirm {
            challenge_id: challenge.challenge_id,
        },
    );
    let done = mock.act(&confirm).unwrap();
    assert_eq!(
        (done.request_id.as_str(), done.status),
        ("r2", ActionStatus::Done)
    );
    let mut seen = start;
    for e in mock.events(seen.seq).unwrap() {
        seen = reduce(&seen, &e).unwrap();
    }
    assert_eq!(seen.engine.state, EngineState::Running);
    assert!(seen.engine.stops.is_empty());
    assert!(seen.todo.decide_now.is_empty());

    // Each scripted answer is used once: a second confirm is refused.
    let again = mock.act(&confirm).unwrap();
    assert_eq!(again.status, ActionStatus::Rejected);
    assert_eq!(again.error.unwrap().message.key, MessageKey::ErrorRefused);
    assert_eq!(mock.requests().len(), 3);
}

#[test]
fn engine_offline_answers_nothing() {
    let mut mock = MockEngine::load("engine_offline").unwrap();
    assert!(matches!(mock.hello(), Err(ClientError::Offline(_))));
    assert!(matches!(mock.snapshot(), Err(ClientError::Offline(_))));
    assert!(matches!(mock.events(0), Err(ClientError::Offline(_))));
    assert!(matches!(
        mock.query("snapshot", &serde_json::Value::Null),
        Err(ClientError::Offline(_))
    ));
}

#[test]
fn a_scenario_the_reducer_refuses_does_not_play() {
    let mut s: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(orch_mock::scenario_dir().join("engine_offline.json")).unwrap(),
    )
    .unwrap();
    s["offline"] = false.into();
    s["script"] = serde_json::json!([
        {"after_s": 1, "event": {"kind": "card_removed", "card_id": "C00009"}}
    ]);
    let mut mock = MockEngine::from_json(&s.to_string()).unwrap();
    let err = mock.advance(1.0).unwrap_err();
    assert!(
        matches!(
            &err,
            ScenarioError::Reduce {
                error: ReduceError::Unknown { what: "card", .. },
                ..
            }
        ),
        "{err}"
    );

    s["script"] = serde_json::json!([
        {"after_s": 5, "event": {"kind": "heartbeat"}},
        {"after_s": 4, "event": {"kind": "heartbeat"}}
    ]);
    assert!(matches!(
        MockEngine::from_json(&s.to_string()),
        Err(ScenarioError::Script(_))
    ));

    s["script"] = serde_json::json!([]);
    s["extra"] = 1.into();
    assert!(matches!(
        MockEngine::from_json(&s.to_string()),
        Err(ScenarioError::Parse(_))
    ));
}

#[test]
fn queries_answer_by_name() {
    let mut s: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(orch_mock::scenario_dir().join("engine_offline.json")).unwrap(),
    )
    .unwrap();
    s["offline"] = false.into();
    s["queries"] = serde_json::json!({"settings": {"x": 1}});
    let mut mock = MockEngine::from_json(&s.to_string()).unwrap();
    assert_eq!(
        mock.query("settings", &serde_json::Value::Null).unwrap(),
        serde_json::json!({"x": 1})
    );
    assert!(matches!(
        mock.query("peek", &serde_json::Value::Null),
        Err(ClientError::UnknownQuery(_))
    ));
}

/// Every phase-0 session and goal a scenario can show: the start, the script and the answers.
fn sessions_and_goals(name: &str) -> (Vec<Phase0Session>, Vec<GoalRow>) {
    let mut mock = MockEngine::load(name).unwrap();
    let mut sessions = mock.scenario_start().phase0;
    let mut goals = mock.scenario_start().goals;
    mock.play_to_end().unwrap();
    let text =
        std::fs::read_to_string(orch_mock::scenario_dir().join(format!("{name}.json"))).unwrap();
    let raw: serde_json::Value = serde_json::from_str(&text).unwrap();
    let bodies = mock.sent().iter().map(|e| e.body.clone()).chain(
        raw["responses"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|r| r["events"].as_array().cloned().unwrap_or_default())
            .map(|b| serde_json::from_value::<UxEventBody>(b).unwrap()),
    );
    for body in bodies {
        match body {
            UxEventBody::Phase0Update { session } => sessions.push(session),
            UxEventBody::GoalUpsert { goal } => goals.push(goal),
            _ => {}
        }
    }
    (sessions, goals)
}

#[test]
fn questions_follow_the_fixed_format_and_auto_asks_at_most_one() {
    for name in scenario_names().unwrap() {
        let (sessions, goals) = sessions_and_goals(&name);
        for s in &sessions {
            for q in &s.questions {
                let n: Vec<i64> = q.options.iter().map(|o| o.n).collect();
                assert_eq!(
                    n,
                    [1, 2, 3],
                    "{name} {}: exactly three options",
                    q.question_id
                );
                let rec: Vec<i64> = q
                    .options
                    .iter()
                    .filter(|o| o.recommended)
                    .map(|o| o.n)
                    .collect();
                assert_eq!(
                    rec,
                    [1],
                    "{name} {}: only option 1 is recommended",
                    q.question_id
                );
                assert_ne!(
                    q.prompt.origin,
                    TextOrigin::Human,
                    "{name}: questions are model text"
                );
            }
            let max = match s.approval_mode {
                ApprovalMode::Auto => 1,
                _ => 3,
            };
            assert!(
                s.questions.len() <= max,
                "{name}: {} questions",
                s.questions.len()
            );
            if s.folder.kind == FolderKind::Empty {
                for g in goals.iter().filter(|g| g.goal_id == s.goal_id) {
                    assert!(
                        !matches!(g.playbook, PlaybookKind::Bugfix | PlaybookKind::Gardening),
                        "{name}: an empty folder has nothing to fix or keep"
                    );
                }
            }
        }
    }
}

fn answer(id: &str, qid: &str, choice: AnswerChoice, free: Option<&str>) -> ActionRequest {
    request(
        id,
        ActionKind::Phase0Answer,
        None,
        ActionParams::Phase0Answer {
            question_id: qid.into(),
            choice,
            free_text: free.map(Into::into),
        },
    )
}

#[test]
fn s0_three_questions_records_three_kinds_of_answer_then_makes_the_blueprint() {
    let mut mock = MockEngine::load("s0_three_questions").unwrap();
    let start = mock.snapshot().unwrap();
    assert_eq!(start.phase0[0].phase, GoalPhase::Intake);
    assert!(
        start.phase0[0].questions.is_empty(),
        "questions come after the plan call"
    );
    mock.play_to_end().unwrap();
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Questioning);
    assert_eq!(mock.state().phase0[0].questions.len(), 3);

    for (i, (qid, choice, free)) in [
        ("Q1", AnswerChoice::Opt1, None),
        ("Q2", AnswerChoice::Free, Some("50MB까지")),
        ("Q3", AnswerChoice::AiDecide, None),
    ]
    .into_iter()
    .enumerate()
    {
        let r = mock
            .act(&answer(&format!("a{i}"), qid, choice, free))
            .unwrap();
        assert_eq!(r.status, ActionStatus::Done);
    }
    let answers: Vec<_> = mock.state().phase0[0]
        .questions
        .iter()
        .map(|q| {
            let a = q.answer.as_ref().unwrap();
            (
                a.choice,
                a.free_text.as_ref().map(|t| (t.text.clone(), t.origin)),
            )
        })
        .collect();
    assert_eq!(
        answers,
        [
            (AnswerChoice::Opt1, None),
            (
                AnswerChoice::Free,
                Some(("50MB까지".to_owned(), TextOrigin::Human))
            ),
            (AnswerChoice::AiDecide, None),
        ]
    );
    let done = mock
        .act(&request(
            "d",
            ActionKind::Phase0QuestionsDone,
            None,
            ActionParams::Phase0QuestionsDone {},
        ))
        .unwrap();
    assert_eq!(done.status, ActionStatus::Accepted);
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Blueprint);
    assert_eq!(mock.state().phase0[0].phase, GoalPhase::Blueprint);
}

#[test]
fn s0_empty_folder_goes_on_with_unanswered_questions() {
    let mut mock = MockEngine::load("s0_empty_folder").unwrap();
    mock.play_to_end().unwrap();
    let s = &mock.state().phase0[0];
    assert_eq!(s.folder.kind, FolderKind::Empty);
    assert_eq!(s.attachments[0].name, "요강.md");
    assert_eq!(mock.state().goals[0].playbook, PlaybookKind::Prototype);
    mock.act(&answer("a", "Q1", AnswerChoice::Opt1, None))
        .unwrap();
    // Enter with Q2 unanswered: the AI decides the rest (U12).
    mock.act(&request(
        "d",
        ActionKind::Phase0QuestionsDone,
        None,
        ActionParams::Phase0QuestionsDone {},
    ))
    .unwrap();
    let s = &mock.state().phase0[0];
    assert_eq!(s.phase, GoalPhase::Blueprint);
    assert!(s.questions[1].answer.is_none());
}

#[test]
fn s0_plain_folder_starts_the_goal_with_git_init() {
    let mut mock = MockEngine::load("s0_plain_folder").unwrap();
    assert!(mock.snapshot().unwrap().goals.is_empty());
    // Before starting, the screen asks the engine what the folder is (DESIGN.md §27.5 `folder`).
    let folder: FolderInfo = serde_json::from_value(
        mock.query("folder", &serde_json::json!({"path": "."}))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(folder.kind, FolderKind::Plain);
    assert!(folder.default_branch.is_none());
    let start = request(
        "s",
        ActionKind::Phase0Start,
        None,
        ActionParams::Phase0Start {
            text: "이 폴더의 메모 앱에 검색을 붙여 줘".into(),
            attachments: vec![],
            folder_choice: "git_init".into(),
            approval_mode: None,
        },
    );
    let r = mock.act(&start).unwrap();
    assert_eq!(r.status, ActionStatus::Accepted);
    assert_eq!(
        r.result,
        Some(ActionResult::Goal {
            goal_id: "G1".into()
        })
    );
    let st = mock.state();
    assert_eq!(st.goals[0].phase, GoalPhase::Blueprint);
    assert_eq!(st.phase0[0].folder.kind, FolderKind::Plain);
    assert!(
        st.phase0[0].questions.is_empty(),
        "nothing to ask: straight to the blueprint"
    );
}
