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

/// Scenarios whose flow test acts every scripted response (each such test ends with `all_used`).
const ACTED: &[&str] = &[
    "confirm_modal_human_only",
    "s0_auto_one_question",
    "s0_empty_folder",
    "s0_plain_folder",
    "s0_three_questions",
    "s1_cli",
    "s1_ml",
    "s1_playbook_auto",
    "s1_stale_confirm",
    "s1_violations",
    "s1_web",
    "s2_local_fail",
    "s2_metric_docker_down",
    "s3_arena",
    "s3_plan_failed",
];

#[track_caller]
fn all_used(mock: &MockEngine) {
    assert!(
        mock.unused_responses().is_empty(),
        "responses never acted: {:?}",
        mock.unused_responses()
    );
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
        match mock.hello() {
            Ok(v) => assert_eq!(v, mock.state().contract_version, "{name}: hello"),
            Err(ClientError::Offline(_)) => {
                assert!(mock.snapshot().is_err(), "{name}: offline for hello only")
            }
            Err(e) => panic!("{name}: hello: {e}"),
        }
        // Checking the responses does not move the engine, and starts after the whole script
        // even when the clock has not got there.
        let fresh = MockEngine::load(&name).unwrap();
        let before = fresh.state().clone();
        fresh
            .check_responses()
            .unwrap_or_else(|e| panic!("{name}: responses from the start: {e}"));
        assert_eq!(fresh.state(), &before, "{name}");
        // A scenario with scripted responses has a flow test that acts every one of them.
        if !fresh.unused_responses().is_empty() {
            assert!(
                ACTED.contains(&name.as_str()),
                "{name}: no flow test acts its responses"
            );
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

    // A challenge answers once: a second confirm is expired (DESIGN.md §27.5).
    let again = mock.act(&confirm).unwrap();
    assert_eq!(again.status, ActionStatus::Rejected);
    let err = again.error.unwrap();
    assert_eq!(
        (err.code.as_str(), err.message.key),
        ("confirm_expired", MessageKey::ErrorConfirmExpired)
    );
    assert_eq!(mock.requests().len(), 3);
    all_used(&mock);
}

#[test]
fn confirm_answers_only_an_open_challenge_before_it_expires() {
    let confirm = |id: &str, challenge: &str| {
        request(
            id,
            ActionKind::Confirm,
            None,
            ActionParams::Confirm {
                challenge_id: challenge.into(),
            },
        )
    };
    let resume = request(
        "r",
        ActionKind::Resume,
        Some("resume_all:all"),
        ActionParams::Resume {
            scope: "all".into(),
            target: None,
        },
    );
    // An id the Mock never gave.
    let mut mock = MockEngine::load("confirm_modal_human_only").unwrap();
    let r = mock.act(&confirm("c0", "ch-1")).unwrap();
    let err = r.error.unwrap();
    assert_eq!(
        (r.status, err.code.as_str(), err.message.key),
        (
            ActionStatus::Rejected,
            "challenge_unknown",
            MessageKey::ErrorChallengeUnknown
        )
    );
    // Too late: nothing happens, and the scripted confirm answer stays unused.
    let challenge = mock.act(&resume).unwrap().challenge.unwrap();
    let wait = challenge.expires_at - mock.now() + 1.0;
    mock.advance(wait).unwrap();
    let seq = mock.state().seq;
    let r = mock.act(&confirm("c1", &challenge.challenge_id)).unwrap();
    assert_eq!(r.error.unwrap().code, "confirm_expired");
    assert_eq!(mock.state().seq, seq);
    assert_eq!(mock.unused_responses(), [1]);
}

#[test]
fn a_response_that_names_params_answers_only_those_params() {
    // s0_three_questions answers q1 with choice 1; another choice for q1, or a question it does
    // not have, is refused and leaves the answers unused.
    let mut mock = MockEngine::load("s0_three_questions").unwrap();
    mock.play_to_end().unwrap();
    for wrong in [
        answer("w1", "q1", AnswerChoice::Opt2, None),
        answer("w2", "q9", AnswerChoice::Opt1, None),
    ] {
        let r = mock.act(&wrong).unwrap();
        assert_eq!(r.error.unwrap().message.key, MessageKey::ErrorRefused);
    }
    assert_eq!(mock.unused_responses(), [0, 1, 2, 3]);
    let r = mock
        .act(&answer("a", "q1", AnswerChoice::Opt1, None))
        .unwrap();
    assert_eq!(r.status, ActionStatus::Done);
    // Text a person types is not pinned.
    let r = mock
        .act(&answer("b", "q2", AnswerChoice::Free, Some("다른 글")))
        .unwrap();
    assert_eq!(r.status, ActionStatus::Done);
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
        ("q1", AnswerChoice::Opt1, None),
        ("q2", AnswerChoice::Free, Some("50MB까지")),
        ("q3", AnswerChoice::AiDecide, None),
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
    all_used(&mock);
}

#[test]
fn s0_empty_folder_goes_on_with_unanswered_questions() {
    let mut mock = MockEngine::load("s0_empty_folder").unwrap();
    mock.play_to_end().unwrap();
    let s = &mock.state().phase0[0];
    assert_eq!(s.folder.kind, FolderKind::Empty);
    assert_eq!(s.attachments[0].name, "요강.md");
    assert_eq!(mock.state().goals[0].playbook, PlaybookKind::Prototype);
    mock.act(&answer("a", "q1", AnswerChoice::Opt1, None))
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
    all_used(&mock);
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
    all_used(&mock);
}

#[test]
fn every_blueprint_follows_its_playbook_template() {
    for name in scenario_names().unwrap() {
        let (sessions, _) = sessions_and_goals(&name);
        for bp in sessions.iter().filter_map(|s| s.blueprint.as_ref()) {
            let roles: Vec<MilestoneRole> = bp
                .contracts
                .work
                .milestones
                .iter()
                .map(|m| m.role)
                .collect();
            use MilestoneRole as R;
            let want: &[MilestoneRole] = match bp.playbook {
                PlaybookKind::Feature | PlaybookKind::Prototype => {
                    &[R::Demo, R::Extend, R::AcceptSweep]
                }
                PlaybookKind::Bugfix => &[R::Repro, R::RootFix, R::AcceptSweep],
                PlaybookKind::Hillclimb => &[R::Baseline, R::Experiment, R::Confirm],
                PlaybookKind::Gardening => &[R::Lock, R::Cleanup, R::AcceptSweep],
                other => panic!("{name}: playbook {other:?}"),
            };
            assert_eq!(
                roles, want,
                "{name} v{}: milestone roles (DESIGN.md §25.4)",
                bp.version
            );
            for m in &bp.contracts.work.milestones {
                assert_eq!(
                    m.hillclimb.is_some(),
                    m.role == R::Experiment,
                    "{name}: hillclimb stop only on the experiment milestone"
                );
            }
            assert!(
                bp.arena.is_none() || bp.playbook == PlaybookKind::Prototype,
                "{name}: arena"
            );
            if !bp.violations.is_empty() {
                assert!(
                    bp.confirmed.is_none(),
                    "{name}: a blueprint with violations is not confirmed"
                );
            }
            // §25.2: the estimate on screen 1 is provisional; `playbook_auto` shows as an AI choice.
            assert!(
                bp.eta.provisional,
                "{name}: screen 1 estimate is provisional"
            );
            let want = if bp.playbook_auto {
                FieldOrigin::AiAuto
            } else {
                FieldOrigin::Human
            };
            assert_eq!(
                bp.field_origins.get("playbook"),
                Some(&want),
                "{name}: playbook origin"
            );
            if let Some(c) = &bp.confirmed {
                assert!(
                    c.by == "human" || c.by == "countdown",
                    "{name}: confirmed by {}",
                    c.by
                );
            }
            for t in &bp.transitions {
                assert!(
                    bp.states.contains(&t.src) && bp.states.contains(&t.dst),
                    "{name}: transition {}->{} outside the states",
                    t.src,
                    t.dst
                );
            }
        }
    }
}

fn blueprint_of(mock: &MockEngine) -> Blueprint {
    mock.state().phase0[0]
        .blueprint
        .clone()
        .expect("a blueprint")
}

fn confirm_request(id: &str, bp: &Blueprint) -> ActionRequest {
    let mut r = request(
        id,
        ActionKind::BlueprintConfirm,
        None,
        ActionParams::BlueprintConfirm {},
    );
    r.expect.blueprint = Some(BlueprintRef {
        goal_id: bp.goal_id.clone(),
        version: bp.version,
        hash: bp.hash.clone(),
    });
    r
}

#[test]
fn s1_web_confirms_and_moves_to_preparation() {
    let mut mock = MockEngine::load("s1_web").unwrap();
    assert!(
        mock.state().phase0[0].blueprint.is_none(),
        "the blueprint is still being made"
    );
    mock.play_to_end().unwrap();
    let bp = blueprint_of(&mock);
    assert_eq!(
        (bp.form, bp.playbook, bp.playbook_auto),
        (ArtifactForm::WebApp, PlaybookKind::Prototype, true)
    );
    assert_eq!(bp.states, ["empty", "loading", "results", "error"]);
    let r = mock.act(&confirm_request("c", &bp)).unwrap();
    assert_eq!(r.status, ActionStatus::Accepted);
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Preparing);
    assert_eq!(blueprint_of(&mock).confirmed.unwrap().by, "human");
    all_used(&mock);
}

