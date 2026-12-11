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
    "home_single_judge",
    "home_stopped",
    "orch_route_skipped_login",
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
/// Home (screen 4), the run-configuration line and w screen, and Live Peek (DESIGN.md §27.13).
mod home_orchestration_peek {
    use super::*;

    // Home (screen 4), Live Peek and the run-configuration line / `w` screen (DESIGN.md §26, §27.13).

    /// The scenarios of the home area; every state they reach is checked by `engine_could_send`.
    const HOME_AREA: &[&str] = &[
        "home_running",
        "home_single_judge",
        "home_metric_isolation_weak",
        "home_stopped",
        "peek_testing",
        "orch_mixed_models",
        "orch_route_skipped_login",
        "orch_model_mismatch",
        "orch_commander_not_yet",
    ];

    fn act_item(
        mock: &mut MockEngine,
        id: &str,
        kind: ActionKind,
        item: Option<&str>,
        params: ActionParams,
    ) -> ActionResponse {
        mock.act(&request(id, kind, item, params)).unwrap()
    }

    fn card_of<'s>(st: &'s Snapshot, card_id: &str) -> &'s CardRow {
        st.cards
            .iter()
            .find(|c| c.card_id == card_id)
            .unwrap_or_else(|| panic!("no card {card_id}"))
    }

    fn role_of<'o>(o: &'o OrchestrationView, name: &str) -> &'o RoleRouteView {
        o.roles
            .iter()
            .find(|r| r.role == name)
            .unwrap_or_else(|| panic!("no role {name}"))
    }

    fn todo_kinds(items: &[TodoItem]) -> Vec<TodoKind> {
        items.iter().map(|i| i.kind).collect()
    }

    /// Whether `part` keeps the order of `whole` (active routes follow routes.toml, §27.3).
    fn in_order(part: &[String], whole: &[String]) -> bool {
        let mut rest = whole.iter();
        part.iter().all(|p| rest.any(|w| w == p))
    }

    /// The home's to-do columns as the screen numbers them (§26.4): decide-now by level (high
    /// first) then oldest first, fyi newest first, the numbers running on from one column into
    /// the next. The reducer appends new items, so the screen orders each column itself.
    fn numbered_board(board: &TodoBoard) -> Vec<(usize, String)> {
        let rank = |l: Level| match l {
            Level::High => 0,
            Level::Warn => 1,
            _ => 2,
        };
        let mut now: Vec<&TodoItem> = board.decide_now.iter().collect();
        now.sort_by(|a, b| {
            rank(a.level)
                .cmp(&rank(b.level))
                .then(a.created_at.total_cmp(&b.created_at))
        });
        let mut fyi: Vec<&TodoItem> = board.fyi.iter().collect();
        fyi.sort_by(|a, b| b.created_at.total_cmp(&a.created_at));
        now.into_iter()
            .chain(fyi)
            .enumerate()
            .map(|(i, item)| (i + 1, item.item_id.clone()))
            .collect()
    }

    /// The states a screen settles on: the start, then the state after the last event sent at each
    /// moment (the engine sends one change as several events at the same time).
    fn settled_states(mock: &MockEngine) -> Vec<Snapshot> {
        let sent = mock.sent();
        let mut st = mock.scenario_start();
        let mut out = vec![st.clone()];
        for (i, e) in sent.iter().enumerate() {
            st = reduce(&st, e).unwrap();
            if sent.get(i + 1).is_none_or(|next| next.at != e.at) {
                out.push(st.clone());
            }
        }
        out
    }

    /// Every settled state of a scenario, labelled: those of its script, then the state after each
    /// scripted response's events, in file order from the end of the script (as `check_responses`
    /// plays them).
    fn settled_states_of(name: &str) -> Vec<(String, Snapshot)> {
        let mut mock = MockEngine::load(name).unwrap();
        mock.play_to_end().unwrap();
        let t0 = mock.scenario_start().at;
        let mut out: Vec<(String, Snapshot)> = settled_states(&mock)
            .into_iter()
            .map(|s| (format!("{name} at {}s", s.at - t0), s))
            .collect();
        let text = std::fs::read_to_string(orch_mock::scenario_dir().join(format!("{name}.json")))
            .unwrap();
        let raw: serde_json::Value = serde_json::from_str(&text).unwrap();
        let mut st = mock.state().clone();
        for (i, r) in raw["responses"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            for body in r["events"].as_array().cloned().unwrap_or_default() {
                let e = UxEvent {
                    run_id: st.run_id.clone(),
                    seq: st.seq + 1,
                    at: st.at,
                    body: serde_json::from_value(body).unwrap(),
                };
                st = reduce(&st, &e).unwrap();
            }
            out.push((format!("{name} after response {i}"), st.clone()));
        }
        out
    }

    /// The role whose routes run a card of this kind (§27.3 `RoleRouteView.role`).
    fn role_name(kind: CardKind) -> &'static str {
        match kind {
            CardKind::Build => "build",
            CardKind::Test => "test",
            CardKind::Plan => "plan",
            CardKind::Chore => "chore",
            other => panic!("no role for {other:?}"),
        }
    }

    /// A state a real engine could send (review rules D2 and D3): what the counters, goal and
    /// milestone rows, role rows and workers say agrees with the cards and the to-do board; every
    /// goal, card, attempt, place and to-do target named exists; each goal's cards follow §3.2; and
    /// each stop or pause has its resume item, of which only the full stop's is human-only.
    #[track_caller]
    fn engine_could_send(at: &str, st: &Snapshot) {
        use CardState as S;
        use std::collections::BTreeMap;
        let n =
            |cards: &[&CardRow], s: CardState| cards.iter().filter(|c| c.state == s).count() as i64;
        let all: Vec<&CardRow> = st.cards.iter().collect();
        let running: Vec<&CardRow> = st.cards.iter().filter(|c| c.state == S::Running).collect();
        let o = &st.orchestration;

        let c = &st.counters;
        assert_eq!(
            (
                c.running,
                c.judging,
                c.held,
                c.merged_today,
                c.merge_queue,
                c.waiting_human
            ),
            (
                n(&all, S::Running),
                n(&all, S::Judging),
                n(&all, S::Held),
                n(&all, S::Merged),
                n(&all, S::Queued) + n(&all, S::Merging),
                st.todo.decide_now.len() as i64
            ),
            "{at}: counters (running, judging, held, merged_today, merge_queue, waiting_human)"
        );

        for card in &st.cards {
            let id = &card.card_id;
            let goal = st
                .goals
                .iter()
                .find(|g| g.goal_id == card.goal_id)
                .unwrap_or_else(|| panic!("{at}: {id} of a missing goal"));
            assert_eq!(card.playbook, goal.playbook, "{at}: {id} playbook");
            assert_eq!(
                card.hold.is_some(),
                card.state == S::Held,
                "{at}: {id} hold"
            );
            let live = card.attempt_id.is_some();
            match card.state {
                S::Running => {
                    assert!(
                        live && card.route.is_some() && card.elapsed_s.is_some(),
                        "{at}: running {id} without its attempt, route or time"
                    );
                    let m = card.model.as_ref().unwrap();
                    // The served model comes with the attempt's result (§26.12 trust marks).
                    assert_ne!(
                        m.confidence,
                        ModelConfidence::ServedConfirmed,
                        "{at}: running {id} confirmed before its result"
                    );
                    let r = role_of(o, role_name(card.kind));
                    let i = r
                        .active
                        .iter()
                        .position(|x| Some(x) == card.route.as_ref())
                        .unwrap_or_else(|| {
                            panic!("{at}: {id} runs on a route its role does not pick")
                        });
                    assert_eq!(
                        (r.models[i].vendor.as_str(), r.models[i].requested.as_ref()),
                        (m.vendor.as_str(), m.requested.as_ref()),
                        "{at}: {id} model against its route"
                    );
                }
                S::Waiting | S::Ready | S::Merged | S::Pinned | S::Held | S::Stopped => assert!(
                    !live
                        && card.activity.is_none()
                        && card.route.is_none()
                        && card.model.is_none(),
                    "{at}: {id} is {:?} but has an attempt",
                    card.state
                ),
                _ => {}
            }
            if let Some(a) = &card.activity {
                // §26.2: paths and commands are worker text drawn as plain text; model text never
                // reaches the feed; engine stages carry no worker text.
                assert!(live && a.at <= st.at, "{at}: {id} feed line");
                if let Some(obj) = &a.object {
                    assert!(
                        obj.tainted && obj.origin == TextOrigin::Worker,
                        "{at}: {id}"
                    );
                }
                if a.verb == ActivityVerb::Thinking {
                    assert!(a.object.is_none(), "{at}: {id}");
                }
                assert!(
                    a.stage.as_ref().is_none_or(|s| s.text_args.is_empty()),
                    "{at}: {id} stage"
                );
                // Evidence steps run inside the check stage; the premise-review line belongs to a
                // premise-review attempt (§26.2).
                if a.verb == ActivityVerb::Proving {
                    assert_eq!(
                        card.state,
                        S::Checking,
                        "{at}: {id} proving outside checking"
                    );
                }
                if a.verb == ActivityVerb::PremiseReview {
                    assert_eq!(
                        card.attempt_mode,
                        Some(AttemptMode::PremiseReview),
                        "{at}: {id} premise-review line of another attempt mode"
                    );
                }
            }
            if let Some(p) = &card.place {
                assert!(st.places.iter().any(|x| &x.place == p), "{at}: {id} place");
            }
        }

        // The run-configuration line (§26.12): workers per model are the running cards, the verify
        // role counts the cards being judged and the others the running cards on their routes.
        let mut want: BTreeMap<(String, String), i64> = BTreeMap::new();
        for card in &running {
            let m = card.model.as_ref().unwrap();
            *want
                .entry((m.requested.clone().unwrap_or_default(), m.vendor.clone()))
                .or_default() += 1;
        }
        let got: BTreeMap<(String, String), i64> = o
            .workers_by_model
            .iter()
            .map(|w| ((w.label.clone(), w.vendor.clone()), w.running))
            .collect();
        assert_eq!(got.len(), o.workers_by_model.len(), "{at}: a model twice");
        assert_eq!(got, want, "{at}: workers per model");
        assert_eq!(o.run_mode, st.modes.run_mode, "{at}");
        for r in &o.roles {
            assert_eq!(r.models.len(), r.active.len(), "{at}: {}", r.role);
            assert!(in_order(&r.active, &r.order), "{at}: {}", r.role);
            let mut seen: Vec<&String> = r
                .active
                .iter()
                .chain(r.skipped.iter().map(|s| &s.offering_id))
                .collect();
            let mut order: Vec<&String> = r.order.iter().collect();
            seen.sort();
            order.sort();
            assert_eq!(seen, order, "{at}: {} routes are active or skipped", r.role);
            let want = if r.role == "verify" {
                n(&all, S::Judging)
            } else {
                running
                    .iter()
                    .filter(|c| c.route.as_ref().is_some_and(|x| r.order.contains(x)))
                    .count() as i64
            };
            assert_eq!(r.running_attempts, want, "{at}: {} running", r.role);
            // Every vendor the line can pick has a limit row (§26.1, §27.3).
            for m in &r.models {
                assert!(
                    st.limits.iter().any(|l| l.vendor == m.vendor),
                    "{at}: no limit row for {}",
                    m.vendor
                );
            }
        }
        // The judge badge is the best the routes allow (§23.1 table).
        if let (Some(v), Some(b)) = (
            o.roles.iter().find(|r| r.role == "verify"),
            o.roles.iter().find(|r| r.role == "build"),
        ) {
            let pairs = || {
                v.models
                    .iter()
                    .flat_map(|x| b.models.iter().map(move |y| (x, y)))
            };
            let best = if pairs().any(|(x, y)| x.vendor != y.vendor) {
                JudgeDiversity::CrossVendor
            } else if pairs().any(|(x, y)| x.requested != y.requested) {
                JudgeDiversity::SameVendorDiffModel
            } else {
                JudgeDiversity::SingleModel
            };
            assert_eq!(st.modes.judge_diversity, best, "{at}: judge badge");
        }

        for g in &st.goals {
            let gid = &g.goal_id;
            let cards: Vec<&CardRow> = st.cards.iter().filter(|c| &c.goal_id == gid).collect();
            assert_eq!(
                (g.cards_total, g.cards_merged),
                (cards.len() as i64, n(&cards, S::Merged)),
                "{at}: {gid} cards"
            );
            let mut ms: Vec<Milestone> = cards.iter().filter_map(|c| c.milestone).collect();
            ms.sort();
            ms.dedup();
            let rows: Vec<Milestone> = g.milestones.iter().map(|r| r.milestone).collect();
            assert_eq!(rows, ms, "{at}: {gid} milestone rows");
            for row in &g.milestones {
                let of: Vec<&CardRow> = cards
                    .iter()
                    .copied()
                    .filter(|c| c.milestone == Some(row.milestone))
                    .collect();
                assert_eq!(
                    (row.total, row.merged, row.running, row.held),
                    (
                        of.len() as i64,
                        n(&of, S::Merged),
                        n(&of, S::Running),
                        n(&of, S::Held)
                    ),
                    "{at}: {gid} {:?} row",
                    row.milestone
                );
            }
            if g.preview_ready {
                assert!(
                    cards
                        .iter()
                        .filter(|c| c.milestone == Some(Milestone::M1))
                        .all(|c| c.state == S::Merged),
                    "{at}: {gid} preview before M1 merged"
                );
            }
            assert_eq!(
                st.phase0.iter().any(|p| &p.goal_id == gid),
                is_phase0(g.phase),
                "{at}: {gid} phase-0 session"
            );
            if cards.is_empty() {
                continue;
            }
            // §3.2 3 and 4: every build card has an acceptance test card in its milestone, and one
            // end-to-end test card (M3) covers the goal. v4 `deps_ready`: a build card starts only
            // once that test card is pinned; the test card merges with the last of its builds.
            let tests = |m: Option<Milestone>| {
                cards
                    .iter()
                    .copied()
                    .filter(move |t| t.kind == CardKind::Test && t.milestone == m)
            };
            assert!(
                tests(Some(Milestone::M3)).count() > 0,
                "{at}: {gid} has no end-to-end test card"
            );
            for b in cards.iter().filter(|c| c.kind == CardKind::Build) {
                assert!(
                    tests(b.milestone).count() > 0,
                    "{at}: {} has no test card",
                    b.card_id
                );
                if !matches!(b.state, S::Waiting | S::Stopped | S::Cancelled) {
                    assert!(
                        tests(b.milestone).any(|t| matches!(t.state, S::Pinned | S::Merged)),
                        "{at}: {} started before its acceptance test was pinned",
                        b.card_id
                    );
                }
            }
            for t in cards
                .iter()
                .filter(|c| c.kind == CardKind::Test && c.state == S::Merged)
            {
                assert!(
                    cards
                        .iter()
                        .filter(|b| b.kind == CardKind::Build && b.milestone == t.milestone)
                        .all(|b| b.state == S::Merged),
                    "{at}: {} merged before its builds",
                    t.card_id
                );
            }
        }
        // With one goal running, the line's share is that goal's (§27.3 VerifyShare).
        let open: Vec<&GoalRow> = st
            .goals
            .iter()
            .filter(|g| g.phase == GoalPhase::Running)
            .collect();
        if let [g] = open.as_slice() {
            assert_eq!(g.verify_share, o.verify_share, "{at}: verify share");
        }

        // To-do items: in their column, about things that exist.
        for (col, urgency) in [
            (&st.todo.decide_now, Urgency::DecideNow),
            (&st.todo.fyi, Urgency::Fyi),
        ] {
            for item in col {
                assert_eq!(item.urgency, urgency, "{at}: {}", item.item_id);
            }
        }
        for item in st.todo.decide_now.iter().chain(&st.todo.fyi) {
            let id = &item.item_id;
            if let Some(t) = &item.target {
                use orch_contract::ids::Kind;
                match t.kind {
                    Kind::Card => {
                        card_of(st, &t.id);
                    }
                    Kind::Goal => assert!(st.goals.iter().any(|g| g.goal_id == t.id), "{at}: {id}"),
                    Kind::Repo => assert!(st.goals.iter().any(|g| g.repo_id == t.id), "{at}: {id}"),
                    Kind::PackageRequest => {
                        let p = item.package.as_ref().unwrap();
                        let card = card_of(st, &p.card_id);
                        assert_eq!(
                            (
                                p.request_id.as_str(),
                                card.state,
                                card.attempt_id.as_deref(),
                                card.goal_id.as_str()
                            ),
                            (
                                t.id.as_str(),
                                S::WaitingEnv,
                                Some(p.attempt_id.as_str()),
                                p.goal_id.as_str()
                            ),
                            "{at}: {id}"
                        );
                    }
                    Kind::Briefing => assert!(st.unread_briefings >= 1, "{at}: {id}"),
                    _ => {}
                }
            }
            if item.kind == TodoKind::Unhold {
                let card = card_of(st, &item.target.as_ref().unwrap().id);
                assert!(card.state == S::Held, "{at}: {id} on a card not held");
            }
        }

        // Stops (D2, §26.4, §26.6, §27.5): a full stop pauses the engine for the person and ends
        // every worker; each stop or pause has its resume item; only the full stop's is human-only.
        let e = &st.engine;
        let full = e.stops.iter().any(|s| s.scope == "all");
        let human_pause =
            e.state == EngineState::Paused && e.paused_reason.as_deref() == Some("human");
        if full {
            assert!(human_pause && running.is_empty(), "{at}: full stop");
        }
        if e.state == EngineState::Running {
            assert!(e.paused_reason.is_none(), "{at}");
        }
        let items = |k: TodoKind| st.todo.decide_now.iter().filter(move |i| i.kind == k);
        assert_eq!(
            items(TodoKind::ResumeAll).count(),
            usize::from(full),
            "{at}"
        );
        assert_eq!(
            items(TodoKind::ResumePause).count(),
            usize::from(human_pause && !full),
            "{at}"
        );
        let mut stopped: Vec<&str> = e
            .stops
            .iter()
            .filter(|s| s.scope == "card")
            .flat_map(|s| s.targets.iter().map(String::as_str))
            .collect();
        let mut scoped: Vec<&str> = items(TodoKind::ResumeScope)
            .map(|i| i.target.as_ref().unwrap().id.as_str())
            .collect();
        stopped.sort_unstable();
        scoped.sort_unstable();
        assert_eq!(stopped, scoped, "{at}: one resume_scope item per card stop");
        for id in stopped {
            assert_eq!(card_of(st, id).state, S::Stopped, "{at}: {id}");
        }
        for k in [
            TodoKind::ResumeAll,
            TodoKind::ResumePause,
            TodoKind::ResumeScope,
        ] {
            for item in items(k) {
                let a = &item.actions[0];
                let human = k == TodoKind::ResumeAll;
                assert_eq!(
                    (a.action, a.human_only, a.needs_confirm),
                    (Some(ActionKind::Resume), human, human),
                    "{at}: {}",
                    item.item_id
                );
            }
        }
    }

    #[test]
    fn home_area_states_are_ones_an_engine_could_send() {
        for name in HOME_AREA {
            let states = settled_states_of(name);
            assert!(states.len() >= 2, "{name}: nothing happens");
            for (at, st) in &states {
                engine_could_send(at, st);
            }
        }
    }

    /// Keys the home keeps for itself; an item's `ActionSpec.key` never uses one (§26.11).
    const HOME_KEYS: &[&str] = &["s", "p", "g", "m", "w", "e", "o", "b", "u", "q"];

    #[test]
    fn home_running_feeds_each_card_and_the_counters_follow_the_cards() {
        use std::collections::BTreeMap;
        let mut mock = MockEngine::load("home_running").unwrap();
        let start = mock.snapshot().unwrap();
        // §26.1 badges: foreground, cross-vendor judging, review-important, no stop; both limits
        // were seen minutes ago, so they are exact.
        let m = &start.modes;
        assert_eq!(
            (m.run_mode, m.judge_diversity, m.approval_default),
            (
                RunMode::Foreground,
                JudgeDiversity::CrossVendor,
                ApprovalMode::ReviewImportant
            )
        );
        assert_eq!(start.engine.state, EngineState::Running);
        assert!(start.engine.stops.is_empty(), "no stop badge");
        let knowledge: Vec<_> = start.limits.iter().map(|r| r.knowledge).collect();
        assert_eq!(knowledge, [QuotaKnowledge::Exact, QuotaKnowledge::Exact]);
        assert_eq!(start.goals[0].playbook, PlaybookKind::Prototype);
        // A running card row shows its route and the model's short name (§26, U24).
        let running: Vec<&CardRow> = start
            .cards
            .iter()
            .filter(|c| c.state == CardState::Running)
            .collect();
        assert_eq!(running.len(), 4);
        assert!(
            running
                .iter()
                .all(|c| c.model.is_some() && c.route.is_some())
        );
        // The §26 mock-up's engine feed lines (§26.2, U51, U54): a card being checked shows its
        // evidence progress, and a lineage that failed twice at the same gate runs its third attempt
        // as a premise review. Both are engine stages with no worker text; the stage keys are
        // stand-ins (D1), so only their presence is checked.
        let feed = |id: &str| {
            let c = card_of(&start, id);
            let a = c.activity.as_ref().unwrap();
            assert!(a.stage.is_some() && a.object.is_none(), "{id} stage");
            (c.state, a.verb, c.attempt_mode)
        };
        assert_eq!(
            feed("C00021"),
            (
                CardState::Checking,
                ActivityVerb::Proving,
                Some(AttemptMode::Normal)
            )
        );
        assert_eq!(
            feed("C00022"),
            (
                CardState::Running,
                ActivityVerb::PremiseReview,
                Some(AttemptMode::PremiseReview)
            )
        );

        mock.play_to_end().unwrap();
        // At most two feed updates a second per card (§26.2).
        let mut last: BTreeMap<String, f64> = BTreeMap::new();
        let mut c12 = Vec::new();
        for e in mock.sent() {
            if let UxEventBody::Activity { card_id, line, .. } = &e.body {
                if let Some(prev) = last.insert(card_id.clone(), e.at) {
                    assert!(e.at - prev >= 0.5, "{card_id}: {} after {prev}", e.at);
                }
                if card_id == "C00012" {
                    c12.push(line.verb);
                }
            }
        }
        assert_eq!(c12, [ActivityVerb::Editing, ActivityVerb::Testing]);
        // The tested card went to judging, then merged; the rows followed (checked at every state by
        // `home_area_states_are_ones_an_engine_could_send`).
        let judged = settled_states(&mock)
            .into_iter()
            .any(|st| card_of(&st, "C00012").state == CardState::Judging);
        assert!(judged, "C00012 never judged");
        assert!(mock.sent().iter().any(
            |e| matches!(&e.body, UxEventBody::Merged { card_id, .. } if card_id == "C00012")
        ));
        let end = mock.state();
        let c = card_of(end, "C00012");
        assert_eq!(c.state, CardState::Merged);
        assert!(c.activity.is_none() && c.model.is_none());
        assert_eq!(
            (end.counters.merged_today, end.goals[0].cards_merged),
            (2, 2)
        );
    }

    #[test]
    fn home_running_board_splits_and_numbers_both_columns() {
        let st = MockEngine::load("home_running").unwrap().state().clone();
        let numbered = numbered_board(&st.todo);
        let want = [
            "unhold:C00019",
            "unhold:C00014",
            "package_request:D3",
            "briefing_unread:B7",
            "cli_followed:claude",
        ];
        assert_eq!(
            numbered,
            want.iter()
                .enumerate()
                .map(|(i, id)| (i + 1, (*id).to_owned()))
                .collect::<Vec<_>>()
        );
        // The engine's order is not the screen's.
        let engine: Vec<&str> = st
            .todo
            .decide_now
            .iter()
            .chain(&st.todo.fyi)
            .map(|i| i.item_id.as_str())
            .collect();
        assert_ne!(engine, want);
        for item in st.todo.decide_now.iter().chain(&st.todo.fyi) {
            assert_eq!(item.actions[0].key, "enter", "{}", item.item_id);
            for a in &item.actions {
                assert!(!HOME_KEYS.contains(&a.key.as_str()), "{}", item.item_id);
            }
        }
        // A held card's item opens the three-tab diagnosis; the human-only unhold is inside it.
        for item in st
            .todo
            .decide_now
            .iter()
            .filter(|i| i.kind == TodoKind::Unhold)
        {
            let enter = &item.actions[0];
            assert_eq!(
                (enter.query.as_deref(), enter.action),
                (Some("diagnosis"), None)
            );
        }
        // The package request (§26.4): Enter approves and x rejects, with no modal.
        let pkg = st
            .todo
            .decide_now
            .iter()
            .find(|i| i.kind == TodoKind::PackageRequest)
            .unwrap();
        let decisions: Vec<(&str, Option<ActionKind>, &str, bool)> = pkg
            .actions
            .iter()
            .map(|a| {
                (
                    a.key.as_str(),
                    a.action,
                    a.params[0].choices[0].value.as_str(),
                    a.needs_confirm,
                )
            })
            .collect();
        assert_eq!(
            decisions,
            [
                ("enter", Some(ActionKind::PackageDecide), "approve", false),
                ("x", Some(ActionKind::PackageDecide), "reject", false)
            ]
        );
        let brief = st
            .todo
            .fyi
            .iter()
            .find(|i| i.kind == TodoKind::BriefingUnread)
            .unwrap();
        assert_eq!(brief.actions[0].query.as_deref(), Some("briefing"));
    }

    #[test]
    fn home_single_judge_shows_the_red_badge_refuses_unattended_and_turns_cross_with_a_second_cli()
    {
        let mut mock = MockEngine::load("home_single_judge").unwrap();
        let st = mock.state().clone();
        assert_eq!(st.modes.judge_diversity, JudgeDiversity::SingleModel);
        // One model only: every route of every role runs it.
        let mut models: Vec<(&str, Option<&str>)> = st
            .orchestration
            .roles
            .iter()
            .flat_map(|r| &r.models)
            .map(|m| (m.vendor.as_str(), m.requested.as_deref()))
            .collect();
        models.dedup();
        assert_eq!(models, [("anthropic", Some("model-a"))]);
        // §34 answer 2: foreground and the goal's branch only.
        assert_eq!(st.modes.run_mode, RunMode::Foreground);
        assert!(
            st.goals
                .iter()
                .all(|g| g.landing_target == LandingTarget::Branch)
        );
        let item = &st.todo.decide_now[0];
        assert_eq!(item.kind, TodoKind::NoCrossVerifier);
        let enter = &item.actions[0];
        assert_eq!(
            (enter.key.as_str(), enter.action),
            ("enter", Some(ActionKind::CredConnect))
        );
        assert!(!enter.human_only);
        let choices: Vec<&str> = enter.params[0]
            .choices
            .iter()
            .map(|c| c.value.as_str())
            .collect();
        assert!(choices.contains(&"agy"));

        // A policy refusal (v4 ErrorCode refused), answered by the engine, not the Mock's default.
        let unattended = ActionParams::SettingsSet {
            key: SettingKey::RunMode,
            value: Scalar::Str("unattended".into()),
        };
        let open = mock.unused_responses().len();
        let r = act_item(&mut mock, "u", ActionKind::SettingsSet, None, unattended);
        assert_eq!(mock.unused_responses().len(), open - 1, "scripted refusal");
        assert_eq!(r.status, ActionStatus::Rejected);
        assert_eq!(r.error.unwrap().code, "refused");
        assert_eq!(mock.state(), &st);

        // Enter: the TUI runs the login command in safe_suspend; nothing changes before the recheck.
        let agy = || "agy".to_owned();
        let r = act_item(
            &mut mock,
            "c",
            ActionKind::CredConnect,
            Some(&item.item_id),
            ActionParams::CredConnect { harness: agy() },
        );
        assert_eq!(r.status, ActionStatus::Done);
        assert!(
            matches!(&r.result, Some(ActionResult::SuspendCommand { argv, .. }) if argv[0] == "agy")
        );
        assert_eq!(mock.state(), &st);
        let r = act_item(
            &mut mock,
            "k",
            ActionKind::CliRecheck,
            None,
            ActionParams::CliRecheck { harness: agy() },
        );
        let Some(ActionResult::CliDetect { detect }) = r.result else {
            panic!("{r:?}")
        };
        assert_eq!(detect.login, LoginState::Ok);
        // The next verdicts are cross-vendor: the badge turns green and the item goes; the new
        // account shows with unknown usage.
        let st = mock.state();
        assert_eq!(st.modes.judge_diversity, JudgeDiversity::CrossVendor);
        let o = &st.orchestration;
        assert_ne!(
            role_of(o, "verify").models[0].vendor,
            role_of(o, "build").models[0].vendor
        );
        assert!(st.todo.decide_now.is_empty());
        let agy_row = st.limits.iter().find(|l| l.account == "acct-agy").unwrap();
        assert_eq!(agy_row.knowledge, QuotaKnowledge::Unknown);
        all_used(&mock);
    }

    #[test]
    fn home_metric_isolation_weak_badges_only_the_locally_scored_goal() {
        let badged = |st: &Snapshot| -> Vec<(String, bool)> {
            st.goals
                .iter()
                .map(|g| {
                    (
                        g.goal_id.clone(),
                        g.metric_scoring == Some(MetricScoring::Local),
                    )
                })
                .collect()
        };
        let want = [
            ("G1".to_owned(), true),
            ("G2".to_owned(), false),
            ("G3".to_owned(), false),
        ];
        let states = states_of("home_metric_isolation_weak");
        for st in &states {
            assert_eq!(badged(st), want);
            // Only goals with a metric check (the ML pipelines here) have a scoring at all.
            for g in &st.goals {
                assert_eq!(
                    g.metric_scoring.is_some(),
                    g.form == Some(ArtifactForm::MlPipeline),
                    "{}",
                    g.goal_id
                );
            }
            // On screen 3 the goal row's scoring is the confirmed blueprint's choice.
            for s in &st.phase0 {
                let g = st.goals.iter().find(|g| g.goal_id == s.goal_id).unwrap();
                let bp = s.blueprint.as_ref().unwrap();
                assert!(bp.confirmed.is_some());
                assert_eq!(
                    g.metric_scoring,
                    Some(bp.contracts.verification.metric_scoring)
                );
            }
        }
        let launching = &states[0];
        assert_eq!(launching.goals[1].phase, GoalPhase::Launching);
        assert_eq!(launching.phase0.len(), 1);
        let st = states.last().unwrap();
        let g2 = &st.goals[1];
        assert_eq!(
            (g2.phase, g2.metric_scoring, g2.playbook),
            (
                GoalPhase::Running,
                Some(MetricScoring::Docker),
                PlaybookKind::Hillclimb
            ),
            "competition Docker scoring: no badge once it runs"
        );
        assert!(st.phase0.is_empty(), "the launch ended screen 3");
        assert_eq!(g2.cards_total, 6);
        // Checks always run locally, so there is no isolation mode to badge (§26.1). The snapshot
        // has no such field, so no scenario data can say otherwise; nothing to assert here.
    }

    #[test]
    fn home_stopped_bang_stops_everything_and_only_the_person_lifts_a_stop() {
        let mut mock = MockEngine::load("home_stopped").unwrap();
        let full = |st: &Snapshot| st.engine.stops.iter().any(|s| s.scope == "all");
        let enter = |st: &Snapshot, kind: TodoKind| -> (bool, bool) {
            let item = st.todo.decide_now.iter().find(|i| i.kind == kind).unwrap();
            let a = &item.actions[0];
            assert_eq!(a.action, Some(ActionKind::Resume));
            (a.human_only, a.needs_confirm)
        };
        let st = mock.state().clone();
        assert!(!full(&st));
        assert_eq!(todo_kinds(&st.todo.decide_now), [TodoKind::ResumeScope]);
        // Lifting a card stop is an ordinary Enter (§27.5: only the full stop is human-only).
        assert_eq!(enter(&st, TodoKind::ResumeScope), (false, false));

        // `!`: stop{scope=all} at once, with no item and no modal (§26.11, §31 I3).
        let all = || ActionParams::Stop {
            scope: "all".into(),
            target: None,
        };
        let r = act_item(&mut mock, "bang", ActionKind::Stop, None, all());
        assert_eq!((r.status, r.challenge), (ActionStatus::Done, None));
        let st = mock.state().clone();
        // D2: the engine pauses for the person, with an `all` stop beside the card stop.
        assert!(full(&st), "the red full-stop badge");
        assert_eq!(
            (st.engine.state, st.engine.paused_reason.as_deref()),
            (EngineState::Paused, Some("human"))
        );
        assert!(
            st.cards.iter().all(|c| c.attempt_id.is_none()),
            "every worker ended"
        );
        assert!(st.orchestration.workers_by_model.is_empty());
        assert_eq!(
            todo_kinds(&st.todo.decide_now),
            [TodoKind::ResumeScope, TodoKind::ResumeAll],
            "one item per stop"
        );
        assert_eq!(enter(&st, TodoKind::ResumeAll), (true, true));

        // Enter on the full stop: the human-only modal first, nothing before confirm.
        let resume = || ActionParams::Resume {
            scope: "all".into(),
            target: None,
        };
        let r = act_item(
            &mut mock,
            "r",
            ActionKind::Resume,
            Some("resume_all:all"),
            resume(),
        );
        assert_eq!(r.status, ActionStatus::NeedsConfirm);
        let ch = r.challenge.unwrap();
        assert!(ch.human_only && ch.op == ActionKind::Resume);
        assert_eq!(mock.state(), &st);
        let confirm = ActionParams::Confirm {
            challenge_id: ch.challenge_id,
        };
        let r = act_item(&mut mock, "c", ActionKind::Confirm, None, confirm);
        assert_eq!(r.status, ActionStatus::Done);
        // Lifting the full stop keeps the card stop (v4 rule).
        let st = mock.state().clone();
        assert_eq!(st.engine.state, EngineState::Running);
        let stops: Vec<(&str, &[String])> = st
            .engine
            .stops
            .iter()
            .map(|s| (s.scope.as_str(), s.targets.as_slice()))
            .collect();
        assert_eq!(stops, [("card", &["C00024".to_owned()][..])]);
        assert_eq!(card_of(&st, "C00024").state, CardState::Stopped);
        for id in ["C00021", "C00022"] {
            assert_eq!(card_of(&st, id).state, CardState::Waiting, "{id}");
        }
        assert_eq!(todo_kinds(&st.todo.decide_now), [TodoKind::ResumeScope]);

        // `p` pauses the queue; lifting a pause needs no confirm at all (v4 §11.2).
        let pause = ActionParams::Pause {
            scope: "all".into(),
            target: None,
        };
        let r = act_item(&mut mock, "p", ActionKind::Pause, None, pause);
        assert_eq!(r.status, ActionStatus::Done);
        let st = mock.state().clone();
        assert_eq!(
            (st.engine.state, st.engine.paused_reason.as_deref()),
            (EngineState::Paused, Some("human"))
        );
        assert!(!full(&st), "a pause is not a stop");
        assert_eq!(enter(&st, TodoKind::ResumePause), (false, false));
        let r = act_item(
            &mut mock,
            "p2",
            ActionKind::Resume,
            Some("resume_pause:all"),
            resume(),
        );
        assert_eq!((r.status, r.challenge), (ActionStatus::Done, None));
        let st = mock.state().clone();
        assert_eq!(st.engine.state, EngineState::Running);
        assert_eq!(st.engine.stops.len(), 1);
        assert_eq!(todo_kinds(&st.todo.decide_now), [TodoKind::ResumeScope]);

        // Enter on the card stop: resume{scope=card, target} at once, no challenge.
        let r = act_item(
            &mut mock,
            "s",
            ActionKind::Resume,
            Some("resume_scope:C00024"),
            ActionParams::Resume {
                scope: "card".into(),
                target: Some("C00024".into()),
            },
        );
        assert_eq!((r.status, r.challenge), (ActionStatus::Done, None));
        let st = mock.state();
        assert!(st.engine.stops.is_empty());
        assert_eq!(card_of(st, "C00024").state, CardState::Waiting);
        assert!(st.todo.decide_now.is_empty());
        all_used(&mock);
    }

    #[test]
    fn peek_testing_shows_the_attempt_timeline_and_a_raw_log_page() {
        let mut mock = MockEngine::load("peek_testing").unwrap();
        let start = mock.scenario_start();
        let started_at = start.at - card_of(&start, "C00012").elapsed_s.unwrap() as f64;
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        let card = card_of(&st, "C00012");
        let attempt = card.attempt_id.clone().unwrap();
        let args = serde_json::json!({"attempt_id": attempt, "since_index": 0});
        let peek: PeekView = serde_json::from_value(mock.query("peek", &args).unwrap()).unwrap();
        assert_eq!(
            (peek.attempt_id.as_str(), peek.card_id.as_str()),
            (attempt.as_str(), "C00012")
        );
        // The head: CLI version, model with its trust mark and effort, as on the card row (§26.12).
        assert_eq!(peek.model, card.model);
        let model = peek.model.as_ref().unwrap();
        assert!(model.cli_version.is_some() && model.effort.is_some());
        // The timeline: at most 200 entries, in order, `next_index` right after the last, nothing
        // before the attempt started.
        assert!(!peek.entries.is_empty() && peek.entries.len() <= 200);
        for w in peek.entries.windows(2) {
            assert_eq!(w[0].index + 1, w[1].index);
            assert!(w[0].at <= w[1].at);
        }
        assert!(peek.entries[0].at >= started_at);
        let last = peek.entries.last().unwrap();
        assert_eq!(peek.next_index, last.index + 1);
        // Summaries are worker or model text, drawn as plain text and used for nothing.
        for e in &peek.entries {
            assert!(e.summary.tainted && e.summary.origin != TextOrigin::Engine);
        }
        // The last entry is the failing test run that the card's feed line shows, and a timeline
        // from index 0 holds every tool call the feed line counts.
        let feed = card.activity.as_ref().unwrap();
        assert_eq!(feed.verb, ActivityVerb::Testing);
        assert_eq!((last.at, last.is_error), (feed.at, true));
        assert!(
            last.summary
                .text
                .starts_with(&feed.object.as_ref().unwrap().text)
        );
        assert_eq!(peek.entries.iter().filter(|e| e.is_error).count(), 1);
        assert_eq!(peek.entries[0].index, 0);
        let tool_uses = peek.entries.iter().filter(|e| e.kind == "tool_use").count();
        assert_eq!(tool_uses as i64, feed.tool_calls);

        // `r`: a page of the cleaned raw log of the same attempt, as lines, never a path.
        let args = serde_json::json!({"attempt_id": attempt, "page": 2});
        let page: RawLogPage =
            serde_json::from_value(mock.query("raw_log", &args).unwrap()).unwrap();
        assert_eq!(page.attempt_id, attempt);
        assert_eq!(page.pages, peek.raw_pages);
        assert!((0..page.pages).contains(&page.page));
        assert!(!page.lines.is_empty());
        for l in &page.lines {
            assert!(l.tainted && l.origin == TextOrigin::Worker);
            assert!(!l.text.contains("logs/"), "no log file path: {}", l.text);
        }
        // Peek is read-only by construction: it is a query, and `MockEngine::query` cannot change
        // the state, so there is nothing to assert about it here.
    }

    /// The time of each orchestration or goal event that changed only the verification share.
    fn share_only_updates(mock: &MockEngine) -> Vec<(String, f64)> {
        let mut st = mock.scenario_start();
        let mut out = Vec::new();
        for e in mock.sent() {
            match &e.body {
                UxEventBody::Orchestration { orchestration } => {
                    let mut same = orchestration.clone();
                    same.verify_share = st.orchestration.verify_share.clone();
                    if same == st.orchestration && *orchestration != st.orchestration {
                        out.push(("line".to_owned(), e.at));
                    }
                }
                UxEventBody::GoalUpsert { goal } => {
                    if let Some(old) = st.goals.iter().find(|g| g.goal_id == goal.goal_id) {
                        let mut same = goal.clone();
                        same.verify_share = old.verify_share.clone();
                        same.updated_at = old.updated_at;
                        if &same == old && goal.verify_share != old.verify_share {
                            out.push((goal.goal_id.clone(), e.at));
                        }
                    }
                }
                _ => {}
            }
            st = reduce(&st, e).unwrap();
        }
        out
    }

    #[test]
    fn orch_mixed_models_shows_each_role_route_model_and_the_verify_share() {
        use std::collections::BTreeSet;
        let mut mock = MockEngine::load("orch_mixed_models").unwrap();
        let st = mock.state().clone();
        let o = &st.orchestration;
        // Plan on one vendor, verify on the other vendor's strongest model first, build on both.
        assert_eq!(role_of(o, "plan").models[0].vendor, "anthropic");
        assert_eq!(role_of(o, "verify").models[0].vendor, "google");
        let build: BTreeSet<&str> = role_of(o, "build")
            .models
            .iter()
            .map(|m| m.vendor.as_str())
            .collect();
        assert_eq!(build.len(), 2);
        // Trust marks (§26.12): requested and CLI-reported carry no served model; only a
        // served-confirmed one does.
        let mut marks = BTreeSet::new();
        for m in o.roles.iter().flat_map(|r| &r.models) {
            marks.insert(m.confidence);
            match m.confidence {
                ModelConfidence::Requested => assert!(m.reported.is_none() && m.served.is_empty()),
                ModelConfidence::CliReported => {
                    assert!(m.reported.is_some() && m.served.is_empty())
                }
                ModelConfidence::ServedConfirmed => {
                    assert!(m.served.iter().any(|s| Some(s) == m.requested.as_ref()));
                }
                _ => {}
            }
            assert!(!m.mismatch);
        }
        assert_eq!(marks.len(), 3);
        // Workers per model: the line's "model-b×2 model-g×1" are the running cards.
        let workers: Vec<(&str, i64)> = o
            .workers_by_model
            .iter()
            .map(|w| (w.label.as_str(), w.running))
            .collect();
        assert_eq!(workers, [("model-b", 2), ("model-g", 1)]);
        assert_eq!(
            o.verify_share,
            VerifyShare {
                target: 0.7,
                actual: Some(0.64)
            }
        );

        mock.play_to_end().unwrap();
        // Updates caused by the share alone come at most every 30 s (§27.3).
        let updates = share_only_updates(&mock);
        for who in ["line", "G3"] {
            let at: Vec<f64> = updates.iter().filter(|u| u.0 == who).map(|u| u.1).collect();
            assert!(at.len() >= 2, "{who}: {updates:?}");
            for w in at.windows(2) {
                assert!(w[1] - w[0] >= 30.0, "{who}: {w:?}");
            }
        }
        let end = mock.state().clone();
        assert_eq!(end.orchestration.verify_share.actual, Some(0.68));
        assert_eq!(role_of(&end.orchestration, "verify").running_attempts, 1);
        let w: OrchestrationView = serde_json::from_value(
            mock.query("orchestration", &serde_json::Value::Null)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(w, end.orchestration, "the w screen shows the same view");
    }

    #[test]
    fn orch_route_skipped_login_skips_the_agy_routes_until_the_login_is_back() {
        let mut mock = MockEngine::load("orch_route_skipped_login").unwrap();
        let st = mock.state().clone();
        // Unknown usage is no reason to skip a route; only the concurrency is lower (§26.12).
        let agy = st.limits.iter().find(|r| r.account == "acct-agy").unwrap();
        assert_eq!(
            (agy.knowledge, agy.concurrency_cap),
            (QuotaKnowledge::Unknown, Some(1))
        );
        for r in &st.orchestration.roles {
            assert!(r.skipped.is_empty() && r.active == r.order, "{}", r.role);
        }
        assert_eq!(st.modes.judge_diversity, JudgeDiversity::CrossVendor);

        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        let o = &st.orchestration;
        // Every agy route is skipped; the reason key is a stand-in (no route-skip key family), so
        // only the routes are checked.
        let skipped: Vec<&str> = o
            .roles
            .iter()
            .flat_map(|r| &r.skipped)
            .map(|s| s.offering_id.as_str())
            .collect();
        assert_eq!(skipped, ["agy-plan", "agy-test", "agy-build", "agy-verify"]);
        // Verify falls back to the builders' vendor: the badge turns yellow (§23.1 table).
        assert_eq!(
            st.modes.judge_diversity,
            JudgeDiversity::SameVendorDiffModel
        );
        let (v, b) = (
            &role_of(o, "verify").models[0],
            &role_of(o, "build").models[0],
        );
        assert_eq!(
            (v.vendor.as_str(), b.vendor.as_str()),
            ("anthropic", "anthropic")
        );
        assert_ne!(v.requested, b.requested, "another model of the same vendor");
        let item = st
            .todo
            .decide_now
            .iter()
            .find(|i| i.kind == TodoKind::AgyLogin)
            .unwrap();
        let enter = &item.actions[0];
        assert_eq!(enter.action, Some(ActionKind::CredConnect));
        assert!(!enter.human_only);
        // The harness the TUI sends is in the spec, not guessed from the item (§26.4).
        let harness: Vec<(&str, &str)> = enter
            .params
            .iter()
            .flat_map(|p| {
                p.choices
                    .iter()
                    .map(move |c| (p.name.as_str(), c.value.as_str()))
            })
            .collect();
        assert_eq!(harness, [("harness", "agy")]);

        let agy = || "agy".to_owned();
        let r = act_item(
            &mut mock,
            "l",
            ActionKind::CredConnect,
            Some(&item.item_id),
            ActionParams::CredConnect { harness: agy() },
        );
        assert!(matches!(
            r.result,
            Some(ActionResult::SuspendCommand { .. })
        ));
        assert_eq!(mock.state(), &st, "nothing changes before the recheck");
        let r = act_item(
            &mut mock,
            "k",
            ActionKind::CliRecheck,
            None,
            ActionParams::CliRecheck { harness: agy() },
        );
        assert!(
            matches!(&r.result, Some(ActionResult::CliDetect { detect }) if detect.login == LoginState::Ok)
        );
        let st = mock.state();
        for r in &st.orchestration.roles {
            assert!(r.skipped.is_empty() && r.active == r.order, "{}", r.role);
        }
        assert_eq!(st.modes.judge_diversity, JudgeDiversity::CrossVendor);
        assert!(
            !st.todo
                .decide_now
                .iter()
                .any(|i| i.kind == TodoKind::AgyLogin)
        );
        all_used(&mock);
    }

    #[test]
    fn orch_model_mismatch_moves_from_requested_to_reported_to_a_different_served_model() {
        let states = states_of("orch_model_mismatch");
        let mut marks: Vec<ModelConfidence> = states
            .iter()
            .filter_map(|s| card_of(s, "C00012").model.as_ref().map(|m| m.confidence))
            .collect();
        marks.dedup();
        assert_eq!(
            marks,
            [
                ModelConfidence::Requested,
                ModelConfidence::CliReported,
                ModelConfidence::ServedConfirmed
            ]
        );
        // No check mark before the served model is known; mismatch means it differs (§26.12).
        for st in &states {
            let models = st
                .cards
                .iter()
                .filter_map(|c| c.model.as_ref())
                .chain(st.orchestration.roles.iter().flat_map(|r| &r.models));
            for m in models {
                let confirmed = m.confidence == ModelConfidence::ServedConfirmed;
                assert!(confirmed || m.served.is_empty());
                assert_eq!(
                    m.mismatch,
                    confirmed && m.requested.as_ref().is_some_and(|r| !m.served.contains(r))
                );
            }
            // The CLI's init event names the model before any tool use or text: while the model is
            // only requested, the card has no feed line.
            let c = card_of(st, "C00012");
            if c.model.as_ref().unwrap().confidence == ModelConfidence::Requested {
                assert!(c.activity.is_none());
            }
        }
        let mut mock = MockEngine::load("orch_model_mismatch").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        let c = card_of(&st, "C00012");
        // The attempt started with the scenario; its time follows the clock.
        assert_eq!(c.elapsed_s, Some((st.at - mock.scenario_start().at) as u64));
        let m = c.model.clone().unwrap();
        assert!(m.mismatch);
        assert_eq!(
            (m.requested.as_deref(), m.served.as_slice()),
            (Some("model-b"), &["model-b-next".to_owned()][..])
        );
        // The run-configuration line shows the same, sent as an orchestration event with the card.
        assert_eq!(role_of(&st.orchestration, "build").models[0], m);
        let when = |want: fn(&UxEventBody) -> bool| {
            mock.sent().iter().find(|e| want(&e.body)).map(|e| e.at)
        };
        let card_at = when(
            |b| matches!(b, UxEventBody::CardUpsert { card } if card.model.as_ref().is_some_and(|m| m.mismatch)),
        );
        let line_at = when(
            |b| matches!(b, UxEventBody::Orchestration { orchestration } if orchestration.roles.iter().flat_map(|r| &r.models).any(|m| m.mismatch)),
        );
        assert!(card_at.is_some());
        assert_eq!(card_at, line_at);
        // A served model the plan did not expect: model_plan_changed in fyi, Enter opens `w`.
        let item = st
            .todo
            .fyi
            .iter()
            .find(|i| i.kind == TodoKind::ModelPlanChanged)
            .unwrap();
        let enter = &item.actions[0];
        assert_eq!(
            (enter.key.as_str(), enter.query.as_deref(), enter.action),
            ("enter", Some("orchestration"), None)
        );
        let w: OrchestrationView = serde_json::from_value(
            mock.query("orchestration", &serde_json::Value::Null)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(w, st.orchestration);
    }

    #[test]
    fn orch_commander_not_yet_stays_not_yet_with_no_commander_route_or_item() {
        let not_yet = CommanderView {
            state: CommanderState::NotYet,
            generation: None,
            route: None,
            model: None,
            context_pct: None,
            last_turn_at: None,
            actions_pending: 0,
        };
        let none_for_commander = |st: &Snapshot| {
            st.todo.decide_now.iter().chain(&st.todo.fyi).all(|i| {
                !matches!(
                    i.kind,
                    TodoKind::CommanderMassAction | TodoKind::DecisionConfirm
                )
            })
        };
        for st in states_of("orch_commander_not_yet") {
            assert_eq!(st.orchestration.commander, not_yet);
            assert!(
                st.orchestration
                    .roles
                    .iter()
                    .all(|r| !r.role.starts_with("command")),
                "no commander route before P1b"
            );
            assert!(none_for_commander(&st));
        }
        let mut mock = MockEngine::load("orch_commander_not_yet").unwrap();
        mock.play_to_end().unwrap();
        // The engine kept scheduling on its rules: another card started and the line followed.
        let st = mock.state().clone();
        assert_eq!(card_of(&st, "C00015").state, CardState::Running);
        assert_eq!(role_of(&st.orchestration, "build").running_attempts, 2);
        let w: OrchestrationView = serde_json::from_value(
            mock.query("orchestration", &serde_json::Value::Null)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(w.commander, not_yet);
        assert_eq!(w, st.orchestration);
    }
}
