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
    "hold_blocked",
    "hold_three_strikes",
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
    "s4_gate_weakening",
    "s4_hillclimb_decision",
    "s4_one_way_review",
    "s4_premise_amendment_weaken",
    "s4_premise_review",
    "s4_proof_failed",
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
/// The 3-tab hold diagnosis and the screen 4 quality-strategy scenarios (DESIGN.md §27.13).
mod hold_diagnosis_quality {
    use super::*;

    // Three-tab hold diagnosis and the screen 4 quality-strategy flows (DESIGN.md §25.5, §26.4).
    // Some message keys these scenarios need do not exist yet (§27.12); the scenarios use existing
    // keys as stand-ins there, so these tests never read a label's or a summary line's key.

    fn card_of<'s>(st: &'s Snapshot, card_id: &str) -> &'s CardRow {
        st.cards
            .iter()
            .find(|c| c.card_id == card_id)
            .unwrap_or_else(|| panic!("no card {card_id}"))
    }

    /// Act on a to-do item as the TUI does: its id and the version it showed (`expect.item_version`).
    fn act_item(
        mock: &mut MockEngine,
        id: &str,
        item: &TodoItem,
        params: ActionParams,
    ) -> ActionResponse {
        let mut r = request(id, params.action(), Some(&item.item_id), params);
        r.expect.item_version = Some(item.version);
        mock.act(&r).unwrap()
    }

    fn confirm_with(
        mock: &mut MockEngine,
        id: &str,
        challenge: &ConfirmChallenge,
    ) -> ActionResponse {
        let params = ActionParams::Confirm {
            challenge_id: challenge.challenge_id.clone(),
        };
        mock.act(&request(id, ActionKind::Confirm, None, params))
            .unwrap()
    }

    /// The challenge of a `needs_confirm` answer.
    #[track_caller]
    fn challenge_of(r: ActionResponse) -> ConfirmChallenge {
        assert_eq!(r.status, ActionStatus::NeedsConfirm);
        r.challenge.expect("needs_confirm carries a challenge")
    }

    /// (key, action, query) of every key an item shows.
    fn keys_of(item: &TodoItem) -> Vec<(&str, Option<ActionKind>, Option<&str>)> {
        item.actions
            .iter()
            .map(|a| (a.key.as_str(), a.action, a.query.as_deref()))
            .collect()
    }

    fn goal_ref() -> Option<TargetRef> {
        Some(TargetRef::new(ids::Kind::Goal, "G1").unwrap())
    }

    fn card_ref(card_id: &str) -> Option<TargetRef> {
        Some(TargetRef::new(ids::Kind::Card, card_id).unwrap())
    }

    /// Cards a milestone row counts as running: in flight between ready and merged.
    const IN_FLIGHT: [CardState; 7] = [
        CardState::Running,
        CardState::Checking,
        CardState::RedCheck,
        CardState::Judging,
        CardState::Queued,
        CardState::Merging,
        CardState::WaitingEnv,
    ];

    /// What the engine derives from its cards agrees with them: each goal's milestone rows and
    /// totals, the counters, the build role's running attempts and the workers by model; every
    /// to-do target exists; the plan has an acceptance test card for its build cards and the
    /// end-to-end acceptance card in M3 (§3.2 3-4, §27.3).
    #[track_caller]
    fn board_agrees(st: &Snapshot) {
        let count = |f: &dyn Fn(&CardRow) -> bool| st.cards.iter().filter(|c| f(c)).count() as i64;
        for g in &st.goals {
            let ours = |m: Milestone, f: &dyn Fn(&CardRow) -> bool| {
                count(&|c| c.goal_id == g.goal_id && c.milestone == Some(m) && f(c))
            };
            for r in &g.milestones {
                let m = r.milestone;
                assert_eq!(
                    (r.total, r.merged, r.running, r.held),
                    (
                        ours(m, &|_| true),
                        ours(m, &|c| c.state == CardState::Merged),
                        ours(m, &|c| IN_FLIGHT.contains(&c.state)),
                        ours(m, &|c| c.state == CardState::Held),
                    ),
                    "{} {m:?} at seq {}",
                    g.goal_id,
                    st.seq
                );
            }
            let totals = (
                g.milestones.iter().map(|r| r.total).sum::<i64>(),
                g.milestones.iter().map(|r| r.merged).sum::<i64>(),
            );
            assert_eq!((g.cards_total, g.cards_merged), totals, "at seq {}", st.seq);
            if g.preview_ready {
                assert!(
                    m1_preview_due(st, g),
                    "{}: an M1 preview before M1 is merged with its proof passed, at seq {}",
                    g.goal_id,
                    st.seq
                );
            }
            let cards: Vec<&CardRow> = st.cards.iter().filter(|c| c.goal_id == g.goal_id).collect();
            let tests = |f: &dyn Fn(&CardRow) -> bool| {
                cards.iter().any(|t| t.kind == CardKind::Test && f(t))
            };
            // A build card's acceptance test card is planned in its milestone (a test card may serve
            // several build cards, §3.2 2); a hillclimb experiment is accepted by its metric instead.
            let builds = cards
                .iter()
                .filter(|c| c.kind == CardKind::Build && c.playbook != PlaybookKind::Hillclimb);
            for b in builds {
                assert!(
                    tests(&|t| t.milestone == b.milestone),
                    "{}: no acceptance test card",
                    b.card_id
                );
            }
            if cards.iter().any(|c| c.kind == CardKind::Build) {
                assert!(
                    tests(&|t| t.milestone == Some(Milestone::M3)),
                    "no end-to-end card"
                );
            }
        }
        let state = |s: &[CardState]| count(&|c| s.contains(&c.state));
        let c = &st.counters;
        assert_eq!(
            (
                c.running,
                c.judging,
                c.merge_queue,
                c.held,
                c.waiting_human,
                c.merged_today
            ),
            (
                state(&[CardState::Running]),
                state(&[CardState::Judging]),
                state(&[CardState::Queued, CardState::Merging]),
                state(&[CardState::Held]),
                st.todo.decide_now.len() as i64,
                state(&[CardState::Merged]),
            ),
            "counters at seq {}",
            st.seq
        );
        let mut workers = std::collections::BTreeMap::new();
        for c in st.cards.iter().filter(|c| c.state == CardState::Running) {
            let m = c.model.as_ref().expect("a running card names its model");
            let label = m.requested.clone().expect("the requested model");
            *workers.entry((label, m.vendor.clone())).or_insert(0) += 1;
        }
        let shown: std::collections::BTreeMap<(String, String), i64> = st
            .orchestration
            .workers_by_model
            .iter()
            .filter(|w| w.running > 0)
            .map(|w| ((w.label.clone(), w.vendor.clone()), w.running))
            .collect();
        assert_eq!(shown, workers, "workers by model at seq {}", st.seq);
        let build: i64 = st
            .orchestration
            .roles
            .iter()
            .filter(|r| r.role == "build")
            .map(|r| r.running_attempts)
            .sum();
        assert_eq!(
            build,
            count(&|c| c.state == CardState::Running && c.kind == CardKind::Build),
            "build attempts at seq {}",
            st.seq
        );
        for item in st.todo.decide_now.iter().chain(&st.todo.fyi) {
            match item.target.as_ref().map(|t| (t.kind, t.id.as_str())) {
                Some((ids::Kind::Card, id)) => {
                    assert!(st.cards.iter().any(|c| c.card_id == id), "{}", item.item_id)
                }
                Some((ids::Kind::Goal, id)) => {
                    assert!(st.goals.iter().any(|g| g.goal_id == id), "{}", item.item_id)
                }
                _ => {}
            }
        }
    }

    /// Every M1 card of the goal is merged and no `proof_failed` item for its M1 is open: the M1
    /// preview may be up (§25.5 M1 preview; §26.4: a failed M1 proof stops it).
    fn m1_preview_due(st: &Snapshot, g: &GoalRow) -> bool {
        let mut m1 = st
            .cards
            .iter()
            .filter(|c| c.goal_id == g.goal_id && c.milestone == Some(Milestone::M1))
            .peekable();
        let merged = m1.peek().is_some() && m1.all(|c| c.state == CardState::Merged);
        let failed = st.todo.decide_now.iter().chain(&st.todo.fyi).any(|i| {
            i.kind == TodoKind::ProofFailed
                && i.target.as_ref().map(|t| (t.kind, t.id.as_str()))
                    == Some((ids::Kind::Goal, g.goal_id.as_str()))
                && i.title.args.get("milestone") == Some(&Scalar::Str("M1".into()))
        });
        merged && !failed
    }

    /// The M1 preview is up exactly when M1 is merged with no failed M1 proof open and the M1 proof
    /// on the canonical main has reported: while its `proof_ready` is still to come there is no
    /// preview, and after it there is one (§25.5, §27.6: `proof_ready` before `m1_preview_ready`).
    #[track_caller]
    fn preview_agrees(st: &Snapshot, rest: &[UxEvent]) {
        for g in &st.goals {
            let proof_to_come = rest.iter().any(|e| {
                matches!(&e.body, UxEventBody::ProofReady { goal_id, milestone: Milestone::M1, card_id: None, .. }
                    if goal_id == &g.goal_id)
            });
            if g.preview_ready {
                assert!(
                    m1_preview_due(st, g) && !proof_to_come,
                    "{}: an M1 preview before M1 is merged with its proof passed, at seq {}",
                    g.goal_id,
                    st.seq
                );
            } else {
                assert!(
                    !m1_preview_due(st, g) || proof_to_come,
                    "{}: M1 merged with its proof passed but no preview, at seq {}",
                    g.goal_id,
                    st.seq
                );
            }
        }
    }

    /// `board_agrees` at the start and after every batch of events the Mock sent at one time (the
    /// engine sends a change as one batch: the rows, then what it derives from them), and
    /// `preview_agrees` also right after every `goal_upsert`, which carries `preview_ready` whole.
    /// The card rows keep the attempt counter's order.
    #[track_caller]
    fn agrees_throughout(mock: &MockEngine) {
        let sent = mock.sent();
        let mut st = mock.scenario_start();
        board_agrees(&st);
        preview_agrees(&st, sent);
        for (i, e) in sent.iter().enumerate() {
            st = reduce(&st, e).unwrap();
            if sent.get(i + 1).is_none_or(|next| next.at != e.at) {
                board_agrees(&st);
                preview_agrees(&st, &sent[i + 1..]);
            } else if matches!(e.body, UxEventBody::GoalUpsert { .. }) {
                preview_agrees(&st, &sent[i + 1..]);
            }
        }
        attempts_rise(mock, None);
    }

    /// Attempt ids come from one rising counter, so an attempt never started before one with a
    /// lower id. A card row (or `premise_review_started`) shows an attempt by the time it is sent,
    /// which bounds the attempt's start from above; a card runs one attempt at a time (an arena card
    /// two), so an attempt that replaces the one its row showed started after that row was sent; a
    /// diagnosis gives each attempt's start (`AttemptBrief.started_at`).
    #[track_caller]
    fn attempts_rise(mock: &MockEngine, diag: Option<&FailureDiagnosis>) {
        // (attempt, earliest start, latest start)
        let mut bounds: Vec<(&str, f64, f64)> = Vec::new();
        // card -> the attempt its last row showed, and when
        let mut last = std::collections::BTreeMap::new();
        let start = mock.scenario_start();
        let rows = start.cards.iter().map(|c| (c, start.at));
        let sent = mock.sent().iter().filter_map(|e| match &e.body {
            UxEventBody::CardUpsert { card } => Some((card, e.at)),
            _ => None,
        });
        for (card, at) in rows.chain(sent) {
            if let Some(a) = card.attempt_id.as_deref() {
                let after = match last.get(card.card_id.as_str()) {
                    Some(&(Some(prev), t)) if prev != a && card.arena_peer.is_none() => {
                        f64::next_up(t)
                    }
                    _ => f64::NEG_INFINITY,
                };
                bounds.push((a, after, at));
            }
            last.insert(card.card_id.as_str(), (card.attempt_id.as_deref(), at));
        }
        for e in mock.sent() {
            if let UxEventBody::PremiseReviewStarted { attempt_id, .. } = &e.body {
                bounds.push((attempt_id, f64::NEG_INFINITY, e.at));
            }
        }
        for a in diag.iter().flat_map(|d| &d.attempts) {
            bounds.push((&a.attempt_id, a.started_at, a.started_at));
        }
        // attempt number -> (earliest, latest) start
        let mut span = std::collections::BTreeMap::new();
        for (id, lo, hi) in bounds {
            let n: u64 = id[1..]
                .parse()
                .unwrap_or_else(|_| panic!("attempt id {id}"));
            let s = span.entry(n).or_insert((f64::NEG_INFINITY, f64::INFINITY));
            *s = (s.0.max(lo), s.1.min(hi));
        }
        let spans: Vec<(u64, (f64, f64))> = span.into_iter().collect();
        for (i, (a, (lo, _))) in spans.iter().enumerate() {
            for (b, (_, hi)) in &spans[i + 1..] {
                assert!(
                    lo <= hi,
                    "attempt {a} started after {lo}, but attempt {b} was already shown at {hi}"
                );
            }
        }
    }

    /// The `diagnosis` answer (§27.10 `FailureDiagnosis`) a held card's item opens; its attempts
    /// and the card rows sent so far keep the attempt counter's order.
    #[track_caller]
    fn diagnosis(mock: &mut MockEngine, card_id: &str) -> FailureDiagnosis {
        let answer = mock
            .query("diagnosis", &serde_json::json!({ "card_id": card_id }))
            .unwrap();
        let d = serde_json::from_value(answer).unwrap();
        attempts_rise(mock, Some(&d));
        d
    }

    /// What a three-tab diagnosis says about the held card it opens on (§25.5, §27.10, §27.14).
    #[track_caller]
    fn diagnosis_of_held(d: &FailureDiagnosis, card: &CardRow) {
        let hold = card.hold.as_ref().expect("held");
        assert_eq!(
            (d.card_id.as_str(), d.lineage_id.as_str(), &d.lineage_name),
            (
                card.card_id.as_str(),
                card.lineage_id.as_str(),
                &card.lineage_name
            )
        );
        assert_eq!((d.hold_kind, d.strikes), (hold.hold_kind, hold.strikes));
        // The card was held on its last attempt.
        let last = d.attempts.last().expect("the attempts");
        assert_eq!(Some(&last.attempt_id), card.attempt_id.as_ref());
        assert_eq!(
            (Some(last.mode), Some(&last.model)),
            (card.attempt_mode, card.model.as_ref())
        );
        // A premise report is the review of that last attempt (§25.5 U54).
        if let Some(r) = &d.premise_report {
            assert_eq!(
                (r.card_id.as_str(), r.attempt_id.as_str()),
                (card.card_id.as_str(), last.attempt_id.as_str()),
                "the report of the attempt the card was held on"
            );
        }
        // The strikes are the attempts that count as failures (§5, §10).
        let counted = d
            .attempts
            .iter()
            .filter(|a| matches!(a.outcome, Outcome::TaskFail | Outcome::VerifierFail))
            .count();
        assert_eq!(
            d.strikes, counted as i64,
            "strikes are the counted failures"
        );
        // U26: the recommendation is a route of a vendor this card has not tried.
        let tried: std::collections::BTreeSet<&str> =
            d.attempts.iter().map(|a| a.model.vendor.as_str()).collect();
        match &d.recommended_route {
            Some(r) => {
                assert!(!tried.contains(r.vendor.as_str()), "{r:?}");
                assert!(d.routes.contains(r) && d.recommended_reason.is_some());
            }
            None => {
                assert!(
                    d.routes.iter().all(|r| tried.contains(r.vendor.as_str())),
                    "a vendor not tried yet is recommended"
                );
                assert!(d.recommended_reason.is_none());
            }
        }
        three_tab_menu(d);
    }

    /// §25.5 three-tab table and §27.5: the digit of each choice, what it sends and which confirm it
    /// asks; with a premise report, Enter takes the replan.
    #[track_caller]
    fn three_tab_menu(d: &FailureDiagnosis) {
        use ActionKind as A;
        let menu: Vec<(&str, ActionKind, bool, bool)> = d
            .actions
            .iter()
            .map(|a| {
                let op = a.action.expect("every menu key acts");
                (a.key.as_str(), op, a.human_only, a.needs_confirm)
            })
            .collect();
        let mut want = Vec::new();
        if d.premise_report.is_some() {
            want.push(("enter", A::HoldAcceptReplan, true, true));
        }
        want.extend([
            ("1", A::HoldRetryHint, true, true),
            ("2", A::HoldRetryRoute, true, true),
            ("3", A::HoldEditCard, true, true),
            ("3", A::HoldSkipCard, false, true),
            ("4", A::HoldOpenWorkspace, false, false),
            ("4", A::HoldWorkspaceDone, true, true),
            ("5", A::HoldAskAi, false, false),
        ]);
        assert_eq!(menu, want);
        for (_, op, human_only, _) in &menu {
            assert_eq!(*human_only, op.always_human_only(), "{op:?}");
        }
        // 2 offers the routes of the diagnosis, no other.
        let route = d
            .actions
            .iter()
            .find(|a| a.action == Some(A::HoldRetryRoute))
            .unwrap();
        let offered: Vec<&str> = route.params[0]
            .choices
            .iter()
            .map(|c| c.value.as_str())
            .collect();
        let routes: Vec<&str> = d.routes.iter().map(|r| r.offering_id.as_str()).collect();
        assert_eq!(
            (route.params[0].name.as_str(), offered),
            ("offering_id", routes)
        );
    }

    #[test]
    fn hold_three_strikes_asks_the_ai_read_only_and_unholds_only_through_the_human_only_confirm() {
        let mut mock = MockEngine::load("hold_three_strikes").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        board_agrees(&st);
        let card = card_of(&st, "C00014");
        let hold = card.hold.as_ref().expect("held");
        assert_eq!(
            (card.state, hold.hold_kind, hold.strikes),
            (CardState::Held, HoldKind::Strikes, 3)
        );
        let item = &st.todo.decide_now[0];
        assert_eq!(
            (item.kind, item.level, item.target.clone()),
            (TodoKind::Unhold, Level::High, card_ref("C00014"))
        );
        assert!(item.premise_report.is_none());
        // Enter opens the three-tab diagnosis (§26.4).
        assert_eq!(keys_of(item), [("enter", None, Some("diagnosis"))]);
        let diag = diagnosis(&mut mock, "C00014");
        diagnosis_of_held(&diag, card);
        // Three different gates: the v4 ladder ran, not a premise review (§25.5 U54 rule 1).
        let gates: Vec<(Option<&str>, Option<VerdictValue>)> = diag
            .attempts
            .iter()
            .map(|a| (a.check_stage.as_deref(), a.verdict))
            .collect();
        assert_eq!(
            gates,
            [
                (Some("acceptance"), None),
                (None, Some(VerdictValue::Fail)),
                (Some("full_test"), None)
            ]
        );
        assert!(diag.attempts.iter().all(|a| a.mode == AttemptMode::Normal));
        assert!(diag.premise_report.is_none() && diag.same_gate.is_none());
        let recommended = diag.recommended_route.clone().expect("a vendor not tried");
        assert_eq!(mock.state(), &st, "the diagnosis is read-only");
        let card_id = || "C00014".to_owned();

        // 5 ask the AI (U27): a view-only answer; no event, nothing changes.
        let r = act_item(
            &mut mock,
            "ask",
            item,
            ActionParams::HoldAskAi { card_id: card_id() },
        );
        assert_eq!(r.status, ActionStatus::Done);
        let Some(ActionResult::CauseExplain { explain }) = r.result else {
            panic!("{:?}", r.result)
        };
        assert_eq!(explain.card_id, "C00014");
        assert_eq!(explain.suggested_hint.origin, TextOrigin::Model);
        assert_eq!(mock.state(), &st, "asking the AI changes nothing");

        // 2 the recommended model and 1 a hint both lift a three-strike hold: human-only (§31 I2).
        let route = challenge_of(act_item(
            &mut mock,
            "route",
            item,
            ActionParams::HoldRetryRoute {
                card_id: card_id(),
                offering_id: recommended.offering_id.clone(),
            },
        ));
        let hint = challenge_of(act_item(
            &mut mock,
            "hint",
            item,
            ActionParams::HoldRetryHint {
                card_id: card_id(),
                hint: format!("AI 제안 바탕: {}", explain.suggested_hint.text),
            },
        ));
        for (c, op) in [
            (&route, ActionKind::HoldRetryRoute),
            (&hint, ActionKind::HoldRetryHint),
        ] {
            assert_eq!(c.op, op);
            assert!(c.human_only && op.always_human_only(), "{op:?}");
        }
        assert_eq!(mock.state(), &st, "nothing happens before confirm");

        // Esc on the route modal, Enter on the hint modal: the hold lifts.
        assert_eq!(
            confirm_with(&mut mock, "c", &hint).status,
            ActionStatus::Done
        );
        let st = mock.state();
        let card = card_of(st, "C00014");
        assert_eq!((card.state, card.hold.as_ref()), (CardState::Ready, None));
        assert!(st.todo.decide_now.is_empty());
        assert_eq!(st.counters.held, 0);
        agrees_throughout(&mock);
        all_used(&mock);
    }

    #[test]
    fn hold_blocked_adds_no_strike_and_a_hand_fix_goes_back_through_the_checks() {
        let mut mock = MockEngine::load("hold_blocked").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        board_agrees(&st);
        let card = card_of(&st, "C00012");
        let hold = card.hold.as_ref().expect("held");
        assert_eq!(
            (card.state, hold.hold_kind),
            (CardState::Held, HoldKind::Blocked)
        );
        // The changed tree of the blocked attempt is checked before the hold.
        let rows: Vec<CardState> = mock
            .sent()
            .iter()
            .filter_map(|e| match &e.body {
                UxEventBody::CardUpsert { card } if card.card_id == "C00012" => Some(card.state),
                _ => None,
            })
            .collect();
        assert_eq!(rows, [CardState::Checking, CardState::Held]);
        let item = &st.todo.decide_now[0];
        assert_eq!(
            (item.kind, item.target.clone()),
            (TodoKind::Unhold, card_ref("C00012"))
        );
        assert_eq!(keys_of(item), [("enter", None, Some("diagnosis"))]);
        let diag = diagnosis(&mut mock, "C00012");
        diagnosis_of_held(&diag, card);
        // A blocked attempt is not a strike (§10): it ends with its report, its checked tree is a
        // fact of the hold, and the strike count is the first attempt's alone.
        let blocked = diag.attempts.last().unwrap();
        assert_eq!(blocked.outcome, Outcome::Succeeded);
        assert!(
            blocked.check_stage.is_some(),
            "the check report rides on the hold"
        );
        assert_eq!(
            hold.strikes,
            diag.attempts.len() as i64 - 1,
            "every attempt but the blocked one counted"
        );
        let card_id = || "C00012".to_owned();

        // 3 skip the card: the normal confirm; 3 edit the card file: human-only. Esc on both.
        let skip = challenge_of(act_item(
            &mut mock,
            "skip",
            item,
            ActionParams::HoldSkipCard { card_id: card_id() },
        ));
        assert_eq!(
            (skip.op, skip.human_only),
            (ActionKind::HoldSkipCard, false)
        );
        let edit = challenge_of(act_item(
            &mut mock,
            "edit",
            item,
            ActionParams::HoldEditCard {
                card_id: card_id(),
                card_json: "{}".into(),
            },
        ));
        assert_eq!((edit.op, edit.human_only), (ActionKind::HoldEditCard, true));

        // 4 fix it by hand: the engine makes the human folder and says where; no confirm, no change.
        let r = act_item(
            &mut mock,
            "open",
            item,
            ActionParams::HoldOpenWorkspace { card_id: card_id() },
        );
        assert_eq!(r.status, ActionStatus::Done);
        let Some(ActionResult::WorkspacePath { path }) = r.result else {
            panic!("{:?}", r.result)
        };
        assert!(path.ends_with("/human/C00012"), "{path}");
        assert_eq!(mock.state(), &st);

        // Done: human-only, then the tree is a human attempt that goes through the checks.
        let done = challenge_of(act_item(
            &mut mock,
            "done",
            item,
            ActionParams::HoldWorkspaceDone { card_id: card_id() },
        ));
        assert_eq!(
            (done.op, done.human_only),
            (ActionKind::HoldWorkspaceDone, true)
        );
        assert_eq!(mock.state(), &st, "nothing happens before confirm");
        assert_eq!(
            confirm_with(&mut mock, "c", &done).status,
            ActionStatus::Accepted
        );
        let card = card_of(mock.state(), "C00012");
        assert_eq!(
            (card.state, card.route.as_deref(), card.hold.as_ref()),
            (CardState::Checking, Some("human"), None)
        );
        assert!(
            diag.attempts
                .iter()
                .all(|a| card.attempt_id.as_ref() != Some(&a.attempt_id)),
            "a new attempt"
        );
        assert!(card.model.is_none(), "no model wrote this attempt");
        assert!(mock.state().todo.decide_now.is_empty());
        agrees_throughout(&mock);
        all_used(&mock);
    }

    /// Each `premise_review_started` follows the card row of the attempt it names (§27.6: the
    /// lasting content is in the row; the signal only marks the start).
    #[track_caller]
    fn review_row_first(mock: &MockEngine) {
        let sent = mock.sent();
        for (i, e) in sent.iter().enumerate() {
            if let UxEventBody::PremiseReviewStarted {
                card_id,
                attempt_id,
            } = &e.body
            {
                let row = sent[..i].iter().any(|r| {
                    matches!(&r.body, UxEventBody::CardUpsert { card }
                        if &card.card_id == card_id && card.attempt_id.as_ref() == Some(attempt_id))
                });
                assert!(
                    row,
                    "{card_id} {attempt_id}: the signal came before the row"
                );
            }
        }
    }

    #[test]
    fn s4_premise_review_runs_the_third_attempt_on_another_vendor_and_the_replan_needs_the_human() {
        let mut mock = MockEngine::load("s4_premise_review").unwrap();
        // Two connected vendors: the feed says "another vendor's model" (§25.5, §27.3 attempt_mode).
        let vendors: std::collections::BTreeSet<&str> = mock.state().orchestration.roles[0]
            .models
            .iter()
            .map(|m| m.vendor.as_str())
            .collect();
        assert_eq!(vendors.len(), 2);
        mock.advance(600.0).unwrap();
        let start = mock.scenario_start();
        let attempts: Vec<(String, AttemptMode, String)> =
            std::iter::once(card_of(&start, "C00014"))
                .chain(mock.sent().iter().filter_map(|e| match &e.body {
                    UxEventBody::CardUpsert { card } if card.card_id == "C00014" => Some(card),
                    _ => None,
                }))
                .map(|c| {
                    (
                        c.attempt_id.clone().unwrap(),
                        c.attempt_mode.unwrap(),
                        c.model.as_ref().unwrap().vendor.clone(),
                    )
                })
                .fold(Vec::new(), |mut v, a| {
                    if v.last() != Some(&a) {
                        v.push(a);
                    }
                    v
                });
        let a = |id: &str, mode, vendor: &str| (id.to_owned(), mode, vendor.to_owned());
        assert_eq!(
            attempts,
            [
                a("A00031", AttemptMode::Normal, "anthropic"),
                a("A00032", AttemptMode::Normal, "anthropic"),
                a("A00033", AttemptMode::PremiseReview, "google"),
            ],
            "the third attempt reviews the premise on the vendor the first two did not use"
        );
        review_row_first(&mock);
        let started: Vec<_> = mock
            .sent()
            .iter()
            .filter_map(|e| match &e.body {
                UxEventBody::PremiseReviewStarted {
                    card_id,
                    attempt_id,
                } => Some((card_id.as_str(), attempt_id.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(started, [("C00014", "A00033")]);
        let card = card_of(mock.state(), "C00014");
        assert_eq!(
            card.activity.as_ref().map(|l| l.verb),
            Some(ActivityVerb::PremiseReview)
        );
        let reviewer = card.model.clone();

        // premise_broken: held, and the hold item carries the report and the replan.
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        board_agrees(&st);
        let item = &st.todo.decide_now[0];
        assert_eq!(item.kind, TodoKind::Unhold);
        let report = item.premise_report.as_ref().expect("a premise report");
        assert_eq!(
            (report.card_id.as_str(), report.attempt_id.as_str()),
            ("C00014", "A00033")
        );
        assert_eq!(report.reviewer, reviewer);
        assert_eq!(report.premise.origin, TextOrigin::Worker);
        assert!(!report.weakens_acceptance);
        let replan = &report.replan.as_ref().expect("a replan").cards;
        assert_eq!(
            replan
                .iter()
                .map(|c| (c.card_id.as_deref(), c.kind))
                .collect::<Vec<_>>(),
            [(Some("C00021"), CardKind::Plan)]
        );
        assert!(
            st.cards.iter().all(|c| c.card_id != "C00021"),
            "the replan waits for the person"
        );
        assert_eq!(
            keys_of(item),
            [
                ("enter", Some(ActionKind::HoldAcceptReplan), None),
                ("d", None, Some("diagnosis")),
            ]
        );
        assert!(item.actions[0].human_only && item.actions[0].needs_confirm);

        // d: the diagnosis shows the shared gate, the attempts and the same report (§27.14).
        let diag = diagnosis(&mut mock, "C00014");
        diagnosis_of_held(&diag, card_of(&st, "C00014"));
        assert_eq!(diag.premise_report.as_ref(), Some(report));
        assert!(diag.same_gate.is_some());
        let gate = |a: &AttemptBrief| (a.check_stage.clone(), a.failed_tests.clone());
        assert_eq!(gate(&diag.attempts[0]), gate(&diag.attempts[1]));
        assert!(gate(&diag.attempts[0]).0.is_some(), "a failed gate");
        let modes: Vec<AttemptMode> = diag.attempts.iter().map(|a| a.mode).collect();
        assert_eq!(
            modes,
            [
                AttemptMode::Normal,
                AttemptMode::Normal,
                AttemptMode::PremiseReview
            ]
        );
        assert_eq!(mock.state(), &st, "the diagnosis is read-only");

        // Enter: the human-only modal, then the plan card is taken and the hold lifts.
        let c = challenge_of(act_item(
            &mut mock,
            "accept",
            item,
            ActionParams::HoldAcceptReplan {
                card_id: "C00014".into(),
            },
        ));
        assert!(c.human_only && c.op == ActionKind::HoldAcceptReplan);
        assert_eq!(mock.state(), &st, "nothing happens before confirm");
        assert_eq!(confirm_with(&mut mock, "c", &c).status, ActionStatus::Done);
        let st = mock.state();
        let plan = card_of(st, "C00021");
        assert_eq!((plan.kind, plan.state), (CardKind::Plan, CardState::Ready));
        let login = card_of(st, "C00014");
        assert_eq!(
            (login.state, login.hold.as_ref()),
            (CardState::Waiting, None),
            "the card waits for the plan card"
        );
        assert!(st.todo.decide_now.is_empty());
        agrees_throughout(&mock);
        all_used(&mock);
    }

    #[test]
    fn s4_premise_amendment_weaken_is_not_applied_in_auto_and_waits_for_the_human_only_confirm() {
        let mut mock = MockEngine::load("s4_premise_amendment_weaken").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        board_agrees(&st);
        assert_eq!(st.goals[0].approval_mode, ApprovalMode::Auto);
        let mut seen = vec![mock.scenario_start()];
        for e in mock.sent() {
            let next = reduce(seen.last().unwrap(), e).unwrap();
            seen.push(next);
        }
        review_row_first(&mock);
        // A replan that keeps the acceptance tests is used by itself in Auto: nobody is asked.
        assert_eq!(card_of(&st, "C00022").kind, CardKind::Plan);
        assert_eq!(card_of(&st, "C00018").state, CardState::Waiting);
        let c00018 = card_ref("C00018");
        for s in &seen {
            assert!(
                s.cards
                    .iter()
                    .all(|c| c.card_id != "C00018" || c.hold.is_none())
            );
            for i in s.todo.decide_now.iter().chain(&s.todo.fyi) {
                assert!(i.target != c00018, "{}", i.item_id);
                assert!(
                    i.premise_report
                        .as_ref()
                        .is_none_or(|r| r.card_id != "C00018"),
                    "{} asks about C00018's replan",
                    i.item_id
                );
            }
        }

        // The weakening one is still a proposal ten minutes after the hold.
        let item = &st.todo.decide_now[0];
        let report = item.premise_report.as_ref().expect("a premise report");
        assert!(report.weakens_acceptance);
        let replan = &report.replan.as_ref().expect("a replan").cards;
        assert_eq!(replan[0].card_id.as_deref(), Some("C00023"));
        assert!(mock.now() - item.created_at >= 600.0);
        assert!(
            st.cards.iter().all(|c| c.card_id != "C00023"),
            "not applied"
        );
        assert_eq!(card_of(&st, "C00014").state, CardState::Held);
        assert_eq!(
            keys_of(item),
            [
                ("enter", Some(ActionKind::HoldAcceptReplan), None),
                ("d", None, Some("diagnosis")),
            ]
        );
        assert!(item.actions[0].human_only);
        let diag = diagnosis(&mut mock, "C00014");
        diagnosis_of_held(&diag, card_of(&st, "C00014"));
        assert_eq!(diag.premise_report.as_ref(), Some(report));

        // Auto does not skip the human-only modal.
        let c = challenge_of(act_item(
            &mut mock,
            "accept",
            item,
            ActionParams::HoldAcceptReplan {
                card_id: "C00014".into(),
            },
        ));
        assert!(c.human_only);
        assert_eq!(mock.state(), &st);
        assert_eq!(confirm_with(&mut mock, "c", &c).status, ActionStatus::Done);
        let st = mock.state();
        assert_eq!(card_of(st, "C00023").kind, CardKind::Plan);
        assert!(card_of(st, "C00014").hold.is_none());
        assert!(st.todo.decide_now.is_empty());
        agrees_throughout(&mock);
        all_used(&mock);
    }

    #[test]
    fn s4_gate_weakening_names_each_check_code_with_its_file_and_line_in_the_feed_and_the_diagnosis()
     {
        let mut mock = MockEngine::load("s4_gate_weakening").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        board_agrees(&st);
        // Each failed check leaves its result line on the attempt it checked (§26.2): the code with
        // the file and line, or the rule, the file and the counts.
        let lines: Vec<(String, MessageRef)> = mock
            .sent()
            .iter()
            .filter_map(|e| match &e.body {
                UxEventBody::Activity {
                    card_id,
                    attempt_id,
                    line,
                } if card_id == "C00012" => line.stage.clone().map(|s| (attempt_id.clone(), s)),
                _ => None,
            })
            .collect();
        let fact = |m: &MessageRef, k: &str| m.args.get(k).cloned();
        let s = |v: &str| Some(Scalar::Str(v.into()));
        let n = |v: i64| Some(Scalar::Int(v));
        assert_eq!(
            lines
                .iter()
                .map(|(a, m)| (
                    a.as_str(),
                    fact(m, "check"),
                    fact(m, "path"),
                    fact(m, "line")
                ))
                .collect::<Vec<_>>(),
            [
                (
                    "A00051",
                    s("gate_weakening"),
                    s("tests/test_orders.py"),
                    n(42)
                ),
                ("A00052", s("ratchet_regressed"), s("src/api.py"), None),
                ("A00053", s("gate_weakening"), s("src/api.py"), n(58)),
            ]
        );
        // The ratchet line counts against the baseline the engine keeps for this repository (§27.8).
        let bp: Blueprint = serde_json::from_value(
            mock.query("blueprint", &serde_json::json!({"goal_id": "G1"}))
                .unwrap(),
        )
        .unwrap();
        let ratchet = bp
            .contracts
            .verification
            .ratchet
            .as_ref()
            .expect("an existing repository's ratchet");
        let base = ratchet
            .counts
            .iter()
            .find(|c| c.rule_id == "py.ruff.F401" && c.path == "src/api.py")
            .expect("the baseline of that rule and file")
            .count;
        let regressed = &lines[1].1;
        assert_eq!(
            (
                fact(regressed, "rule_id"),
                fact(regressed, "before"),
                fact(regressed, "after")
            ),
            (s("py.ruff.F401"), n(base), n(base + 1))
        );

        // Three counted failures at different gates: held after the v4 ladder.
        let card = card_of(&st, "C00012");
        let hold = card.hold.as_ref().expect("held");
        assert_eq!((hold.hold_kind, hold.strikes), (HoldKind::Strikes, 3));
        let item = &st.todo.decide_now[0];
        assert_eq!(
            (item.kind, item.target.clone()),
            (TodoKind::Unhold, card_ref("C00012"))
        );
        assert_eq!(keys_of(item), [("enter", None, Some("diagnosis"))]);
        let diag = diagnosis(&mut mock, "C00012");
        diagnosis_of_held(&diag, card);
        // Each attempt's check code (AttemptBrief.check_stage) is the code of its result line.
        let codes: Vec<(&str, Option<Scalar>)> = diag
            .attempts
            .iter()
            .map(|a| {
                let code = a.check_stage.clone().map(Scalar::Str);
                (a.attempt_id.as_str(), code)
            })
            .collect();
        let line_codes: Vec<(&str, Option<Scalar>)> = lines
            .iter()
            .map(|(a, m)| (a.as_str(), fact(m, "check")))
            .collect();
        assert_eq!(codes, line_codes);
        // Non-executing checks: nothing ran after them, so no failed test and no verdict.
        assert!(diag.attempts.iter().all(|a| a.outcome == Outcome::TaskFail
            && a.failed_tests.is_empty()
            && a.verdict.is_none()
            && a.mode == AttemptMode::Normal));
        assert!(diag.premise_report.is_none() && diag.same_gate.is_none());
        // The last finding's file and line: in the summary's facts, the diff and the check log.
        let first = &diag.summary.0;
        assert_eq!(
            (
                fact(first, "check"),
                fact(first, "path"),
                fact(first, "line")
            ),
            (s("gate_weakening"), s("src/api.py"), n(58))
        );
        assert!(diag.diff.files.iter().any(|f| f.path == "src/api.py"));
        assert!(
            diag.log_tail
                .iter()
                .any(|l| l.origin == TextOrigin::Engine && l.text.contains("src/api.py:58"))
        );
        assert_eq!(mock.state(), &st, "the diagnosis is read-only");

        // 1 a hint: lifting a three-strike hold is human-only (§31 I2).
        let c = challenge_of(act_item(
            &mut mock,
            "hint",
            item,
            ActionParams::HoldRetryHint {
                card_id: "C00012".into(),
                hint: "테스트를 건너뛰거나 예외를 삼키지 말고 잘못된 page 값에 400을 돌려주세요."
                    .into(),
            },
        ));
        assert_eq!((c.op, c.human_only), (ActionKind::HoldRetryHint, true));
        assert_eq!(mock.state(), &st, "nothing happens before confirm");
        assert_eq!(confirm_with(&mut mock, "c", &c).status, ActionStatus::Done);
        let st = mock.state();
        let card = card_of(st, "C00012");
        assert_eq!((card.state, card.hold.as_ref()), (CardState::Ready, None));
        assert!(st.todo.decide_now.is_empty());
        agrees_throughout(&mock);
        all_used(&mock);
    }

    #[test]
    fn s4_proof_failed_holds_back_the_m1_preview_and_no_key_passes_over_the_proof() {
        let mut mock = MockEngine::load("s4_proof_failed").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        board_agrees(&st);
        let proof_ready = |m: &MockEngine| -> Vec<(Milestone, String)> {
            m.sent()
                .iter()
                .filter_map(|e| match &e.body {
                    UxEventBody::ProofReady {
                        milestone,
                        bundle_id,
                        card_id: None,
                        ..
                    } => Some((*milestone, bundle_id.clone())),
                    _ => None,
                })
                .collect()
        };
        let no_preview = |m: &MockEngine| {
            assert!(
                !m.sent()
                    .iter()
                    .any(|e| matches!(e.body, UxEventBody::M1PreviewReady { .. }))
            );
            let st = m.state();
            assert!(!st.goals[0].preview_ready);
            assert!(
                st.todo
                    .fyi
                    .iter()
                    .chain(&st.todo.decide_now)
                    .all(|i| i.kind != TodoKind::M1Preview)
            );
        };
        assert_eq!(proof_ready(&mock), [(Milestone::M1, "b1".to_owned())]);
        no_preview(&mock);
        let item = &st.todo.decide_now[0];
        assert_eq!(
            (item.kind, item.urgency, item.target.clone()),
            (TodoKind::ProofFailed, Urgency::DecideNow, goal_ref())
        );
        assert_eq!(
            keys_of(item),
            [
                ("enter", Some(ActionKind::ProofFixCard), None),
                ("r", Some(ActionKind::ProofRerun), None),
                ("d", None, Some("proof")),
            ],
            "fix, rerun or look: nothing passes over a failed required proof (§26.4)"
        );
        assert!(
            item.actions
                .iter()
                .all(|a| !a.human_only && !a.needs_confirm)
        );

        // d: the bundle from the canonical main; a required check failed, a required one is flaky.
        let bundle: ProofBundle = serde_json::from_value(
            mock.query(
                "proof",
                &serde_json::json!({"goal_id": "G1", "milestone": "M1"}),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            (
                bundle.bundle_id.as_str(),
                bundle.milestone,
                bundle.card_id.as_deref()
            ),
            ("b1", Milestone::M1, None)
        );
        let required: Vec<&ProofArtifact> =
            bundle.artifacts.iter().filter(|a| a.required).collect();
        let failed = required
            .iter()
            .filter(|a| a.status == "fail" && !a.flaky)
            .count();
        let flaky = required
            .iter()
            .filter(|a| a.flaky && a.status != "pass")
            .count();
        assert!(
            failed > 0 && flaky > 0,
            "a failed and a flaky required proof"
        );
        // The title counts them: a flaky required proof is not a pass (§26.4, §27.8 rule 15).
        let arg = |i: &TodoItem, k: &str| i.title.args.get(k).cloned();
        let int = |v: usize| Some(Scalar::Int(v as i64));
        assert_eq!(
            (arg(item, "failed"), arg(item, "flaky"), arg(item, "total")),
            (int(failed), int(flaky), int(required.len()))
        );
        // A later milestone's feature is skipped on M1 and not required (§25.5 M1 preview).
        assert!(
            bundle
                .artifacts
                .iter()
                .filter(|a| a.status == "skipped")
                .all(|a| !a.required)
        );

        // r: rerun after fixing the environment; no longer flaky but still failing, still no preview.
        let r = act_item(
            &mut mock,
            "r",
            item,
            ActionParams::ProofRerun {
                bundle_id: bundle.bundle_id.clone(),
            },
        );
        assert_eq!(r.status, ActionStatus::Accepted);
        let ready = proof_ready(&mock);
        let (_, again) = ready.last().unwrap();
        assert_ne!(again, "b1", "a new bundle");
        no_preview(&mock);
        let item = mock.state().todo.decide_now[0].clone();
        assert_eq!((item.kind, item.version), (TodoKind::ProofFailed, 2));
        assert_eq!(
            (arg(&item, "failed"), arg(&item, "flaky")),
            (int(1), int(0))
        );

        // Enter: a fix card in M1 with its acceptance test card; the preview still waits.
        let r = act_item(
            &mut mock,
            "f",
            &item,
            ActionParams::ProofFixCard {
                bundle_id: again.clone(),
            },
        );
        assert_eq!(r.status, ActionStatus::Accepted);
        let st = mock.state();
        assert!(st.todo.decide_now.is_empty());
        let row = |id: &str| {
            let c = card_of(st, id);
            (c.kind, c.milestone, c.state)
        };
        assert_eq!(
            (row("C00019"), row("C00020")),
            (
                (CardKind::Build, Some(Milestone::M1), CardState::Waiting),
                (CardKind::Test, Some(Milestone::M1), CardState::Ready)
            )
        );
        no_preview(&mock);
        agrees_throughout(&mock);
        all_used(&mock);
    }

    #[test]
    fn s4_hillclimb_decision_offers_more_or_finish_once_the_budget_is_spent_and_holds_nothing() {
        let mut mock = MockEngine::load("s4_hillclimb_decision").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        board_agrees(&st);
        let item = &st.todo.decide_now[0];
        assert_eq!(
            (item.kind, item.target.clone()),
            (TodoKind::HillclimbDecision, goal_ref())
        );
        // The budget is the blueprint's HillclimbStop; the best result is below its target.
        let bp: Blueprint = serde_json::from_value(
            mock.query("blueprint", &serde_json::json!({"goal_id": "G1"}))
                .unwrap(),
        )
        .unwrap();
        let stop = bp
            .contracts
            .work
            .milestones
            .iter()
            .find_map(|m| m.hillclimb.clone())
            .expect("the experiment milestone's stop rule");
        // The stop rule's metric is a metric check of the spec; M3 confirms it with the metric and
        // the submission limits (§27.7 hillclimb row).
        let metric_checks: Vec<&str> = bp
            .contracts
            .verification
            .checks
            .iter()
            .filter_map(|c| match c {
                Check::MetricCheck(m) => Some(m.check_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(metric_checks, [stop.metric_check.as_str()]);
        let confirm = bp
            .contracts
            .work
            .milestones
            .iter()
            .find(|m| m.milestone == Milestone::M3)
            .unwrap();
        let proofs: Vec<ProofKind> = confirm
            .proofs
            .iter()
            .map(|id| {
                let mut steps = bp.contracts.verification.proofs.iter();
                steps
                    .find(|p| &p.proof_id == id)
                    .expect("a declared proof")
                    .kind
            })
            .collect();
        assert_eq!(proofs, [ProofKind::Metric, ProofKind::LimitCheck]);
        let arg = |k: &str| item.title.args.get(k).cloned();
        let m2 = &st.goals[0].milestones[1];
        assert_eq!(
            (arg("experiments"), Some(m2.total)),
            (stop.max_experiments.map(Scalar::Int), stop.max_experiments),
            "every experiment of the budget ran"
        );
        let (Some(Scalar::Float(best)), Some(Scalar::Float(target))) = (arg("best"), arg("target"))
        else {
            panic!("{:?}", item.title.args)
        };
        assert!(best < target && stop.target == Some(target));
        // Experiments without improvement are recorded, not failures: nothing is held.
        assert!(m2.merged < m2.total && m2.held == 0);
        assert_eq!(st.counters.held, 0);
        assert!(st.cards.iter().all(|c| c.hold.is_none()));
        // One Enter opens one choice: more experiments or finish with this result.
        let spec = &item.actions[0];
        assert_eq!(
            (item.actions.len(), spec.action),
            (1, Some(ActionKind::HillclimbDecide))
        );
        assert!(!spec.human_only && !spec.needs_confirm);
        let choices: Vec<&str> = spec.params[0]
            .choices
            .iter()
            .map(|c| c.value.as_str())
            .collect();
        assert_eq!(
            (spec.params[0].name.as_str(), choices),
            ("choice", vec!["more", "finish"])
        );

        // 2: finish with the current result; the M3 confirm card is ready.
        let r = act_item(
            &mut mock,
            "finish",
            item,
            ActionParams::HillclimbDecide {
                goal_id: "G1".into(),
                choice: "finish".into(),
            },
        );
        assert_eq!(r.status, ActionStatus::Accepted);
        let st = mock.state();
        assert!(st.todo.decide_now.is_empty());
        let confirm = card_of(st, "C00040");
        assert_eq!(
            (confirm.milestone, confirm.state),
            (Some(Milestone::M3), CardState::Ready)
        );
        agrees_throughout(&mock);
        all_used(&mock);
    }

    #[test]
    fn s4_one_way_review_approves_with_one_key_and_a_one_way_hold_adds_no_strike() {
        let mut mock = MockEngine::load("s4_one_way_review").unwrap();
        // The classifier tags a card before it is judged (§25.5 U57 rule 1).
        let start = mock.scenario_start();
        for id in ["C00016", "C00017"] {
            let c = card_of(&start, id);
            assert!(
                c.state == CardState::Judging && !c.one_way.is_empty(),
                "{id}"
            );
        }
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        board_agrees(&st);
        assert_eq!(st.goals[0].approval_mode, ApprovalMode::ReviewImportant);
        let items = &st.todo.decide_now;
        assert_eq!(items.len(), 2);
        for item in items {
            assert_eq!(item.kind, TodoKind::OneWayReview);
            let target = item.target.as_ref().unwrap();
            let card = card_of(&st, &target.id);
            let kinds: Vec<OneWayKind> = item.one_way.iter().map(|f| f.kind).collect();
            assert_eq!(kinds, card.one_way, "{}", target.id);
            // Three lines: what (kind, paths), why it is hard to undo, how to undo.
            for f in &item.one_way {
                assert!(!f.paths.is_empty());
                assert_eq!(
                    (f.why.key.as_str(), f.undo.key.as_str()),
                    (
                        format!("one_way.{}.why", f.kind.as_str()).as_str(),
                        format!("one_way.{}.undo", f.kind.as_str()).as_str()
                    )
                );
            }
            assert_eq!(
                keys_of(item),
                [
                    ("enter", Some(ActionKind::OneWayApprove), None),
                    ("x", Some(ActionKind::OneWayHold), None),
                    ("d", None, Some("diff")),
                ]
            );
            assert!(
                item.actions
                    .iter()
                    .all(|a| !a.human_only && !a.needs_confirm),
                "one key, no modal (§27.4)"
            );
        }
        let (mig, api) = (&items[0], &items[1]);
        assert_eq!(
            mig.one_way[0].judge_note.as_ref().map(|t| t.origin),
            Some(TextOrigin::Model)
        );
        // d: the diff holds the files the flag names.
        let diff: DiffView = serde_json::from_value(
            mock.query("diff", &serde_json::json!({"card_id": "C00016"}))
                .unwrap(),
        )
        .unwrap();
        for path in &mig.one_way[0].paths {
            assert!(diff.files.iter().any(|f| &f.path == path), "{path}");
        }

        // Enter: into the merge queue at once.
        let r = act_item(
            &mut mock,
            "ok",
            mig,
            ActionParams::OneWayApprove {
                card_id: "C00016".into(),
            },
        );
        assert_eq!(r.status, ActionStatus::Done);
        assert_eq!(card_of(mock.state(), "C00016").state, CardState::Queued);
        board_agrees(mock.state());

        // x: held as one_way, which is not a failure.
        let r = act_item(
            &mut mock,
            "x",
            api,
            ActionParams::OneWayHold {
                card_id: "C00017".into(),
            },
        );
        assert_eq!(r.status, ActionStatus::Done);
        let held = mock.state().clone();
        board_agrees(&held);
        let card = card_of(&held, "C00017");
        let hold = card.hold.as_ref().expect("held");
        assert_eq!((hold.hold_kind, hold.strikes), (HoldKind::OneWay, 0));
        let unhold = &held.todo.decide_now[0];
        assert_eq!(unhold.kind, TodoKind::Unhold);
        assert_eq!(
            keys_of(unhold),
            [("enter", Some(ActionKind::OneWayApprove), None)]
        );
        assert!(unhold.actions[0].needs_confirm && !unhold.actions[0].human_only);

        // Releasing it asks the normal confirm, not the human-only one.
        let c = challenge_of(act_item(
            &mut mock,
            "release",
            unhold,
            ActionParams::OneWayApprove {
                card_id: "C00017".into(),
            },
        ));
        assert_eq!((c.op, c.human_only), (ActionKind::OneWayApprove, false));
        assert_eq!(mock.state(), &held);
        assert_eq!(confirm_with(&mut mock, "c", &c).status, ActionStatus::Done);
        let st = mock.state();
        let card = card_of(st, "C00017");
        assert_eq!((card.state, card.hold.as_ref()), (CardState::Queued, None));
        assert!(st.todo.decide_now.is_empty());
        assert_eq!(st.counters.held, 0);
        agrees_throughout(&mock);
        all_used(&mock);
    }
}