#[test]
fn s1_auto_countdown_confirms_by_itself_after_twenty_seconds() {
    let mut mock = MockEngine::load("s1_auto_countdown").unwrap();
    mock.advance(6.0).unwrap();
    let s = &mock.state().phase0[0];
    assert_eq!(s.countdown_deadline.map(|d| d - mock.now()), Some(20.0));
    mock.advance(19.0).unwrap();
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Blueprint, "not yet");
    mock.advance(1.0).unwrap();
    let st = mock.state();
    assert_eq!(st.goals[0].phase, GoalPhase::Preparing);
    assert_eq!(st.phase0[0].countdown_deadline, None);
    assert_eq!(blueprint_of(&mock).confirmed.unwrap().by, "countdown");
    assert!(mock.requests().is_empty(), "nobody pressed a key");
}

#[test]
fn s1_stale_confirm_refuses_the_old_version_then_confirms_the_new_one() {
    let mut mock = MockEngine::load("s1_stale_confirm").unwrap();
    mock.advance(6.0).unwrap();
    let v1 = blueprint_of(&mock);
    mock.play_to_end().unwrap();
    let r = mock.act(&confirm_request("c1", &v1)).unwrap();
    assert_eq!(r.status, ActionStatus::Stale);
    let v2 = blueprint_of(&mock);
    assert_eq!(v2.version, 2);
    assert_ne!(v2.hash, v1.hash);
    assert_eq!(
        mock.act(&confirm_request("c2", &v2)).unwrap().status,
        ActionStatus::Accepted
    );
    assert_eq!(blueprint_of(&mock).version, 2);
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Preparing);
    all_used(&mock);
}

#[test]
fn s1_violations_block_enter_until_a_revision_fixes_them() {
    let mut mock = MockEngine::load("s1_violations").unwrap();
    mock.play_to_end().unwrap();
    let bad = blueprint_of(&mock);
    assert_eq!(bad.violations.len(), 2);
    let r = mock.act(&confirm_request("c", &bad)).unwrap();
    assert_eq!(r.status, ActionStatus::Rejected);
    assert_eq!(
        r.result,
        Some(ActionResult::Violations {
            violations: bad.violations.clone()
        })
    );
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Blueprint);
    let revise = request(
        "e",
        ActionKind::BlueprintRevise,
        None,
        ActionParams::BlueprintRevise {
            text: "재현 테스트를 먼저 넣어 줘".into(),
        },
    );
    assert_eq!(mock.act(&revise).unwrap().status, ActionStatus::Accepted);
    let good = blueprint_of(&mock);
    assert_eq!(good.version, 2);
    assert!(good.violations.is_empty());
    all_used(&mock);
}

#[test]
fn s1_playbook_auto_picks_bugfix_from_a_stack_trace_and_k_switches_it() {
    let mut mock = MockEngine::load("s1_playbook_auto").unwrap();
    mock.play_to_end().unwrap();
    assert!(mock.state().phase0[0].input_text.text.contains("Traceback"));
    let bp = blueprint_of(&mock);
    assert_eq!(
        (bp.playbook, bp.playbook_auto),
        (PlaybookKind::Bugfix, true)
    );
    assert_eq!(bp.playbook_reason.key, MessageKey::PlaybookBugfix);
    let k = request(
        "k",
        ActionKind::BlueprintSetPlaybook,
        None,
        ActionParams::BlueprintSetPlaybook {
            playbook: PlaybookKind::Feature,
        },
    );
    assert_eq!(mock.act(&k).unwrap().status, ActionStatus::Done);
    let bp2 = blueprint_of(&mock);
    assert_eq!(
        (bp2.version, bp2.playbook, bp2.playbook_auto),
        (2, PlaybookKind::Feature, false)
    );
    assert_eq!(mock.state().goals[0].playbook, PlaybookKind::Feature);
    all_used(&mock);
}

#[test]
fn s1_ml_scores_locally_and_shows_the_weak_isolation_badge() {
    let mut mock = MockEngine::load("s1_ml").unwrap();
    mock.play_to_end().unwrap();
    assert_eq!(
        mock.state().goals[0].metric_scoring,
        Some(MetricScoring::Local)
    );
    let bp = blueprint_of(&mock);
    assert_eq!(
        bp.contracts.verification.metric_scoring,
        MetricScoring::Local
    );
    let exp = &bp.contracts.work.milestones[1];
    let stop = exp.hillclimb.as_ref().unwrap();
    assert_eq!(
        (stop.metric_check.as_str(), stop.min_experiments),
        ("cv_f1", 5)
    );
    let r = mock.act(&confirm_request("c", &bp)).unwrap();
    assert_eq!(r.status, ActionStatus::Accepted);
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Preparing);
    all_used(&mock);
}

/// Every snapshot a scenario passes through: the start, after each script event, then after each
/// response event in file order (as `check_responses` applies them).
fn states_of(name: &str) -> Vec<Snapshot> {
    let mut mock = MockEngine::load(name).unwrap();
    mock.play_to_end().unwrap();
    let mut states = vec![mock.scenario_start()];
    for e in mock.sent() {
        let next = reduce(states.last().unwrap(), e).unwrap();
        states.push(next);
    }
    let text =
        std::fs::read_to_string(orch_mock::scenario_dir().join(format!("{name}.json"))).unwrap();
    let raw: serde_json::Value = serde_json::from_str(&text).unwrap();
    for body in raw["responses"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|r| r["events"].as_array().cloned().unwrap_or_default())
    {
        let last = states.last().unwrap();
        let e = UxEvent {
            run_id: last.run_id.clone(),
            seq: last.seq + 1,
            at: last.at,
            body: serde_json::from_value(body).unwrap(),
        };
        let next = reduce(last, &e).unwrap();
        states.push(next);
    }
    states
}

fn menu_kinds(menu: &str) -> Option<Vec<ActionKind>> {
    use ActionKind as K;
    Some(match menu {
        "prepare" => vec![
            K::PrepareFixAuto,
            K::PrepareBackToBlueprint,
            K::PrepareCancel,
        ],
        "metric_docker_down" => vec![K::PrepareRetry, K::PrepareBackToBlueprint],
        "plan" => vec![
            K::LaunchRevise,
            K::PrepareBackToBlueprint,
            K::LaunchReplaceCards,
        ],
        _ => return None,
    })
}

#[test]
fn every_preparation_and_failure_menu_follows_screen_2_and_3() {
    for name in scenario_names().unwrap() {
        for st in states_of(&name) {
            for s in &st.phase0 {
                if let Some(p) = &s.prepare {
                    // Steps appear in the §25.3 order, at most one runs or fails at a time.
                    let pos: Vec<usize> = p
                        .steps
                        .iter()
                        .map(|(step, _)| PrepareStep::ALL.iter().position(|x| x == step).unwrap())
                        .collect();
                    assert!(
                        pos.windows(2).all(|w| w[0] < w[1]),
                        "{name}: step order {pos:?}"
                    );
                    let count =
                        |want: StepStatus| p.steps.iter().filter(|(_, x)| *x == want).count();
                    assert!(
                        count(StepStatus::Running) + count(StepStatus::Failed) <= 1,
                        "{name}"
                    );
                    assert_eq!(
                        p.failed_detail.is_some(),
                        count(StepStatus::Failed) == 1,
                        "{name}"
                    );
                    // A step only starts after every earlier step passed or was skipped.
                    let open = p
                        .steps
                        .iter()
                        .position(|(_, x)| !matches!(x, StepStatus::Ok | StepStatus::Skipped));
                    if let Some(i) = open {
                        assert_eq!(
                            i + 1,
                            p.steps.len(),
                            "{name}: steps after an unfinished one"
                        );
                    }
                    // Step 6 lands only into an empty folder (§25.3); an existing one is untouched.
                    if let Some((_, x)) = p
                        .steps
                        .iter()
                        .find(|(st, _)| *st == PrepareStep::FolderLand)
                    {
                        let empty = s.folder.kind == FolderKind::Empty;
                        assert_eq!(
                            *x == StepStatus::Skipped,
                            !empty,
                            "{name}: folder_land {x:?}"
                        );
                    }
                }
                if s.phase == GoalPhase::PrepFailed {
                    assert!(s.failure.is_some(), "{name}: prep_failed without a menu");
                }
                let Some(f) = &s.failure else { continue };
                let want = menu_kinds(&f.menu).unwrap_or_else(|| panic!("{name}: menu {}", f.menu));
                let got: Vec<ActionKind> = f.actions.iter().map(|a| a.action.unwrap()).collect();
                assert_eq!(got, want, "{name}: {} menu", f.menu);
                for (i, a) in f.actions.iter().enumerate() {
                    assert_eq!(a.key, (i + 1).to_string(), "{name}: menu keys");
                    assert_eq!(
                        a.label.key.as_str(),
                        format!("action.{}.label", a.action.unwrap().as_str()),
                        "{name}"
                    );
                    assert!(!a.human_only, "{name}: recovery is not human-only");
                }
                match f.menu.as_str() {
                    "plan" => assert_eq!(s.phase, GoalPhase::Planning, "{name}"),
                    _ => assert_eq!(s.phase, GoalPhase::PrepFailed, "{name}"),
                }
                if f.menu == "metric_docker_down" {
                    let bp = s.blueprint.as_ref().unwrap();
                    assert_eq!(
                        bp.contracts.verification.metric_scoring,
                        MetricScoring::Docker
                    );
                }
                // The decide-now item carries the same menu (§26.4 `prep_failed`, `plan_failed`).
                let kind = if f.menu == "plan" {
                    TodoKind::PlanFailed
                } else {
                    TodoKind::PrepFailed
                };
                if let Some(item) = st.todo.decide_now.iter().find(|i| i.kind == kind) {
                    assert_eq!(item.actions, f.actions, "{name}: to-do and menu differ");
                }
            }
        }
    }
}

#[test]
fn every_plan_follows_the_intake_rules_and_its_playbook() {
    for name in scenario_names().unwrap() {
        let (sessions, _) = sessions_and_goals(&name);
        for s in &sessions {
            let Some(plan) = &s.plan else { continue };
            assert!(
                matches!(s.phase, GoalPhase::Planning | GoalPhase::Launching),
                "{name}"
            );
            let bp = s.blueprint.as_ref().expect("a plan follows a blueprint");
            assert!(
                bp.confirmed.is_some(),
                "{name}: plan before the blueprint is confirmed"
            );
            let by_slug = |slug: &str| plan.cards.iter().find(|c| c.slug == slug);
            for c in &plan.cards {
                assert_eq!(
                    c.playbook, bp.playbook,
                    "{name}: {} inherits the playbook",
                    c.slug
                );
                for d in &c.depends_on {
                    let dep = by_slug(d).unwrap_or_else(|| panic!("{name}: {} needs {d}", c.slug));
                    assert!(
                        dep.milestone <= c.milestone,
                        "{name}: {} depends on a later {d}",
                        c.slug
                    );
                }
            }
            // §25.4: once the cards are known the estimate is recomputed, no longer provisional,
            // and the countdown runs only when the limit verdict does not pause it (U20).
            assert!(
                !plan.m1_eta.provisional && !plan.total_eta.provisional,
                "{name}"
            );
            if s.countdown_deadline.is_some() {
                assert!(
                    !plan.limit_safety.pauses_countdown(),
                    "{name}: countdown over a pause"
                );
            }
            let arena: Vec<&PlanCard> = plan.cards.iter().filter(|c| c.arena).collect();
            assert!(arena.len() <= 1, "{name}: one key choice, one arena card");
            if let Some(c) = arena.first() {
                assert!(
                    bp.playbook == PlaybookKind::Prototype && bp.arena.is_some(),
                    "{name}"
                );
                assert_eq!(
                    (c.kind, c.milestone),
                    (CardKind::Build, Milestone::M1),
                    "{name}"
                );
            }
            if plan.violations.is_empty() {
                assert!(
                    plan.cards.iter().any(|c| c.milestone == Milestone::M1),
                    "{name}: no M1"
                );
                // v4 §3.2 3: every build card has an acceptance test card in its milestone.
                for c in plan.cards.iter().filter(|c| c.kind == CardKind::Build) {
                    assert!(
                        plan.cards
                            .iter()
                            .any(|t| t.kind == CardKind::Test && t.milestone == c.milestone),
                        "{name}: {} has no test card",
                        c.slug
                    );
                }
                assert!(s.failure.is_none(), "{name}: a passing plan shows no menu");
            } else {
                assert!(
                    s.failure.as_ref().is_some_and(|f| f.menu == "plan"),
                    "{name}"
                );
                assert_eq!(plan.review_rounds, 3, "{name}: three repair rounds first");
            }
        }
    }
}

fn session_of(mock: &MockEngine) -> &Phase0Session {
    &mock.state().phase0[0]
}

fn steps_of(mock: &MockEngine) -> Vec<(PrepareStep, StepStatus)> {
    session_of(mock)
        .prepare
        .as_ref()
        .map(|p| p.steps.clone())
        .unwrap_or_default()
}

fn act_ok(mock: &mut MockEngine, id: &str, kind: ActionKind, params: ActionParams) -> ActionStatus {
    mock.act(&request(id, kind, None, params)).unwrap().status
}

#[test]
fn s2_progress_ok_runs_six_steps_in_order_then_plans() {
    let mut mock = MockEngine::load("s2_progress_ok").unwrap();
    mock.advance(1.0).unwrap();
    assert_eq!(
        steps_of(&mock),
        [(PrepareStep::Canonical, StepStatus::Running)]
    );
    mock.play_to_end().unwrap();
    let all_ok: Vec<_> = PrepareStep::ALL
        .iter()
        .map(|s| (*s, StepStatus::Ok))
        .collect();
    assert_eq!(
        steps_of(&mock),
        all_ok,
        "an empty folder gets the seed in step 6"
    );
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Planning);
    assert!(session_of(&mock).failure.is_none());
    assert!(mock.requests().is_empty(), "nobody had to do anything");
}

#[test]
fn s2_local_fail_shows_the_menu_and_the_ai_fix_prepares_again() {
    let mut mock = MockEngine::load("s2_local_fail").unwrap();
    mock.play_to_end().unwrap();
    let s = session_of(&mock);
    assert_eq!(s.phase, GoalPhase::PrepFailed);
    assert_eq!(s.failure.as_ref().unwrap().menu, "prepare");
    let p = s.prepare.as_ref().unwrap();
    assert_eq!(
        p.steps.last(),
        Some(&(PrepareStep::Baseline, StepStatus::Failed))
    );
    assert!(
        !p.steps.iter().any(|(st, _)| *st == PrepareStep::SeedCommit),
        "nothing committed"
    );
    assert_eq!(
        p.failed_detail.as_ref().unwrap().key,
        MessageKey::PrepareBaseline
    );
    assert_eq!(mock.state().todo.decide_now[0].kind, TodoKind::PrepFailed);
    let status = act_ok(
        &mut mock,
        "f",
        ActionKind::PrepareFixAuto,
        ActionParams::PrepareFixAuto {},
    );
    assert_eq!(status, ActionStatus::Accepted);
    let s = session_of(&mock);
    assert_eq!(
        s.blueprint.as_ref().unwrap().version,
        2,
        "the AI fix makes a new blueprint"
    );
    assert!(s.failure.is_none());
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Planning);
    assert_eq!(
        steps_of(&mock).last(),
        Some(&(PrepareStep::FolderLand, StepStatus::Skipped)),
        "an existing repository is not touched"
    );
    assert!(mock.state().todo.decide_now.is_empty());
    all_used(&mock);
}

#[test]
fn s2_metric_docker_down_offers_retry_and_local_scoring() {
    let mut mock = MockEngine::load("s2_metric_docker_down").unwrap();
    mock.play_to_end().unwrap();
    assert_eq!(
        mock.state().goals[0].metric_scoring,
        Some(MetricScoring::Docker)
    );
    let s = session_of(&mock);
    assert_eq!(s.failure.as_ref().unwrap().menu, "metric_docker_down");
    assert_eq!(
        s.prepare.as_ref().unwrap().steps.last(),
        Some(&(PrepareStep::Environment, StepStatus::Failed)),
        "the scoring image is built in the environment step"
    );
    let status = act_ok(
        &mut mock,
        "r",
        ActionKind::PrepareRetry,
        ActionParams::PrepareRetry {},
    );
    assert_eq!(status, ActionStatus::Accepted);
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Planning);
    assert!(steps_of(&mock).contains(&(PrepareStep::Environment, StepStatus::Ok)));
    all_used(&mock);
}

#[test]
fn s3_launch_countdown_starts_by_itself_after_twenty_seconds() {
    let mut mock = MockEngine::load("s3_launch_countdown").unwrap();
    mock.advance(10.0).unwrap();
    let s = session_of(&mock);
    assert_eq!(s.phase, GoalPhase::Launching);
    assert_eq!(s.countdown_deadline.map(|d| d - mock.now()), Some(20.0));
    let plan = s.plan.as_ref().unwrap();
    assert_eq!(plan.cards[0].milestone, Milestone::M1, "M1 first");
    mock.advance(19.0).unwrap();
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Launching, "not yet");
    mock.advance(1.0).unwrap();
    let st = mock.state();
    assert_eq!(st.goals[0].phase, GoalPhase::Running);
    assert!(
        st.phase0.is_empty(),
        "the phase 0 session ends when the goal runs"
    );
    assert!(mock.requests().is_empty());
}

#[test]
fn s3_plan_failed_takes_an_edited_card_file() {
    let mut mock = MockEngine::load("s3_plan_failed").unwrap();
    mock.play_to_end().unwrap();
    let s = session_of(&mock);
    let plan = s.plan.as_ref().unwrap();
    assert_eq!((plan.review_rounds, plan.violations.len()), (3, 1));
    assert_eq!(s.failure.as_ref().unwrap().menu, "plan");
    assert_eq!(mock.state().todo.decide_now[0].kind, TodoKind::PlanFailed);
    let cards = ActionParams::LaunchReplaceCards {
        cards_json: "[]".into(),
    };
    assert_eq!(
        act_ok(&mut mock, "e", ActionKind::LaunchReplaceCards, cards),
        ActionStatus::Accepted
    );
    let s = session_of(&mock);
    assert_eq!(s.phase, GoalPhase::Launching);
    assert!(s.plan.as_ref().unwrap().violations.is_empty());
    assert_eq!(s.countdown_deadline.map(|d| d - mock.now()), Some(20.0));
    assert!(mock.state().todo.decide_now.is_empty());
    all_used(&mock);
}

#[test]
fn s3_arena_runs_two_attempts_and_the_person_picks_when_judges_split() {
    let mut mock = MockEngine::load("s3_arena").unwrap();
    mock.play_to_end().unwrap();
    let bp = blueprint_of(&mock);
    assert_eq!(bp.arena.as_ref().unwrap().options.1.text, "MapLibre");
    let plan = session_of(&mock).plan.clone().unwrap();
    assert_eq!(plan.cards.iter().filter(|c| c.arena).count(), 1);
    assert_eq!(
        act_ok(
            &mut mock,
            "go",
            ActionKind::LaunchNow,
            ActionParams::LaunchNow {}
        ),
        ActionStatus::Accepted
    );
    let st = mock.state();
    assert_eq!(st.goals[0].phase, GoalPhase::Running);
    let card = st.cards.iter().find(|c| c.card_id == "C00011").unwrap();
    assert_eq!(card.attempt_mode, Some(AttemptMode::Arena));
    assert!(
        card.arena_peer.is_some(),
        "the B attempt runs beside the A attempt"
    );
    let item = &st.todo.decide_now[0];
    assert_eq!(
        item.kind,
        TodoKind::ArenaResult,
        "split judges: the person decides"
    );
    let pick = item
        .actions
        .iter()
        .find(|a| a.action == Some(ActionKind::ArenaPick))
        .unwrap();
    assert!(pick.needs_confirm && !pick.human_only);
    let params = ActionParams::ArenaPick {
        goal_id: "G1".into(),
        option: 1,
    };
    assert_eq!(
        act_ok(&mut mock, "p", ActionKind::ArenaPick, params),
        ActionStatus::Done
    );
    let st = mock.state();
    assert!(st.todo.decide_now.is_empty());
    assert_eq!(st.todo.fyi[0].kind, TodoKind::ArenaResult);
    all_used(&mock);
}

#[test]
fn a_scenario_with_an_unknown_query_or_a_response_the_reducer_refuses_fails() {
    let mut s: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(orch_mock::scenario_dir().join("engine_offline.json")).unwrap(),
    )
    .unwrap();
    s["offline"] = false.into();
    s["queries"] = serde_json::json!({"no_such_query": {}});
    let err = MockEngine::from_json(&s.to_string()).unwrap_err();
    assert!(
        matches!(&err, ScenarioError::Parse(m) if m.contains("no_such_query")),
        "{err}"
    );

    s["queries"] = serde_json::json!({});
    s["responses"] = serde_json::json!([{
        "match": {"action": "resume"},
        "response": {"request_id": "", "status": "done", "receipt": null, "error": null,
                     "challenge": null, "effects": [], "result": null},
        "events": [{"kind": "card_removed", "card_id": "C00009"}]
    }]);
    let mock = MockEngine::from_json(&s.to_string()).unwrap();
    let err = mock.check_responses().unwrap_err();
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
}

#[test]
fn s0_auto_one_question_answers_once_then_enter_makes_the_blueprint() {
    let mut mock = MockEngine::load("s0_auto_one_question").unwrap();
    mock.play_to_end().unwrap();
    assert_eq!(mock.state().phase0[0].questions.len(), 1);
    let r = mock
        .act(&answer("a", "q1", AnswerChoice::Opt1, None))
        .unwrap();
    assert_eq!(r.status, ActionStatus::Done);
    assert!(mock.state().phase0[0].questions[0].answer.is_some());
    mock.act(&request(
        "d",
        ActionKind::Phase0QuestionsDone,
        None,
        ActionParams::Phase0QuestionsDone {},
    ))
    .unwrap();
    assert_eq!(mock.state().phase0[0].phase, GoalPhase::Blueprint);
    all_used(&mock);
}

#[test]
fn s1_cli_confirms_and_moves_to_preparation() {
    let mut mock = MockEngine::load("s1_cli").unwrap();
    mock.play_to_end().unwrap();
    let bp = blueprint_of(&mock);
    assert_eq!(bp.form, ArtifactForm::Cli);
    let r = mock.act(&confirm_request("c", &bp)).unwrap();
    assert_eq!(r.status, ActionStatus::Accepted);
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Preparing);
    all_used(&mock);
}
