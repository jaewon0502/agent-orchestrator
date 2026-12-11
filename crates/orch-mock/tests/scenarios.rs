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
    "brief_away",
    "brief_morning",
    "confirm_modal_human_only",
    "exit_foreground_busy",
    "feedback_applied",
    "feedback_archived",
    "m1_preview_web",
    "onboard_no_cli",
    "package_auto_logged",
    "package_request_review",
    "promote_linux",
    "promote_macos",
    "recovery_lease_lost",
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
    "s5_landing_branch",
    "s5_landing_main_refused_dirty",
    "s5_lesson_suggest",
    "s5_proof_web",
    "s5_undo",
    "s5_web",
    "settings_weaken_human_only",
    "skills_confirm_batch",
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

/// M1 preview, feedback receipts, package requests and personal skills (DESIGN.md §27.13).
mod m1_preview_feedback_packages {
    use super::*;

    fn card_in<'s>(st: &'s Snapshot, card_id: &str) -> &'s CardRow {
        st.cards
            .iter()
            .find(|c| c.card_id == card_id)
            .unwrap_or_else(|| panic!("no card {card_id}"))
    }

    #[test]
    fn m1_preview_web_follows_the_main_proof_and_shows_it_before_the_command_and_the_diff() {
        let mut mock = MockEngine::load("m1_preview_web").unwrap();
        assert!(!mock.state().goals[0].preview_ready);
        mock.play_to_end().unwrap();
        let sent: Vec<UxEventBody> = mock.sent().iter().map(|e| e.body.clone()).collect();
        let at = |want: fn(&UxEventBody) -> bool| sent.iter().position(want).expect("an event");
        // §25.5: the last M1 merge, the M1 proof on the canonical main, then the preview and its line.
        let merged = at(|b| matches!(b, UxEventBody::Merged { .. }));
        let proved = at(|b| {
            matches!(
                b,
                UxEventBody::ProofReady {
                    milestone: Milestone::M1,
                    card_id: None,
                    ..
                }
            )
        });
        let shown = at(|b| matches!(b, UxEventBody::M1PreviewReady { .. }));
        let listed = at(
            |b| matches!(b, UxEventBody::TodoUpsert { item } if item.kind == TodoKind::M1Preview),
        );
        assert!(
            merged < proved && proved < shown && shown < listed,
            "merge {merged}, proof {proved}, preview {shown}, item {listed}"
        );
        let UxEventBody::Merged { short_sha, .. } = &sent[merged] else {
            unreachable!()
        };
        let UxEventBody::ProofReady { bundle_id, .. } = &sent[proved] else {
            unreachable!()
        };
        let UxEventBody::M1PreviewReady { preview, .. } = &sent[shown] else {
            unreachable!()
        };

        // The preview carries that same bundle, made on main after the merge, every required proof
        // passing and none flaky; skipped and unexercised entries are notes, not failures.
        let st = mock.state().clone();
        assert!(st.goals[0].preview_ready);
        let m1 = st.goals[0]
            .milestones
            .iter()
            .find(|m| m.milestone == Milestone::M1)
            .unwrap();
        assert_eq!(m1.merged, m1.total, "every M1 card merged");
        // The rows themselves, not only the counters: the snapshot holds every unfinished card.
        let m1_cards: Vec<&CardRow> = st
            .cards
            .iter()
            .filter(|c| c.milestone == Some(Milestone::M1))
            .collect();
        assert_eq!(m1_cards.len() as i64, m1.total);
        for c in &m1_cards {
            assert_eq!(c.state, CardState::Merged, "{} is not merged", c.card_id);
        }
        let proof = preview.proof.as_ref().expect("PreviewInfo.proof");
        assert_eq!(
            (&proof.bundle_id, proof.milestone, proof.card_id.as_ref()),
            (bundle_id, Milestone::M1, None)
        );
        assert!(proof.sha.starts_with(short_sha.as_str()), "{}", proof.sha);
        assert!(
            proof.sha.len() == 40 && proof.sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "a git object id: {}",
            proof.sha
        );
        for a in &proof.artifacts {
            assert_eq!(a.sha, proof.sha, "{}", a.artifact_id);
            // The proof's start command is the engine's own (shlex.join of its argv, §27.8), not
            // the person's preview command with its `cd`.
            if let Some(c) = &a.command {
                assert_eq!(c.display, c.argv.join(" "), "{}", a.artifact_id);
            }
            if a.required {
                assert!(
                    a.status == "pass" && !a.flaky,
                    "{} blocks the preview",
                    a.artifact_id
                );
            }
        }
        assert!(
            proof
                .artifacts
                .iter()
                .any(|a| a.status == "skipped" && !a.required)
        );
        assert_eq!(proof.unexercised_transitions, ["loading->error"]);
        let run = preview.run.as_ref().expect("a run command");
        assert!(
            run.display.contains(&preview.path_display),
            "{}",
            run.display
        );
        assert!(
            preview
                .url
                .as_deref()
                .is_some_and(|u| u.starts_with("http://127.0.0.1:"))
        );
        let arena = preview.arena.as_ref().expect("PreviewInfo.arena");
        assert_eq!(
            (arena.card_id.as_str(), arena.winner, arena.by.as_deref()),
            ("C00011", Some(0), Some("judge"))
        );
        assert!(
            (3..=6).contains(&arena.rubric.len()),
            "3 to 6 rubric items (§25.5)"
        );

        // Non-blocking: one fyi line, nothing to decide, and the M2 card keeps working afterwards.
        assert!(st.todo.decide_now.is_empty());
        let item = st
            .todo
            .fyi
            .iter()
            .find(|i| i.kind == TodoKind::M1Preview)
            .unwrap();
        assert_eq!(card_in(&st, "C00015").state, CardState::Running);
        assert!(
            sent[shown..]
                .iter()
                .any(|b| matches!(b, UxEventBody::Activity { card_id, .. } if card_id == "C00015"))
        );
        // Enter opens the proof block first, `c` copies the run command, the diff is one key (`d`)
        // behind; nothing on the line sends an action, so orch never runs the command (§31 I5).
        assert_eq!(
            (
                item.actions[0].key.as_str(),
                item.actions[0].query.as_deref()
            ),
            ("enter", Some("proof"))
        );
        let diff = item
            .actions
            .iter()
            .position(|a| a.query.as_deref() == Some("diff"))
            .expect("a diff key");
        assert!(diff > 0 && item.actions[diff].key == "d");
        let copies: Vec<&CommandSpec> = item
            .actions
            .iter()
            .filter_map(|a| a.copy.as_ref())
            .collect();
        assert_eq!(copies, [run]);
        assert!(item.actions.iter().all(|a| a.action.is_none()));

        // Inside: `o` on the screenshot gets the engine's own file for that artifact id; a text proof
        // is read with proof_text, it has no file to open.
        let queried: ProofBundle = serde_json::from_value(
            mock.query("proof", &serde_json::json!({ "bundle_id": bundle_id }))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(&queried, proof);
        let shot = proof
            .artifacts
            .iter()
            .find(|a| a.kind == ProofKind::Screenshot)
            .unwrap();
        let r = mock
            .act(&request(
                "o",
                ActionKind::ProofOpen,
                None,
                ActionParams::ProofOpen {
                    artifact_id: shot.artifact_id.clone(),
                },
            ))
            .unwrap();
        assert_eq!(r.status, ActionStatus::Done);
        let Some(ActionResult::ProofFilePath { path }) = r.result else {
            panic!("no path: {:?}", r.result)
        };
        assert!(
            path.ends_with(&format!("/{}", shot.file.as_deref().unwrap())),
            "{path}"
        );
        let http = proof
            .artifacts
            .iter()
            .find(|a| a.kind == ProofKind::HttpCheck)
            .unwrap();
        assert!(http.file.is_none());
        let full: DisplayText = serde_json::from_value(
            mock.query(
                "proof_text",
                &serde_json::json!({ "artifact_id": http.artifact_id }),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(full.origin, TextOrigin::Worker);
        let d: DiffView = serde_json::from_value(
            mock.query("diff", &serde_json::json!({ "goal_id": "G1" }))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(&d.head_short, short_sha);
        all_used(&mock);
    }

    fn feedback(id: &str) -> ActionRequest {
        request(
            id,
            ActionKind::FeedbackSubmit,
            None,
            ActionParams::FeedbackSubmit {
                goal_id: "G1".into(),
                text: "지도 핀 색을 평점에 따라 바꿔 줘".into(),
            },
        )
    }

    /// The receipt, banner and card events after `seq`, in order, and the affected cards of each
    /// `receipt` event.
    fn receipt_trail(mock: &mut MockEngine, seq: i64) -> (Vec<String>, Vec<Vec<String>>) {
        let (mut trail, mut affected) = (Vec::new(), Vec::new());
        for e in mock.events(seq).unwrap() {
            match e.body {
                UxEventBody::Receipt {
                    receipt_id,
                    goal_id,
                    state,
                    affected_cards,
                    ..
                } => {
                    trail.push(format!("receipt {receipt_id} {goal_id} {state}"));
                    affected.push(affected_cards);
                }
                UxEventBody::Banner { banner } => {
                    trail.push(format!("banner {} {}", banner.banner_id, banner.kind))
                }
                UxEventBody::CardUpsert { card } => trail.push(format!("card {}", card.card_id)),
                _ => {}
            }
        }
        (trail, affected)
    }

    #[test]
    fn feedback_applied_changes_only_unstarted_cards_and_the_received_receipt_turns_applied() {
        let mut mock = MockEngine::load("feedback_applied").unwrap();
        let before = mock.snapshot().unwrap();
        let r = mock.act(&feedback("f")).unwrap();
        assert_eq!(r.status, ActionStatus::Accepted, "Planner Lite runs after");
        assert_eq!(r.receipt.unwrap().receipt_id, "F12");
        let (trail, affected) = receipt_trail(&mut mock, before.seq);
        assert_eq!(
            trail,
            [
                "receipt F12 G1 received",
                "banner receipt:F12 receipt",
                "card C00016",
                "card C00018",
                "receipt F12 G1 applied",
                "banner receipt:F12 receipt",
            ]
        );
        assert_eq!(affected, [vec![], vec!["C00016", "C00018"]]);
        // Only cards that had not started (waiting, ready) change, keeping their lineage, or are new;
        // the running C00013, its pinned test card and the merged M1 cards stay exactly as they were
        // (§25.5 step 3).
        let after = mock.state().clone();
        let changed = &affected[1];
        // A changed or added card passes §3.2 again: a new build card gets its acceptance tests from
        // a test card of its milestone that has not started and is among the changed ones (rule 3).
        for id in changed {
            let c = card_in(&after, id);
            if c.kind == CardKind::Build && !before.cards.iter().any(|o| &o.card_id == id) {
                assert!(
                    changed.iter().map(|t| card_in(&after, t)).any(|t| {
                        t.kind == CardKind::Test
                            && t.milestone == c.milestone
                            && matches!(t.state, CardState::Waiting | CardState::Ready)
                    }),
                    "new build card {id} has no acceptance-test card"
                );
            }
        }
        for c in &after.cards {
            let old = before.cards.iter().find(|o| o.card_id == c.card_id);
            if changed.contains(&c.card_id) {
                assert!(
                    matches!(c.state, CardState::Waiting | CardState::Ready),
                    "{}",
                    c.card_id
                );
                if let Some(o) = old {
                    assert!(matches!(o.state, CardState::Waiting | CardState::Ready));
                    assert_eq!(o.lineage_id, c.lineage_id, "the lineage goes on");
                    assert_ne!(o.title, c.title);
                }
            } else {
                assert_eq!(old, Some(c), "{} was touched", c.card_id);
            }
        }
        assert_eq!(after.cards.len(), before.cards.len() + 1);
        assert_eq!(card_in(&after, "C00013").state, CardState::Running);
        assert_eq!(after.goals[0].cards_total, before.goals[0].cards_total + 1);
        // The received banner is replaced by the result, not stacked.
        assert_eq!(after.banners.len(), 1);
        assert!(after.banners[0].expires_at.is_some());
        all_used(&mock);
    }

    #[test]
    fn feedback_archived_touches_no_card_and_keeps_the_feedback_as_a_memo() {
        let mut mock = MockEngine::load("feedback_archived").unwrap();
        let before = mock.snapshot().unwrap();
        assert!(
            before
                .cards
                .iter()
                .all(|c| !matches!(c.state, CardState::Waiting | CardState::Ready)),
            "nothing left that Planner Lite may change"
        );
        let r = mock.act(&feedback("f")).unwrap();
        assert_eq!(
            (r.status, r.receipt.unwrap().receipt_id.as_str()),
            (ActionStatus::Accepted, "F13")
        );
        let (trail, affected) = receipt_trail(&mut mock, before.seq);
        assert_eq!(
            trail,
            [
                "receipt F13 G1 received",
                "banner receipt:F13 receipt",
                "receipt F13 G1 archived",
                "banner receipt:F13 receipt",
            ]
        );
        assert!(affected.iter().all(Vec::is_empty));
        let after = mock.state();
        assert_eq!(after.cards, before.cards);
        assert_eq!(after.goals, before.goals);
        assert_eq!(after.banners.len(), 1);
        all_used(&mock);
    }

    fn decide(id: &str, request_id: &str, decision: &str) -> ActionRequest {
        request(
            id,
            ActionKind::PackageDecide,
            Some(&format!("package_request:{request_id}")),
            ActionParams::PackageDecide {
                request_id: request_id.into(),
                decision: decision.into(),
            },
        )
    }

    /// `(key, action, the one decision the key sends)` of a package item.
    fn package_keys(item: &TodoItem) -> Vec<(&str, Option<ActionKind>, Vec<&str>)> {
        item.actions
            .iter()
            .map(|a| {
                let values = a
                    .params
                    .iter()
                    .filter(|p| p.name == "decision")
                    .flat_map(|p| p.choices.iter().map(|c| c.value.as_str()))
                    .collect();
                (a.key.as_str(), a.action, values)
            })
            .collect()
    }

    /// A package request asks with one key and no modal: `Enter` approves, `x` rejects (§25.5
    /// package step 3 "1키 승인", §27.5 package_decide: no human confirm).
    #[track_caller]
    fn assert_one_key_package_decision(item: &TodoItem) {
        assert_eq!(
            package_keys(item),
            [
                ("enter", Some(ActionKind::PackageDecide), vec!["approve"]),
                ("x", Some(ActionKind::PackageDecide), vec!["reject"]),
            ]
        );
        assert!(
            item.actions
                .iter()
                .all(|a| !a.needs_confirm && !a.human_only && !a.destructive),
            "one key, no modal"
        );
    }

    /// The card waiting for a package is the request's card, still holding the attempt that asked.
    #[track_caller]
    fn assert_waits_for_its_request(st: &Snapshot, p: &PackageRequest) {
        let c = card_in(st, &p.card_id);
        assert_eq!(
            (c.goal_id.as_str(), c.attempt_id.as_deref()),
            (p.goal_id.as_str(), Some(p.attempt_id.as_str())),
            "{} asked from another attempt",
            p.request_id
        );
        // Asking for a package is not a failure: the card waits for the environment, unheld.
        assert_eq!((c.state, c.hold.as_ref()), (CardState::WaitingEnv, None));
    }

    #[test]
    fn package_request_review_waits_for_one_key_approve_or_reject_and_counts_no_strike() {
        let mut mock = MockEngine::load("package_request_review").unwrap();
        assert_eq!(
            mock.state().goals[0].approval_mode,
            ApprovalMode::ReviewImportant
        );
        mock.play_to_end().unwrap();
        assert!(mock.requests().is_empty());
        for s in states_of("package_request_review") {
            assert!(
                !s.todo
                    .fyi
                    .iter()
                    .any(|i| i.kind == TodoKind::PackageAutoInstalled),
                "nothing installs by itself in review mode"
            );
        }
        let st = mock.state().clone();
        let items: Vec<&TodoItem> = st
            .todo
            .decide_now
            .iter()
            .filter(|i| i.kind == TodoKind::PackageRequest)
            .collect();
        let mut changes = Vec::new();
        for item in &items {
            let p = item
                .package
                .as_ref()
                .expect("the request rides on the item");
            assert_eq!(item.item_id, format!("package_request:{}", p.request_id));
            assert_eq!(
                item.target,
                Some(TargetRef::new(ids::Kind::PackageRequest, p.request_id.as_str()).unwrap())
            );
            assert_eq!(
                (p.state.as_str(), p.decided_by.as_deref()),
                ("pending", None)
            );
            assert_eq!(p.reason.origin, TextOrigin::Worker);
            assert_waits_for_its_request(&st, p);
            assert_one_key_package_decision(item);
            changes.push((p.name.as_str(), p.change));
        }
        assert_eq!(
            changes,
            [
                ("pandas", PackageChange::Add),
                ("numpy", PackageChange::Upgrade)
            ]
        );

        let r = mock.act(&decide("a", "D7", "approve")).unwrap();
        assert_eq!((r.status, r.challenge), (ActionStatus::Accepted, None));
        assert_eq!(card_in(mock.state(), "C00013").state, CardState::Ready);
        let r = mock.act(&decide("r", "D8", "reject")).unwrap();
        assert_eq!(r.status, ActionStatus::Done);
        assert_eq!(card_in(mock.state(), "C00015").state, CardState::Ready);
        assert!(mock.state().todo.decide_now.is_empty());
        all_used(&mock);
    }

    #[test]
    fn package_auto_logged_installs_a_registry_package_unasked_but_a_system_one_still_asks() {
        let mut mock = MockEngine::load("package_auto_logged").unwrap();
        assert_eq!(mock.state().goals[0].approval_mode, ApprovalMode::Auto);
        mock.play_to_end().unwrap();
        assert!(mock.requests().is_empty(), "nobody pressed a key");
        for s in states_of("package_auto_logged") {
            assert!(
                !s.todo
                    .decide_now
                    .iter()
                    .filter_map(|i| i.package.as_ref())
                    .any(|p| p.ecosystem != Ecosystem::System),
                "a registry package asked the person in Auto"
            );
        }
        let st = mock.state().clone();
        let logged = st
            .todo
            .fyi
            .iter()
            .find(|i| i.kind == TodoKind::PackageAutoInstalled)
            .expect("the automatic install is logged");
        let p = logged.package.as_ref().unwrap();
        assert_eq!(
            (
                p.ecosystem,
                p.change,
                p.state.as_str(),
                p.decided_by.as_deref()
            ),
            (
                Ecosystem::Pypi,
                PackageChange::Add,
                "approved",
                Some("auto_rule")
            )
        );
        assert_eq!(card_in(&st, &p.card_id).state, CardState::Ready);
        assert!(mock.sent().iter().any(|e| matches!(
            &e.body,
            UxEventBody::CardUpsert { card }
                if card.card_id == p.card_id && card.state == CardState::WaitingEnv
        )));
        // A system package is never automatic (§27.9): one-key approval even in Auto, no modal.
        let ask = &st.todo.decide_now[0];
        let sys = ask.package.as_ref().unwrap();
        assert_eq!(
            (ask.kind, sys.ecosystem, sys.state.as_str()),
            (TodoKind::PackageRequest, Ecosystem::System, "pending")
        );
        assert_waits_for_its_request(&st, sys);
        assert_one_key_package_decision(ask);
        let r = mock.act(&decide("a", &sys.request_id, "approve")).unwrap();
        assert_eq!(r.status, ActionStatus::Accepted);
        assert_eq!(card_in(mock.state(), &sys.card_id).state, CardState::Ready);
        assert!(mock.state().todo.decide_now.is_empty());
        // The log line stays until the person clears it.
        let r = mock
            .act(&request(
                "x",
                ActionKind::TodoDismiss,
                None,
                ActionParams::TodoDismiss {
                    item_id: logged.item_id.clone(),
                },
            ))
            .unwrap();
        assert_eq!(r.status, ActionStatus::Done);
        assert!(mock.state().todo.fyi.is_empty());
        all_used(&mock);
    }

    #[test]
    fn skills_confirm_batch_confirms_the_preselected_skills_with_one_enter_and_no_modal() {
        let mut mock = MockEngine::load("skills_confirm_batch").unwrap();
        let st = mock.snapshot().unwrap();
        assert!(st.todo.decide_now.is_empty(), "a scan never blocks");
        let item = st
            .todo
            .fyi
            .iter()
            .find(|i| i.kind == TodoKind::SkillsConfirm)
            .unwrap()
            .clone();
        // Enter opens the list; inside, Enter sends skills_confirm: neutral, no modal (§24.4).
        assert_eq!(
            (
                item.actions[0].key.as_str(),
                item.actions[0].query.as_deref()
            ),
            ("enter", Some("skills"))
        );
        let send = item
            .actions
            .iter()
            .find(|a| a.action == Some(ActionKind::SkillsConfirm))
            .unwrap();
        assert_eq!(send.key, "enter");
        assert!(!send.human_only && !send.needs_confirm);
        let skills: Vec<PersonalSkill> =
            serde_json::from_value(mock.query("skills", &serde_json::Value::Null).unwrap())
                .unwrap();
        let states: Vec<SkillState> = skills.iter().map(|s| s.state).collect();
        use SkillState as K;
        assert_eq!(states, [K::Confirmed, K::Changed, K::Pending, K::Disabled]);
        // Preselected: the skills waiting for a confirm. Confirmed and disabled ones are not sent.
        let picked: Vec<&PersonalSkill> = skills
            .iter()
            .filter(|s| matches!(s.state, K::Pending | K::Changed))
            .collect();
        let confirm = |id: &str, sha256s: Vec<String>| {
            request(
                id,
                ActionKind::SkillsConfirm,
                Some(&item.item_id),
                ActionParams::SkillsConfirm {
                    skill_ids: picked.iter().map(|s| s.skill_id.clone()).collect(),
                    sha256s,
                },
            )
        };
        let seen: Vec<String> = picked.iter().map(|s| s.sha256.clone()).collect();
        // A list drawn before `verify` changed again carries an old hash: stale, nothing confirmed.
        let mut old = seen.clone();
        old[0] = "0".repeat(64);
        let r = mock.act(&confirm("old", old)).unwrap();
        assert_eq!(r.status, ActionStatus::Stale);
        assert!(mock.state().todo.fyi.contains(&item));
        let r = mock.act(&confirm("now", seen)).unwrap();
        assert_eq!((r.status, r.challenge), (ActionStatus::Done, None));
        assert!(
            !mock
                .state()
                .todo
                .fyi
                .iter()
                .any(|i| i.kind == TodoKind::SkillsConfirm)
        );
        all_used(&mock);
    }

    /// The rows a real engine derives from the cards and the to-do items agree with them in `st`
    /// (§27.3 Counters, GoalRow, MilestoneRow, OrchestrationView), the plan pairs every build card
    /// with an acceptance-test card of its milestone, pinned before the build card may start
    /// (§3.1, §3.2 rule 3), and every goal, card and request a to-do item names is there.
    #[track_caller]
    fn assert_rows_follow_the_cards(st: &Snapshot, at: &str) {
        let count = |f: &dyn Fn(&CardRow) -> bool| st.cards.iter().filter(|c| f(c)).count() as i64;
        let running = count(&|c| c.state == CardState::Running);
        let c = &st.counters;
        assert_eq!(
            (c.running, c.judging, c.held, c.merge_queue, c.waiting_human),
            (
                running,
                count(&|c| c.state == CardState::Judging),
                count(&|c| c.state == CardState::Held),
                count(&|c| matches!(c.state, CardState::Queued | CardState::Merging)),
                st.todo.decide_now.len() as i64
            ),
            "{at}: counters (running, judging, held, merge queue, waiting for the person)"
        );
        let o = &st.orchestration;
        for w in &o.workers_by_model {
            let on = count(&|c| {
                c.state == CardState::Running
                    && c.model.as_ref().is_some_and(|m| {
                        m.requested.as_deref() == Some(w.label.as_str()) && m.vendor == w.vendor
                    })
            });
            assert_eq!(w.running, on, "{at}: workers of {}", w.label);
        }
        assert_eq!(
            o.workers_by_model.iter().map(|w| w.running).sum::<i64>(),
            running,
            "{at}: workers by model"
        );
        assert_eq!(
            o.roles.iter().map(|r| r.running_attempts).sum::<i64>(),
            running,
            "{at}: running attempts by role"
        );
        for card in st.cards.iter().filter(|c| c.state == CardState::Running) {
            assert!(
                card.attempt_id.is_some() && card.route.is_some() && card.model.is_some(),
                "{at}: {} runs without an attempt",
                card.card_id
            );
        }
        for g in &st.goals {
            let mine: Vec<&CardRow> = st.cards.iter().filter(|c| c.goal_id == g.goal_id).collect();
            let of = |f: &dyn Fn(&CardRow) -> bool| mine.iter().filter(|c| f(c)).count() as i64;
            // Few cards here, so the snapshot holds every card of the goal (§27.1).
            assert_eq!(
                (g.cards_total, g.cards_merged),
                (mine.len() as i64, of(&|c| c.state == CardState::Merged)),
                "{at}: {} totals",
                g.goal_id
            );
            let mut milestones: Vec<Milestone> = mine.iter().filter_map(|c| c.milestone).collect();
            milestones.sort();
            milestones.dedup();
            let want: Vec<(Milestone, i64, i64, i64, i64)> = milestones
                .iter()
                .map(|m| {
                    let at_m = |s: Option<CardState>| {
                        of(&|c| c.milestone == Some(*m) && s.is_none_or(|s| c.state == s))
                    };
                    (
                        *m,
                        at_m(None),
                        at_m(Some(CardState::Merged)),
                        at_m(Some(CardState::Running)),
                        at_m(Some(CardState::Held)),
                    )
                })
                .collect();
            let have: Vec<(Milestone, i64, i64, i64, i64)> = g
                .milestones
                .iter()
                .map(|r| (r.milestone, r.total, r.merged, r.running, r.held))
                .collect();
            assert_eq!(have, want, "{at}: {} milestone rows", g.goal_id);
            for b in mine.iter().filter(|c| c.kind == CardKind::Build) {
                let started = !matches!(b.state, CardState::Waiting | CardState::Cancelled);
                assert!(
                    mine.iter().any(|t| {
                        t.kind == CardKind::Test
                            && t.milestone == b.milestone
                            && (!started
                                || matches!(t.state, CardState::Pinned | CardState::Merged))
                    }),
                    "{at}: build card {} ({:?}) has no acceptance-test card for its state",
                    b.card_id,
                    b.state
                );
            }
            if g.preview_ready {
                assert!(
                    mine.iter()
                        .filter(|c| c.milestone == Some(Milestone::M1))
                        .all(|c| c.state == CardState::Merged),
                    "{at}: a preview before M1 merged"
                );
            }
        }
        for item in st.todo.decide_now.iter().chain(&st.todo.fyi) {
            let goal_there = |id: &str| st.goals.iter().any(|g| g.goal_id == id);
            if let Some(t) = &item.target {
                let there = match t.kind {
                    ids::Kind::Goal => goal_there(&t.id),
                    ids::Kind::Card => st.cards.iter().any(|c| c.card_id == t.id),
                    ids::Kind::PackageRequest => {
                        item.package.as_ref().map(|p| p.request_id.as_str()) == Some(t.id.as_str())
                    }
                    _ => true,
                };
                assert!(there, "{at}: {} names a missing {}", item.item_id, t.id);
            }
            if let Some(p) = &item.package {
                assert!(
                    goal_there(&p.goal_id) && st.cards.iter().any(|c| c.card_id == p.card_id),
                    "{at}: {} asks for a missing card",
                    item.item_id
                );
            }
            if item.kind == TodoKind::M1Preview {
                let g = item.target.as_ref().expect("the preview's goal");
                assert!(
                    st.goals
                        .iter()
                        .any(|r| r.goal_id == g.id && r.preview_ready),
                    "{at}: a preview line without a ready preview"
                );
            }
        }
    }

    /// The states a client sees between batches of events: the start, the end of each scripted
    /// moment and the end of each response's events, in file order. Inside a batch the rows catch up
    /// one event at a time (a `card_upsert` comes before its `counters`).
    fn settled_states(name: &str) -> Vec<Snapshot> {
        let mut mock = MockEngine::load(name).unwrap();
        mock.play_to_end().unwrap();
        let mut st = mock.scenario_start();
        let mut states = vec![st.clone()];
        let sent = mock.sent();
        for (i, e) in sent.iter().enumerate() {
            st = reduce(&st, e).unwrap();
            if sent.get(i + 1).is_none_or(|next| next.at != e.at) {
                states.push(st.clone());
            }
        }
        let text = std::fs::read_to_string(orch_mock::scenario_dir().join(format!("{name}.json")))
            .unwrap();
        let raw: serde_json::Value = serde_json::from_str(&text).unwrap();
        for r in raw["responses"].as_array().into_iter().flatten() {
            for body in r["events"].as_array().into_iter().flatten() {
                let e = UxEvent {
                    run_id: st.run_id.clone(),
                    seq: st.seq + 1,
                    at: st.at,
                    body: serde_json::from_value(body.clone()).unwrap(),
                };
                st = reduce(&st, &e).unwrap();
            }
            states.push(st.clone());
        }
        states
    }

    #[test]
    fn m1_feedback_package_and_skills_rows_follow_the_cards_in_every_state() {
        for name in [
            "m1_preview_web",
            "feedback_applied",
            "feedback_archived",
            "package_request_review",
            "package_auto_logged",
            "skills_confirm_batch",
        ] {
            for (i, st) in settled_states(name).iter().enumerate() {
                assert_rows_follow_the_cards(st, &format!("{name} state {i}"));
            }
        }
    }
}

/// Screen 5, landing, undo, proof, trusted base, lessons and past briefings (DESIGN.md §27.13).
mod screen5 {
    use super::*;

    // ---- Screen 5, landing, undo and the past briefings (DESIGN.md §25.6, §26.6, §27.10) ----
    //
    // Some message keys these scenarios carry are stand-ins for key families the contract does not
    // have yet (brief.*, banner and diagnosis lines): the tests read only their args, never the key.

    fn query_as<T: serde::de::DeserializeOwned>(mock: &mut MockEngine, name: &str) -> T {
        let v = mock.query(name, &serde_json::Value::Null).unwrap();
        serde_json::from_value(v).unwrap_or_else(|e| panic!("query {name}: {e}"))
    }

    fn briefing_of(mock: &mut MockEngine) -> Briefing {
        query_as(mock, "briefing")
    }

    /// Where the first sent event that matches is in the stream.
    #[track_caller]
    fn sent_at(mock: &MockEngine, want: impl Fn(&UxEventBody) -> bool) -> usize {
        mock.sent()
            .iter()
            .position(|e| want(&e.body))
            .expect("event not sent")
    }

    /// Where the last sent event that matches is in the stream.
    #[track_caller]
    fn sent_last(mock: &MockEngine, want: impl Fn(&UxEventBody) -> bool) -> usize {
        mock.sent()
            .iter()
            .rposition(|e| want(&e.body))
            .expect("event not sent")
    }

    /// The last `merged` signal: (merge_id, card_id, short_sha).
    #[track_caller]
    fn last_merge(mock: &MockEngine) -> (String, String, String) {
        let i = sent_last(mock, |e| matches!(e, UxEventBody::Merged { .. }));
        match &mock.sent()[i].body {
            UxEventBody::Merged {
                merge_id,
                card_id,
                short_sha,
                ..
            } => (merge_id.clone(), card_id.clone(), short_sha.clone()),
            _ => unreachable!(),
        }
    }

    /// `landing` signals sent after `seq`: (landing_seq, target, state).
    fn landings_after(mock: &MockEngine, seq: i64) -> Vec<(i64, LandingTarget, LandingStateKind)> {
        mock.sent()
            .iter()
            .filter(|e| e.seq > seq)
            .filter_map(|e| match &e.body {
                UxEventBody::Landing {
                    landing_seq,
                    target,
                    state,
                    ..
                } => Some((*landing_seq, *target, *state)),
                _ => None,
            })
            .collect()
    }

    fn specs_with_key<'a>(specs: &'a [ActionSpec], key: &str) -> Vec<&'a ActionSpec> {
        specs.iter().filter(|s| s.key == key).collect()
    }

    /// Home keys an item or briefing action may not take (DESIGN.md §26.11 item key rule).
    const HOME_KEYS: [&str; 10] = ["s", "p", "g", "m", "w", "e", "o", "b", "u", "q"];

    fn goal_row<'a>(st: &'a Snapshot, goal_id: &str) -> &'a GoalRow {
        st.goals
            .iter()
            .find(|g| g.goal_id == goal_id)
            .unwrap_or_else(|| panic!("no goal {goal_id}"))
    }

    fn cards_of<'a>(st: &'a Snapshot, goal_id: &str) -> Vec<&'a CardRow> {
        st.cards.iter().filter(|c| c.goal_id == goal_id).collect()
    }

    fn fyi_has(st: &Snapshot, item_id: &str) -> bool {
        st.todo.fyi.iter().any(|i| i.item_id == item_id)
    }

    fn confirm_of(id: &str, challenge: &ConfirmChallenge) -> ActionRequest {
        request(
            id,
            ActionKind::Confirm,
            None,
            ActionParams::Confirm {
                challenge_id: challenge.challenge_id.clone(),
            },
        )
    }

    fn artifact_of(bundle: &ProofBundle, kind: ProofKind) -> &ProofArtifact {
        bundle.artifacts.iter().find(|a| a.kind == kind).unwrap()
    }

    fn arg_int(m: &MessageRef, name: &str) -> i64 {
        match m.args.get(name) {
            Some(Scalar::Int(v)) => *v,
            other => panic!("{:?} arg {name}: {other:?}", m.key),
        }
    }

    fn required_kinds(bundle: &ProofBundle) -> Vec<ProofKind> {
        bundle
            .artifacts
            .iter()
            .filter(|a| a.required)
            .map(|a| a.kind)
            .collect()
    }

    /// The decide-now item the briefing's `1` button goes to: highest level, then oldest (§26.4).
    fn most_urgent(st: &Snapshot) -> &TodoItem {
        let rank = |l: Level| match l {
            Level::High => 0,
            Level::Warn => 1,
            _ => 2,
        };
        st.todo
            .decide_now
            .iter()
            .min_by(|a, b| {
                (rank(a.level), a.created_at)
                    .partial_cmp(&(rank(b.level), b.created_at))
                    .unwrap()
            })
            .unwrap()
    }

    /// The ids of every briefing a scenario answers (`briefing` and `briefings`), decoded.
    fn briefings_of(mock: &mut MockEngine) -> Vec<Briefing> {
        let mut out = Vec::new();
        if let Ok(v) = mock.query("briefing", &serde_json::Value::Null) {
            out.push(serde_json::from_value(v).unwrap());
        }
        if let Ok(v) = mock.query("briefings", &serde_json::Value::Null) {
            out.extend(serde_json::from_value::<Vec<Briefing>>(v).unwrap());
        }
        out
    }

    /// The newest 'for your information' item: the top of that list (§26.4, newest first). Ties are
    /// refused, so the top is never left to the order of arrival.
    #[track_caller]
    fn newest_fyi(st: &Snapshot) -> &TodoItem {
        let top = st
            .todo
            .fyi
            .iter()
            .max_by(|a, b| a.created_at.partial_cmp(&b.created_at).unwrap())
            .unwrap();
        assert_eq!(
            st.todo
                .fyi
                .iter()
                .filter(|i| i.created_at == top.created_at)
                .count(),
            1,
            "one newest item"
        );
        top
    }

    /// A target that names a goal or a card names one the snapshot has.
    #[track_caller]
    fn assert_target_exists(st: &Snapshot, t: &TargetRef, what: &str) {
        match t.kind {
            ids::Kind::Goal => assert!(
                st.goals.iter().any(|g| g.goal_id == t.id),
                "{what}: no goal {}",
                t.id
            ),
            ids::Kind::Card => assert!(
                st.cards.iter().any(|c| c.card_id == t.id),
                "{what}: no card {}",
                t.id
            ),
            _ => {}
        }
    }

    const IN_FLIGHT: [CardState; 7] = [
        CardState::Running,
        CardState::Checking,
        CardState::RedCheck,
        CardState::Judging,
        CardState::Queued,
        CardState::Merging,
        CardState::WaitingEnv,
    ];

    /// What the engine derives from the cards agrees with them, for scenarios that keep every card of
    /// their goals: milestone rows (a pinned test card is not in flight), goal totals, the M1 preview
    /// flag, the counters, the workers, the cards' goals and the items' targets. The engine started
    /// before every goal that runs in it, so none looks interrupted.
    #[track_caller]
    fn assert_agrees(st: &Snapshot, what: &str) {
        for c in &st.cards {
            assert!(
                st.goals.iter().any(|g| g.goal_id == c.goal_id),
                "{what}: {} without its goal",
                c.card_id
            );
        }
        for g in &st.goals {
            let cards = cards_of(st, &g.goal_id);
            let gid = &g.goal_id;
            if cards.is_empty() {
                assert!(
                    g.cards_total == 0 && g.cards_merged == 0 && !g.preview_ready,
                    "{what}: {gid} has no cards"
                );
                continue;
            }
            let rows: Vec<MilestoneRow> = [Milestone::M1, Milestone::M2, Milestone::M3]
                .into_iter()
                .map(|m| {
                    let mc: Vec<&&CardRow> =
                        cards.iter().filter(|c| c.milestone == Some(m)).collect();
                    let n =
                        |f: &dyn Fn(&CardRow) -> bool| mc.iter().filter(|c| f(c)).count() as i64;
                    MilestoneRow {
                        milestone: m,
                        total: mc.len() as i64,
                        merged: n(&|c| c.state == CardState::Merged),
                        running: n(&|c| IN_FLIGHT.contains(&c.state)),
                        held: n(&|c| c.state == CardState::Held),
                    }
                })
                .collect();
            assert_eq!(g.milestones, rows, "{what}: {gid} milestone rows");
            let merged = rows.iter().map(|r| r.merged).sum::<i64>();
            assert_eq!(
                (g.cards_total, g.cards_merged),
                (cards.len() as i64, merged),
                "{what}: {gid} totals"
            );
            assert_eq!(
                g.preview_ready,
                rows[0].total > 0 && rows[0].merged == rows[0].total,
                "{what}: {gid} preview_ready follows M1"
            );
            if matches!(g.phase, GoalPhase::Running | GoalPhase::Briefing) {
                assert!(
                    st.engine.started_at.is_some_and(|t| t <= g.started_at),
                    "{what}: {gid} started before the engine"
                );
            }
        }
        let count = |states: &[CardState]| {
            st.cards
                .iter()
                .filter(|c| states.contains(&c.state))
                .count() as i64
        };
        let c = &st.counters;
        assert_eq!(
            (c.running, c.judging, c.merge_queue, c.held, c.waiting_human),
            (
                count(&[CardState::Running]),
                count(&[CardState::Judging]),
                count(&[CardState::Queued, CardState::Merging]),
                count(&[CardState::Held]),
                st.todo.decide_now.len() as i64
            ),
            "{what}: counters"
        );
        assert!(
            (0..=count(&[CardState::Merged])).contains(&c.merged_today),
            "{what}: merged_today"
        );
        let workers: i64 = st
            .orchestration
            .workers_by_model
            .iter()
            .map(|w| w.running)
            .sum();
        assert_eq!(workers, c.running, "{what}: workers");
        for i in st.todo.decide_now.iter().chain(&st.todo.fyi) {
            if let Some(t) = &i.target {
                assert_target_exists(st, t, &format!("{what}: {}", i.item_id));
            }
        }
    }

    /// The screen-5 scenarios keep every card of their goals, so every state they show agrees with
    /// its cards (`assert_agrees`): the start, each moment of the script, and after each scripted
    /// response in file order.
    #[test]
    fn every_screen_5_state_agrees_with_its_cards() {
        let names: Vec<String> = scenario_names()
            .unwrap()
            .into_iter()
            .filter(|n| n.starts_with("s5_") || n.starts_with("brief_"))
            .collect();
        assert_eq!(names.len(), 12, "{names:?}");
        for name in names {
            let path = orch_mock::scenario_dir().join(format!("{name}.json"));
            let sc: orch_mock::Scenario =
                serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            let start = sc.snapshot.at;
            let mut st = sc.snapshot.clone();
            let step = |st: &Snapshot, at: f64, body: &UxEventBody| {
                let event = UxEvent {
                    run_id: st.run_id.clone(),
                    seq: st.seq + 1,
                    at,
                    body: body.clone(),
                };
                reduce(st, &event).unwrap_or_else(|e| panic!("{name}: {e}"))
            };
            assert_agrees(&st, &format!("{name} start"));
            for (i, s) in sc.script.iter().enumerate() {
                st = step(&st, start + s.after_s, &s.event);
                if sc.script.get(i + 1).is_none_or(|n| n.after_s != s.after_s) {
                    assert_agrees(&st, &format!("{name} at {}", s.after_s));
                }
            }
            for (i, r) in sc.responses.iter().enumerate() {
                for body in &r.events {
                    st = step(&st, st.at, body);
                }
                assert_agrees(&st, &format!("{name} after response {i}"));
            }
        }
    }

    /// A hillclimb tally (its key is a stand-in; only the args are read) agrees with the goal's M2
    /// cards: one build card per experiment, the adopted ones merged, the negative results ended
    /// with no merge (DESIGN.md §25.6 ML, §27.14 NEGATIVE_RESULT).
    #[track_caller]
    fn assert_tally_matches_m2(b: &Briefing, st: &Snapshot) {
        let gid = b.goal_id.as_deref().unwrap();
        let tally = &b
            .items
            .iter()
            .find(|i| i.kind == BriefItemKind::Other("hillclimb".into()))
            .expect("the hillclimb tally")
            .message;
        let experiments: Vec<&CardRow> = cards_of(st, gid)
            .into_iter()
            .filter(|c| c.milestone == Some(Milestone::M2) && c.kind == CardKind::Build)
            .collect();
        let adopted = experiments
            .iter()
            .filter(|c| c.state == CardState::Merged)
            .count() as i64;
        let n = experiments.len() as i64;
        assert_eq!(arg_int(tally, "experiments"), n, "one card per experiment");
        assert_eq!(arg_int(tally, "adopted"), adopted, "adopted ones merged");
        assert_eq!(
            arg_int(tally, "negative_results"),
            n - adopted,
            "a negative result leaves no merge"
        );
        assert!(n >= arg_int(tally, "min_experiments"), "minimum met");
    }

    #[test]
    fn every_briefing_follows_the_screen_5_rules() {
        for name in scenario_names().unwrap() {
            let mut mock = MockEngine::load(&name).unwrap();
            mock.play_to_end().unwrap();
            let st = mock.state().clone();
            if let Ok(v) = mock.query("briefings", &serde_json::Value::Null) {
                // `b` lists past briefings newest first (§26.6).
                let list: Vec<Briefing> = serde_json::from_value(v).unwrap();
                assert!(
                    list.windows(2).all(|w| w[0].period_to >= w[1].period_to),
                    "{name}: briefings newest first"
                );
            }
            for b in briefings_of(&mut mock) {
                let id = &b.briefing_id;
                match b.scope {
                    BriefingScope::GoalDone => {
                        // §27.10: the proof block is the last milestone's bundle; trusted_base only here.
                        let proof = b
                            .proof
                            .as_ref()
                            .unwrap_or_else(|| panic!("{name} {id}: proof"));
                        assert_eq!(proof.milestone, Milestone::M3, "{name} {id}");
                        assert_eq!(Some(&proof.goal_id), b.goal_id.as_ref(), "{name} {id}");
                        let tb = b
                            .trusted_base
                            .as_ref()
                            .unwrap_or_else(|| panic!("{name} {id}: trusted_base"));
                        // §25.6 entry: the briefing exists only when every required proof passed, and a
                        // flaky or unrun required proof is not a pass (§27.8 rules 10, 15).
                        for a in &proof.artifacts {
                            if a.required {
                                assert!(
                                    a.status == "pass" && !a.flaky,
                                    "{name} {id}: {}",
                                    a.artifact_id
                                );
                            }
                        }
                        // §27.6 proof order: proof_ready with the same bundle came before briefing_ready.
                        let ready = mock.sent().iter().position(|e| {
                            matches!(&e.body, UxEventBody::BriefingReady { briefing_id, .. } if briefing_id == id)
                        });
                        if let Some(ready) = ready {
                            let proof_at = mock.sent().iter().position(|e| {
                                matches!(&e.body, UxEventBody::ProofReady { bundle_id, milestone: Milestone::M3, .. }
                                    if *bundle_id == proof.bundle_id)
                            });
                            assert!(
                                proof_at.is_some_and(|p| p < ready),
                                "{name} {id}: proof_ready before briefing_ready"
                            );
                        }
                        let gid = b.goal_id.as_deref().unwrap();
                        let g = goal_row(&st, gid);
                        let cards = cards_of(&st, gid);
                        // §25.6 entry: every card ended (merged, or an experiment with no commit).
                        assert!(
                            cards.iter().all(|c| matches!(
                                c.state,
                                CardState::Merged | CardState::Cancelled
                            )),
                            "{name} {id}: every card ended"
                        );
                        // The result summary counts the goal's cards and merges, and its verify share.
                        assert_eq!(
                            (b.stats.cards_done, b.stats.cards_total, b.stats.merges),
                            (cards.len() as i64, g.cards_total, g.cards_merged),
                            "{name} {id}: stats"
                        );
                        assert_eq!(b.verify_share, g.verify_share, "{name} {id}");
                        // Hard-to-undo changes: exactly those of the goal's merged cards (U57).
                        let flagged: Vec<OneWayKind> = cards
                            .iter()
                            .filter(|c| c.state == CardState::Merged)
                            .flat_map(|c| c.one_way.clone())
                            .collect();
                        let listed: Vec<OneWayKind> = b.one_way.iter().map(|f| f.kind).collect();
                        assert_eq!(listed, flagged, "{name} {id}: hard-to-undo changes");
                        // The trusted base names the vendors whose models judged.
                        let mut judges: Vec<String> = Vec::new();
                        for m in b.stats.models.iter().filter(|m| m.verdicts > 0) {
                            if !judges.contains(&m.vendor) {
                                judges.push(m.vendor.clone());
                            }
                        }
                        assert_eq!(tb.judge_vendors, judges, "{name} {id}: judges");
                        // Review mode: a person took every change of the acceptance tests (§25.5 U54).
                        if g.approval_mode == ApprovalMode::ReviewImportant {
                            assert!(
                                b.amendments.iter().all(|a| a.decided_by == "human"),
                                "{name} {id}: decided by a person in review mode"
                            );
                        }
                        // The landing block and keys follow the goal's phase (§25.0, §25.6, U31).
                        let landing = b.landing.as_ref().unwrap();
                        let applies = b
                            .actions
                            .iter()
                            .filter(|s| s.action == Some(ActionKind::LandingApply))
                            .count();
                        let copies: Vec<&Vec<String>> = b
                            .actions
                            .iter()
                            .filter_map(|s| s.copy.as_ref().map(|c| &c.argv))
                            .collect();
                        match g.phase {
                            GoalPhase::Landed => {
                                let want = format!("refs/heads/orch/{gid}");
                                assert_eq!(
                                    (landing.state, landing.r#ref.as_deref(), applies),
                                    (LandingStateKind::Landed, Some(want.as_str()), 0),
                                    "{name} {id}: landed"
                                );
                                let switch = format!("orch/{gid}");
                                assert_eq!(
                                    copies,
                                    [&vec!["git".to_owned(), "switch".to_owned(), switch]],
                                    "{name} {id}: the switch command to copy"
                                );
                            }
                            GoalPhase::Briefing => {
                                assert_eq!(
                                    (landing.target, landing.state),
                                    (g.landing_target, LandingStateKind::NotLanded),
                                    "{name} {id}"
                                );
                                let two = specs_with_key(&b.actions, "2");
                                assert!(
                                    applies == 1
                                        && two.len() == 1
                                        && two[0].action == Some(ActionKind::LandingApply),
                                    "{name} {id}: 2 lands"
                                );
                                assert!(copies.is_empty(), "{name} {id}");
                            }
                            other => panic!("{name} {id}: goal in {other:?}"),
                        }
                        if g.playbook == PlaybookKind::Hillclimb {
                            assert_tally_matches_m2(&b, &st);
                        }
                    }
                    _ => {
                        // §26.6: away and morning cover every goal; the trusted base is goal-done only.
                        assert!(b.goal_id.is_none(), "{name} {id}");
                        assert!(b.trusted_base.is_none(), "{name} {id}");
                        assert!(b.landing.is_none() && b.outputs.is_empty(), "{name} {id}");
                        // What happened in the period: its proof, its merges and their flags.
                        if let Some(p) = &b.proof {
                            assert!(
                                (b.period_from..=b.period_to).contains(&p.created_at),
                                "{name} {id}: a proof of the period"
                            );
                        }
                        let merged: Vec<&CardRow> = st
                            .cards
                            .iter()
                            .filter(|c| c.state == CardState::Merged)
                            .collect();
                        assert!(b.stats.merges <= merged.len() as i64, "{name} {id}: merges");
                        for f in &b.one_way {
                            assert!(
                                merged.iter().any(|c| c.one_way.contains(&f.kind)),
                                "{name} {id}: {:?} on a merged card",
                                f.kind
                            );
                        }
                        for i in &b.items {
                            if let Some(t) = &i.target {
                                assert_target_exists(&st, t, &format!("{name} {id}"));
                            }
                        }
                    }
                }
                if let Some(p) = &b.proof {
                    for a in &p.artifacts {
                        assert_eq!(a.sha, p.sha, "{name} {id}: proof made on the bundle's tree");
                        if a.flaky {
                            assert_ne!(
                                a.status, "pass",
                                "{name} {id}: a flaky proof is not a pass"
                            );
                        }
                    }
                }
                for a in &b.amendments {
                    if a.kind == "weaken" {
                        assert_eq!(
                            a.decided_by, "human",
                            "{name} {id}: weakening is never automatic"
                        );
                    }
                }
                for s in &b.actions {
                    assert!(
                        !HOME_KEYS.contains(&s.key.as_str()),
                        "{name} {id}: key {}",
                        s.key
                    );
                    assert!(!s.human_only || s.needs_confirm, "{name} {id}");
                }
            }
        }
    }

    #[test]
    fn s5_web_opens_only_on_request_with_the_proof_inline_and_the_diff_one_key_away() {
        let mut mock = MockEngine::load("s5_web").unwrap();
        let start = mock.snapshot().unwrap();
        assert_eq!(goal_row(&start, "G3").phase, GoalPhase::Running);
        // The M3 proof is announced first; the briefing follows it (§25.6 entry, §27.6 proof order).
        mock.advance(30.0).unwrap();
        assert_eq!(goal_row(mock.state(), "G3").phase, GoalPhase::Running);
        assert_eq!(mock.state().unread_briefings, 0);
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        let g = goal_row(&st, "G3");
        assert_eq!(g.phase, GoalPhase::Briefing);
        assert_eq!(g.briefing_id.as_deref(), Some("B7"));
        assert_eq!(st.unread_briefings, 1);
        // Not a modal: a banner and the newest 'for your information' item; nothing to decide.
        assert!(st.banners.iter().any(|b| b.banner_id == "briefing:B7"));
        assert!(st.todo.decide_now.is_empty());
        let newest = newest_fyi(&st);
        assert_eq!(newest.kind, TodoKind::BriefingUnread);
        assert_eq!(newest.target.as_ref().unwrap().id, "B7");
        assert_eq!(newest.actions[0].query.as_deref(), Some("briefing"));
        // Review mode: the goal waits for the landing confirm, also as a landing item (§25.0, §26.4).
        let pending = st
            .todo
            .fyi
            .iter()
            .find(|i| i.item_id == "landing_pending:G3")
            .unwrap();
        assert_eq!(pending.actions[0].action, Some(ActionKind::LandingApply));

        let b = briefing_of(&mut mock);
        assert_eq!(
            (b.scope, b.goal_id.as_deref()),
            (BriefingScope::GoalDone, Some("G3"))
        );
        // The proof bundle and the hard-to-undo change are in the briefing; the diff is only a query.
        let proof = b.proof.as_ref().unwrap();
        let announced = sent_at(&mock, |e| matches!(e, UxEventBody::ProofReady { .. }));
        let ready = sent_at(&mock, |e| matches!(e, UxEventBody::BriefingReady { .. }));
        assert!(announced < ready);
        match &mock.sent()[announced].body {
            UxEventBody::ProofReady { bundle_id, .. } => assert_eq!(bundle_id, &proof.bundle_id),
            _ => unreachable!(),
        }
        let one_way: Vec<OneWayKind> = b.one_way.iter().map(|f| f.kind).collect();
        let flagged: Vec<OneWayKind> = st.cards.iter().flat_map(|c| c.one_way.clone()).collect();
        assert_eq!(
            one_way, flagged,
            "every merged hard-to-undo change is listed"
        );
        let diff: DiffView = query_as(&mut mock, "diff");
        assert!(!diff.files.is_empty());
        // Quick check for the web: command, local URL, smoke result (§25.6 table).
        match &b.outputs[..] {
            [OutputBlock::WebBlock(w)] => {
                assert!(w.url.starts_with("http://127.0.0.1:") && w.smoke_ok);
                assert_eq!(w.run.argv, ["npm", "run", "dev"]);
            }
            other => panic!("{other:?}"),
        }
        let landing = b.landing.as_ref().unwrap();
        assert_eq!(
            (landing.target, landing.state),
            (g.landing_target, LandingStateKind::NotLanded)
        );
        // The last merge, the goal's end-to-end acceptance card, is the one 4 undoes.
        let (merge_id, card_id, _) = last_merge(&mock);
        assert_eq!(b.undo_merge_id.as_ref(), Some(&merge_id));
        let last = st.cards.iter().find(|c| c.card_id == card_id).unwrap();
        assert_eq!(
            (last.kind, last.milestone),
            (CardKind::Test, Some(Milestone::M3))
        );
        // 2 land, 3 next feature goal, 4 undo (§25.6 footer).
        let key = |k: &str| {
            let s = specs_with_key(&b.actions, k);
            assert_eq!(s.len(), 1, "key {k}");
            s[0].clone()
        };
        let land = key("2");
        assert_eq!(land.action, Some(ActionKind::LandingApply));
        assert!(land.needs_confirm && !land.human_only);
        assert_eq!(key("3").action, Some(ActionKind::GoalFollowup));
        let undo = key("4");
        assert_eq!(undo.action, Some(ActionKind::UndoLastMerge));
        assert!(undo.needs_confirm && undo.destructive && !undo.human_only);

        let read = ActionParams::BriefingMarkRead {
            briefing_id: "B7".into(),
        };
        assert_eq!(
            act_ok(&mut mock, "r", ActionKind::BriefingMarkRead, read),
            ActionStatus::Done
        );
        assert!(!fyi_has(mock.state(), "briefing_unread:B7"));
        let banner = mock
            .state()
            .banners
            .iter()
            .find(|x| x.banner_id == "briefing:B7")
            .unwrap();
        assert!(
            banner.expires_at.is_some_and(|t| t <= mock.now()),
            "read: the banner goes"
        );
        let next = mock
            .act(&request(
                "n",
                ActionKind::GoalFollowup,
                None,
                ActionParams::GoalFollowup {
                    goal_id: "G3".into(),
                },
            ))
            .unwrap();
        assert_eq!(
            (next.status, next.result),
            (
                ActionStatus::Accepted,
                Some(ActionResult::Goal {
                    goal_id: "G4".into()
                })
            )
        );
        let st = mock.state();
        let g4 = goal_row(st, "G4");
        assert_eq!(
            (g4.phase, g4.repo_id.as_str()),
            (GoalPhase::Intake, "R1"),
            "screen 0 for the same repository"
        );
        assert!(g4.started_at <= mock.now(), "made by this request");
        assert_eq!(st.phase0[0].folder.kind, FolderKind::Git);
        all_used(&mock);
    }

    #[test]
    fn s5_proof_web_opens_the_screenshot_by_id_and_reads_the_state_chart_as_text() {
        let mut mock = MockEngine::load("s5_proof_web").unwrap();
        mock.play_to_end().unwrap();
        let b = briefing_of(&mut mock);
        let proof = b.proof.clone().unwrap();
        let whole: ProofBundle = query_as(&mut mock, "proof");
        assert_eq!(whole, proof, "the proof query gives the briefing's bundle");
        let shot = artifact_of(&proof, ProofKind::Screenshot);
        let chart = artifact_of(&proof, ProofKind::StateChart);
        assert!(shot.required && shot.status == "pass");
        // Unexercised transitions are a note: the chart passes and the goal still has its briefing.
        assert_eq!(
            proof.unexercised_transitions,
            ["loading->error", "results->empty"]
        );
        assert!(!chart.required && chart.status == "pass" && chart.proof_id.is_none());
        // o on the state chart, a text kind, sends no action: its Mermaid source comes from the
        // proof_text query into a read-only overlay (§26.11, §27.10).
        let text: DisplayText = query_as(&mut mock, "proof_text");
        assert_eq!(text.origin, TextOrigin::Engine);
        assert!(text.text.starts_with("stateDiagram-v2"));
        for t in &proof.unexercised_transitions {
            let (from, to) = t.split_once("->").unwrap();
            assert!(text.text.contains(&format!("{from} --> {to}")), "{t}");
        }
        // The engine gives paths only for pictures in the goal's proofs folder (§27.5 proof_open):
        // every proof_open the scenario answers names a picture of the bundle.
        let path = orch_mock::scenario_dir().join("s5_proof_web.json");
        let sc: orch_mock::Scenario =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let mut opened = 0;
        for r in sc
            .responses
            .iter()
            .filter(|r| r.when.action == ActionKind::ProofOpen)
        {
            let id = r.when.params.as_ref().unwrap()["artifact_id"]
                .as_str()
                .unwrap();
            let a = proof
                .artifacts
                .iter()
                .find(|a| a.artifact_id == id)
                .unwrap();
            let file = a.file.as_deref().unwrap();
            assert!(
                a.kind == ProofKind::Screenshot
                    && file.starts_with("proofs/G3/")
                    && (file.ends_with(".png") || file.ends_with(".jpg")),
                "proof_open answers a picture only: {id}"
            );
            opened += 1;
        }
        assert_eq!(opened, 1);
        // o on the picture: proof_open carries only the artifact id and gets a file in the state folder.
        let r = mock
            .act(&request(
                "o1",
                ActionKind::ProofOpen,
                None,
                ActionParams::ProofOpen {
                    artifact_id: shot.artifact_id.clone(),
                },
            ))
            .unwrap();
        assert_eq!(r.status, ActionStatus::Done);
        let Some(ActionResult::ProofFilePath { path }) = r.result else {
            panic!("{:?}", r.result)
        };
        assert!(path.ends_with(shot.file.as_deref().unwrap()));
        all_used(&mock);
    }

    #[test]
    fn s5_trusted_base_lists_engine_facts_and_puts_the_human_weakening_first() {
        let mut mock = MockEngine::load("s5_trusted_base").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        let b = briefing_of(&mut mock);
        let tb = b.trusted_base.as_ref().unwrap();
        assert!(tb.acceptance_count > 0 && !tb.acceptance_ref.is_empty());
        let mut checks = tb.checks.clone();
        checks.sort();
        checks.dedup();
        assert_eq!(checks.len(), tb.checks.len(), "checks that ran, once each");
        assert!(!tb.stubs_assumptions.is_empty());
        // What changed from the request: everything, the weakening first; in review mode a person
        // took each replan (§25.5 U54).
        let kinds: Vec<(&str, &str)> = b
            .amendments
            .iter()
            .map(|a| (a.kind.as_str(), a.decided_by.as_str()))
            .collect();
        assert_eq!(kinds, [("weaken", "human"), ("neutral", "human")]);
        for a in &b.amendments {
            assert!(
                !a.tests.is_empty() && !a.evidence.is_empty(),
                "{}",
                a.card_id
            );
            // The change came with a replan: a plan card of this goal that merged.
            let plan = st.cards.iter().find(|c| c.card_id == a.card_id).unwrap();
            assert_eq!(
                (plan.goal_id.as_str(), plan.kind, plan.state),
                ("G3", CardKind::Plan, CardState::Merged),
                "{}",
                a.card_id
            );
            for t in &a.evidence {
                assert_target_exists(&st, t, &a.card_id);
            }
        }
        // Idle rules are only shown: no briefing action touches rules.
        assert_eq!(b.idle_rules, ["ruff:B006", "judge:comment_flood"]);
        for s in &b.actions {
            assert!(matches!(
                s.action,
                Some(
                    ActionKind::LandingApply | ActionKind::GoalFollowup | ActionKind::UndoLastMerge
                )
            ));
        }
        // A flaky proof and one that did not run are optional and neither counts as a pass.
        let proof = b.proof.as_ref().unwrap();
        let flaky: Vec<&ProofArtifact> = proof.artifacts.iter().filter(|a| a.flaky).collect();
        let not_run: Vec<&ProofArtifact> = proof
            .artifacts
            .iter()
            .filter(|a| a.status == "skipped")
            .collect();
        assert_eq!((flaky.len(), not_run.len()), (1, 1));
        for a in flaky.iter().chain(&not_run) {
            assert!(!a.required && a.status != "pass", "{}", a.artifact_id);
        }
        assert!(mock.requests().is_empty());
    }

    #[test]
    fn s5_lesson_suggest_turns_a_repeated_mistake_into_a_gardening_goal() {
        let mut mock = MockEngine::load("s5_lesson_suggest").unwrap();
        // Found while the goal ran: the item is there before the last card merges.
        let start = mock.state().clone();
        let item = start
            .todo
            .fyi
            .iter()
            .find(|i| i.item_id == "lesson_suggest:N3")
            .unwrap()
            .clone();
        assert!(item.created_at > goal_row(&start, "G3").started_at && item.created_at < start.at);
        let keys: Vec<(&str, Option<ActionKind>, Option<&str>)> = item
            .actions
            .iter()
            .map(|s| (s.key.as_str(), s.action, s.query.as_deref()))
            .collect();
        assert_eq!(
            keys,
            [
                ("enter", Some(ActionKind::LessonAccept), None),
                ("x", Some(ActionKind::LessonDismiss), None),
                ("d", None, Some("lesson")),
            ]
        );
        assert!(
            item.actions
                .iter()
                .all(|s| !s.human_only && !s.needs_confirm)
        );
        mock.play_to_end().unwrap();
        let suggested = |id: &'static str| move |e: &UxEventBody| matches!(e, UxEventBody::LessonSuggested { lesson_id } if lesson_id == id);
        let ready = sent_at(&mock, |e| matches!(e, UxEventBody::BriefingReady { .. }));
        assert!(
            sent_at(&mock, suggested("N4")) > ready,
            "setup: after the first briefing"
        );

        let b = briefing_of(&mut mock);
        let [l] = &b.lessons[..] else {
            panic!("{:?}", b.lessons)
        };
        assert_eq!(
            (l.lesson_id.as_str(), l.source.as_str(), l.state.as_str()),
            ("N3", "recurrence", "suggested")
        );
        // The same signature on two of the goal's cards.
        let mut cards: Vec<&str> = l
            .evidence
            .iter()
            .filter(|t| t.kind == ids::Kind::Card)
            .map(|t| t.id.as_str())
            .collect();
        cards.dedup();
        assert!(
            l.occurrences >= 2 && cards.len() >= 2,
            "the same signature on two cards"
        );
        for c in &cards {
            assert_eq!(
                mock.state()
                    .cards
                    .iter()
                    .find(|x| x.card_id == *c)
                    .map(|x| x.goal_id.as_str()),
                Some("G3"),
                "{c}"
            );
        }
        assert_eq!(l.guard_kind, GuardKind::LintRule);
        let one: LessonCandidate = query_as(&mut mock, "lesson");
        assert_eq!(&one, l);
        let all: Vec<LessonCandidate> = query_as(&mut mock, "lessons");
        let setup = all.iter().find(|c| c.source == "setup").unwrap();
        assert!(setup.occurrences == 0 && setup.signature.starts_with("guardrail_missing:"));
        assert!(!b.lessons.iter().any(|c| c.lesson_id == setup.lesson_id));

        let accept = mock
            .act(&request(
                "a",
                ActionKind::LessonAccept,
                None,
                ActionParams::LessonAccept {
                    lesson_id: "N3".into(),
                },
            ))
            .unwrap();
        assert_eq!(accept.status, ActionStatus::Accepted);
        let Some(ActionResult::Goal { goal_id }) = accept.result else {
            panic!("{:?}", accept.result)
        };
        let st = mock.state();
        let g = goal_row(st, &goal_id);
        assert_eq!(
            (g.playbook, g.phase, g.repo_id.as_str()),
            (PlaybookKind::Gardening, GoalPhase::Preparing, "R1")
        );
        assert!(g.started_at <= mock.now(), "made by this Enter");
        // That Enter is the blueprint's confirmation: no questions, confirmed by the person.
        let s = st.phase0.iter().find(|s| s.goal_id == goal_id).unwrap();
        assert!(s.questions.is_empty());
        let confirmed = s.blueprint.as_ref().unwrap().confirmed.as_ref().unwrap();
        assert!(confirmed.by == "human" && confirmed.at <= mock.now());
        assert!(!fyi_has(st, "lesson_suggest:N3"));
        let dismiss = ActionParams::LessonDismiss {
            lesson_id: setup.lesson_id.clone(),
        };
        assert_eq!(
            act_ok(&mut mock, "x", ActionKind::LessonDismiss, dismiss),
            ActionStatus::Done
        );
        assert!(!fyi_has(mock.state(), "lesson_suggest:N4"));
        all_used(&mock);
    }

    #[test]
    fn s5_landing_branch_asks_one_ordinary_confirm_then_lands_on_the_orch_branch() {
        let mut mock = MockEngine::load("s5_landing_branch").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        assert_eq!(goal_row(&st, "G3").phase, GoalPhase::Briefing);
        let pending = st
            .todo
            .fyi
            .iter()
            .find(|i| i.kind == TodoKind::LandingPending)
            .unwrap();
        let enter = &pending.actions[0];
        assert_eq!(enter.action, Some(ActionKind::LandingApply));
        assert!(enter.needs_confirm && !enter.human_only);
        let b = briefing_of(&mut mock);
        let landing = b.landing.as_ref().unwrap();
        assert_eq!(
            (landing.target, landing.state),
            (
                goal_row(&st, "G3").landing_target,
                LandingStateKind::NotLanded
            )
        );
        let apply = request(
            "l",
            ActionKind::LandingApply,
            None,
            ActionParams::LandingApply {
                goal_id: "G3".into(),
                target: LandingTarget::Branch,
            },
        );
        let r = mock.act(&apply).unwrap();
        assert_eq!(r.status, ActionStatus::NeedsConfirm);
        let ch = r.challenge.unwrap();
        assert!(!ch.human_only, "an ordinary Enter modal");
        assert_eq!(ch.op, ActionKind::LandingApply);
        assert_eq!(
            arg_int(&ch.op_label, "commits"),
            b.stats.merges,
            "the modal shows how many commits land"
        );
        assert_eq!(mock.state().seq, st.seq, "nothing happens before Enter");
        assert_eq!(
            mock.act(&confirm_of("c", &ch)).unwrap().status,
            ActionStatus::Accepted
        );
        assert_eq!(
            landings_after(&mock, st.seq),
            [
                (1, LandingTarget::Branch, LandingStateKind::Landing),
                (1, LandingTarget::Branch, LandingStateKind::Landed),
            ]
        );
        assert_eq!(goal_row(mock.state(), "G3").phase, GoalPhase::Landed);
        assert!(!fyi_has(mock.state(), "landing_pending:G3"));
        all_used(&mock);
    }

    #[test]
    fn s5_landing_main_refused_dirty_falls_back_to_the_branch_and_says_why() {
        let mut mock = MockEngine::load("s5_landing_main_refused_dirty").unwrap();
        mock.play_to_end().unwrap();
        let folder: FolderInfo = query_as(&mut mock, "folder");
        assert_eq!(folder.default_branch.as_deref(), Some("main"));
        let dirty = folder.dirty_files.unwrap();
        assert!(dirty > 0, "uncommitted files on the person's main");
        let st = mock.state().clone();
        assert_eq!(goal_row(&st, "G3").landing_target, LandingTarget::Main);
        assert!(fyi_has(&st, "landing_pending:G3"));
        let apply = request(
            "l",
            ActionKind::LandingApply,
            None,
            ActionParams::LandingApply {
                goal_id: "G3".into(),
                target: LandingTarget::Main,
            },
        );
        let r = mock.act(&apply).unwrap();
        let ch = r.challenge.unwrap();
        assert!(r.status == ActionStatus::NeedsConfirm && !ch.human_only);
        assert_eq!(
            mock.act(&confirm_of("c", &ch)).unwrap().status,
            ActionStatus::Accepted
        );
        // Fast-forward only: a dirty main is refused and the same apply lands on the branch.
        use LandingStateKind as S;
        use LandingTarget as T;
        assert_eq!(
            landings_after(&mock, st.seq),
            [
                (1, T::Main, S::Landing),
                (1, T::Main, S::Failed),
                (2, T::Branch, S::Landing),
                (2, T::Branch, S::Landed),
            ]
        );
        let why = mock
            .state()
            .banners
            .iter()
            .find(|b| b.banner_id == "landing:G3")
            .unwrap();
        assert_eq!(
            arg_int(&why.message, "dirty_files"),
            dirty,
            "the reason shown"
        );
        assert_eq!(
            why.message.args.get("fallback"),
            Some(&Scalar::Str("orch/G3".into()))
        );
        assert_eq!(goal_row(mock.state(), "G3").phase, GoalPhase::Landed);
        assert!(!fyi_has(mock.state(), "landing_pending:G3"));
        all_used(&mock);
    }

    #[test]
    fn s5_undo_reverts_the_last_card_once_and_holds_it_without_a_strike() {
        let mut mock = MockEngine::load("s5_undo").unwrap();
        mock.play_to_end().unwrap();
        let b = briefing_of(&mut mock);
        let (merge_id, card_id, short_sha) = last_merge(&mock);
        assert_eq!(b.undo_merge_id.as_ref(), Some(&merge_id));
        // 4: (1) the last card, (2) the whole goal; both an ordinary confirm (§25.6, U32).
        let four: Vec<Option<ActionKind>> = specs_with_key(&b.actions, "4")
            .iter()
            .map(|s| s.action)
            .collect();
        assert_eq!(
            four,
            [Some(ActionKind::UndoLastMerge), Some(ActionKind::UndoGoal)]
        );
        for s in specs_with_key(&b.actions, "4") {
            assert!(s.needs_confirm && s.destructive && !s.human_only);
        }
        let merged_before = goal_row(mock.state(), "G3").cards_merged;
        let seq = mock.state().seq;
        let mut undo = request(
            "u",
            ActionKind::UndoLastMerge,
            None,
            ActionParams::UndoLastMerge {
                goal_id: Some("G3".into()),
                repo_id: None,
            },
        );
        undo.expect.merge_id = b.undo_merge_id.clone();
        let r = mock.act(&undo).unwrap();
        assert_eq!(r.status, ActionStatus::NeedsConfirm);
        let ch = r.challenge.unwrap();
        assert!(!ch.human_only && ch.op == ActionKind::UndoLastMerge);
        assert_eq!(
            mock.act(&confirm_of("c", &ch)).unwrap().status,
            ActionStatus::Accepted
        );
        let undos: Vec<(String, String)> = mock
            .sent()
            .iter()
            .filter(|e| e.seq > seq)
            .filter_map(|e| match &e.body {
                UxEventBody::Undo {
                    merge_id, state, ..
                } => Some((merge_id.clone(), state.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            undos,
            [
                (merge_id.clone(), "queued".to_owned()),
                (merge_id.clone(), "done".to_owned())
            ]
        );
        let st = mock.state().clone();
        let c = st.cards.iter().find(|c| c.card_id == card_id).unwrap();
        let hold = c.hold.as_ref().unwrap();
        assert_eq!(
            (c.state, hold.hold_kind, hold.strikes),
            (CardState::Held, HoldKind::HumanUndo, 0),
            "not a lineage failure"
        );
        assert_eq!(goal_row(&st, "G3").cards_merged, merged_before - 1);
        let item = st
            .todo
            .decide_now
            .iter()
            .find(|i| i.kind == TodoKind::Unhold)
            .unwrap();
        assert_eq!(item.target.as_ref().unwrap().id, card_id);
        assert_eq!(item.actions[0].query.as_deref(), Some("diagnosis"));
        // Enter: the three-tab diagnosis of this hold (§25.6: the person picks a hint or skips).
        let diag: FailureDiagnosis = query_as(&mut mock, "diagnosis");
        assert_eq!(
            (
                diag.card_id.as_str(),
                diag.lineage_id.as_str(),
                diag.hold_kind,
                diag.strikes
            ),
            (
                card_id.as_str(),
                c.lineage_id.as_str(),
                HoldKind::HumanUndo,
                0
            )
        );
        // Not a failure: the attempt behind the merge passed its checks and its judge, and the change
        // shown is the one reverted.
        let a = diag.attempts.last().unwrap();
        assert_eq!(
            (a.outcome, a.verdict, a.failed_tests.len()),
            (Outcome::Succeeded, Some(VerdictValue::Pass), 0)
        );
        assert_eq!(diag.diff.head_short, short_sha);
        assert!(
            diag.premise_report.is_none()
                && diag.same_gate.is_none()
                && diag.recommended_route.is_none()
        );
        // Only 1 hint (lifting a human_undo hold is human-only, §27.5) and 3 skip (ordinary confirm).
        let menu: Vec<(&str, Option<ActionKind>, bool, bool)> = diag
            .actions
            .iter()
            .map(|s| (s.key.as_str(), s.action, s.human_only, s.needs_confirm))
            .collect();
        assert_eq!(
            menu,
            [
                ("1", Some(ActionKind::HoldRetryHint), true, true),
                ("3", Some(ActionKind::HoldSkipCard), false, true),
            ]
        );
        // One step only: the same merge cannot be undone again.
        undo.request_id = "u2".into();
        assert_eq!(mock.act(&undo).unwrap().status, ActionStatus::Stale);
        all_used(&mock);
    }

    #[test]
    fn s5_ml_auto_lands_by_itself_and_keeps_the_weak_isolation_badge() {
        let mut mock = MockEngine::load("s5_ml").unwrap();
        let g = goal_row(mock.state(), "G2");
        assert_eq!(
            (g.approval_mode, g.metric_scoring),
            (ApprovalMode::Auto, Some(MetricScoring::Local))
        );
        mock.play_to_end().unwrap();
        assert!(mock.requests().is_empty(), "nobody pressed a key");
        let ready = sent_at(&mock, |e| matches!(e, UxEventBody::BriefingReady { .. }));
        let landed = sent_at(&mock, |e| {
            matches!(
                e,
                UxEventBody::Landing {
                    state: LandingStateKind::Landed,
                    ..
                }
            )
        });
        assert!(
            landed < ready,
            "Auto lands before screen 5 shows the result"
        );
        assert_eq!(
            landings_after(&mock, 0),
            [
                (1, LandingTarget::Branch, LandingStateKind::Landing),
                (1, LandingTarget::Branch, LandingStateKind::Landed),
            ]
        );
        let st = mock.state().clone();
        let g = goal_row(&st, "G2");
        assert_eq!(
            (g.phase, g.metric_scoring),
            (GoalPhase::Landed, Some(MetricScoring::Local))
        );
        // Auto: no landing item.
        assert!(
            !st.todo
                .fyi
                .iter()
                .any(|i| i.kind == TodoKind::LandingPending)
        );
        let b = briefing_of(&mut mock);
        let landing = b.landing.as_ref().unwrap();
        assert_eq!(
            (landing.state, landing.r#ref.as_deref()),
            (LandingStateKind::Landed, Some("refs/heads/orch/G2"))
        );
        assert!(
            !b.actions
                .iter()
                .any(|s| s.action == Some(ActionKind::LandingApply))
        );
        // U31: the switch command to copy, as a structured command.
        let copies: Vec<&CommandSpec> = b.actions.iter().filter_map(|s| s.copy.as_ref()).collect();
        let [switch] = &copies[..] else {
            panic!("{copies:?}")
        };
        assert_eq!(switch.argv, ["git", "switch", "orch/G2"]);
        let proof = b.proof.as_ref().unwrap();
        let metric = artifact_of(proof, ProofKind::Metric)
            .metric
            .clone()
            .unwrap();
        assert_eq!(metric.fold, "confirm");
        assert!(metric.value - metric.baseline.unwrap() > metric.noise_band);
        let [OutputBlock::MlBlock(ml)] = &b.outputs[..] else {
            panic!("{:?}", b.outputs)
        };
        assert_eq!(
            (ml.metric_name.as_str(), ml.score_mean, ml.baseline),
            (metric.name.as_str(), metric.value, metric.baseline)
        );
        assert!(ml.seeds >= 2, "mean and seed spread");
        assert_eq!(
            (ml.submission_path.as_ref(), ml.submission_ok),
            (None, None),
            "not a competition"
        );
        assert_eq!(
            required_kinds(proof),
            [ProofKind::Metric, ProofKind::LimitCheck],
            "hillclimb's required proofs"
        );
        // Negative results leave no commit: the merges are fewer than the cards that ended.
        assert_tally_matches_m2(&b, &st);
        assert!(b.stats.merges < b.stats.cards_done);
    }

    #[test]
    fn s5_proof_ml_shows_the_confirm_fold_metric_beyond_noise_and_the_submission_limits() {
        let mut mock = MockEngine::load("s5_proof_ml").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        assert_eq!(
            goal_row(&st, "G5").metric_scoring,
            Some(MetricScoring::Docker)
        );
        let b = briefing_of(&mut mock);
        let proof = b.proof.clone().unwrap();
        assert_eq!(query_as::<ProofBundle>(&mut mock, "proof"), proof);
        assert_eq!(
            required_kinds(&proof),
            [ProofKind::Metric, ProofKind::LimitCheck]
        );
        let metric = artifact_of(&proof, ProofKind::Metric)
            .metric
            .clone()
            .unwrap();
        assert_eq!(metric.fold, "confirm", "the confirm fold only at M3");
        let gain = metric.value - metric.baseline.unwrap();
        assert!(
            gain > metric.noise_band,
            "beyond the noise band: an improvement"
        );
        let [OutputBlock::MlBlock(ml)] = &b.outputs[..] else {
            panic!("{:?}", b.outputs)
        };
        assert_eq!(
            (ml.score_mean, ml.baseline),
            (metric.value, metric.baseline)
        );
        assert_eq!(
            (ml.submission_path.as_deref(), ml.submission_ok),
            (Some("submission.csv"), Some(true))
        );
        let limits = &artifact_of(&proof, ProofKind::LimitCheck).title;
        assert!(arg_int(limits, "runtime_s") <= arg_int(limits, "runtime_limit_s"));
        assert!(arg_int(limits, "memory_mib") <= arg_int(limits, "memory_limit_mib"));
        assert!(arg_int(limits, "submissions_left") >= 1);
        assert_eq!(limits.args.get("format_ok"), Some(&Scalar::Bool(true)));
        assert_eq!(
            limits.args.get("file"),
            Some(&Scalar::Str("submission.csv".into()))
        );
        assert_tally_matches_m2(&b, &st);
        let transcript: DisplayText = query_as(&mut mock, "proof_text");
        assert!(transcript.origin == TextOrigin::Worker && transcript.tainted);
    }

    #[test]
    fn s5_proof_cli_gives_every_transcript_a_copyable_command_and_tainted_output() {
        let mut mock = MockEngine::load("s5_proof_cli").unwrap();
        mock.play_to_end().unwrap();
        let b = briefing_of(&mut mock);
        let proof = b.proof.clone().unwrap();
        assert_eq!(query_as::<ProofBundle>(&mut mock, "proof"), proof);
        for a in &proof.artifacts {
            assert_eq!(a.kind, ProofKind::CliTranscript);
            let c = a.command.as_ref().unwrap();
            assert!(!c.argv.is_empty() && c.display == c.argv.join(" "));
            let out = a.excerpt.as_ref().unwrap();
            assert!(
                out.origin == TextOrigin::Worker && out.tainted,
                "{}",
                a.artifact_id
            );
            assert!(!a.flaky, "both runs agreed");
            let file = a.file.as_deref().unwrap();
            assert!(
                !file.ends_with(".png") && !file.ends_with(".jpg"),
                "text, never opened"
            );
            if a.required {
                assert_eq!(
                    (a.path, a.status.as_str()),
                    (Some(ProofPath::Success), "pass")
                );
            }
        }
        let paths: Vec<Option<ProofPath>> = proof.artifacts.iter().map(|a| a.path).collect();
        assert!(
            paths.contains(&Some(ProofPath::Error)),
            "the error path is shown too"
        );
        let [OutputBlock::CliBlock(cli)] = &b.outputs[..] else {
            panic!("{:?}", b.outputs)
        };
        assert!(
            proof
                .artifacts
                .iter()
                .any(|a| a.command.as_ref() == Some(&cli.run))
        );
        let transcript: DisplayText = query_as(&mut mock, "proof_text");
        assert!(transcript.origin == TextOrigin::Worker && transcript.tainted);
    }

    #[test]
    fn brief_away_is_a_banner_and_lists_what_happened_while_away() {
        let mut mock = MockEngine::load("brief_away").unwrap();
        let start = mock.snapshot().unwrap();
        assert!(start.banners.is_empty() && start.unread_briefings == 0);
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        assert!(st.banners.iter().any(|b| b.kind == "away"));
        assert_eq!(st.unread_briefings, 1);
        assert_eq!(st.todo, start.todo, "a banner, not a new item or a modal");
        let b = briefing_of(&mut mock);
        let list: Vec<Briefing> = query_as(&mut mock, "briefings");
        assert_eq!(list[0], b, "b lists the newest first");
        // The older goal-done briefing is of a goal the snapshot still has, landed.
        let done = list
            .iter()
            .find(|x| x.scope == BriefingScope::GoalDone)
            .unwrap();
        let g = goal_row(&st, done.goal_id.as_deref().unwrap());
        assert_eq!(
            (g.phase, g.briefing_id.as_deref()),
            (GoalPhase::Landed, Some(done.briefing_id.as_str()))
        );
        assert_eq!(b.scope, BriefingScope::Away);
        assert!(
            b.period_to - b.period_from >= 1800.0,
            "more than 30 minutes"
        );
        // Merges of the period are today's too.
        assert!(st.counters.merged_today >= b.stats.merges);
        // The 1 button goes to the most urgent blocking item.
        let first = &b.items[0];
        assert_eq!(first.kind, BriefItemKind::Todo(TodoKind::Unhold));
        assert_eq!(first.target, most_urgent(&st).target);
        let kinds: Vec<&BriefItemKind> = b.items.iter().map(|i| &i.kind).collect();
        for k in [
            TodoKind::M1Preview,
            TodoKind::ProofFailed,
            TodoKind::LessonSuggest,
        ] {
            assert!(kinds.contains(&&BriefItemKind::Todo(k)), "{k:?}");
        }
        let lesson = b
            .items
            .iter()
            .find(|i| i.kind == BriefItemKind::Todo(TodoKind::LessonSuggest))
            .unwrap();
        assert_eq!(
            lesson.target.as_ref().map(|t| t.id.as_str()),
            Some(b.lessons[0].lesson_id.as_str())
        );
        let proof = b.proof.as_ref().unwrap();
        assert!(
            proof.artifacts.iter().any(|a| a.flaky) && !proof.unexercised_transitions.is_empty()
        );
        assert!(
            !b.one_way.is_empty() && b.stats.merges >= 1,
            "merges, hard-to-undo marked"
        );
        assert!(!b.stats.limits.is_empty() && b.verify_share.actual.is_some());
        let read = ActionParams::BriefingMarkRead {
            briefing_id: b.briefing_id.clone(),
        };
        assert_eq!(
            act_ok(&mut mock, "r", ActionKind::BriefingMarkRead, read),
            ActionStatus::Done
        );
        let banner = mock
            .state()
            .banners
            .iter()
            .find(|x| x.kind == "away")
            .unwrap();
        assert!(
            banner.expires_at.is_some_and(|t| t <= mock.now()),
            "read: the banner goes"
        );
        all_used(&mock);
    }

    #[test]
    fn brief_morning_covers_the_night_and_lists_the_goals_left_for_today() {
        let mut mock = MockEngine::load("brief_morning").unwrap();
        let start = mock.snapshot().unwrap();
        // The goal-done briefing made overnight is still unread.
        assert_eq!(start.unread_briefings, 1);
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        assert!(st.banners.iter().any(|b| b.kind == "morning"));
        assert_eq!(st.todo, start.todo, "a banner, not a new item or a modal");
        let b = briefing_of(&mut mock);
        assert_eq!(b.scope, BriefingScope::Morning);
        let period = b.period_to - b.period_from;
        assert!(period >= 6.0 * 3600.0, "more than six hours unseen");
        let list: Vec<Briefing> = query_as(&mut mock, "briefings");
        assert_eq!(list[0], b);
        for x in list.iter().filter(|x| x.scope == BriefingScope::Away) {
            assert!(
                period > x.period_to - x.period_from,
                "longer than an away briefing"
            );
        }
        // A goal landed overnight: only Auto lands with nobody there (§25.6), its goal-done briefing
        // came in the night and waits unread, and the morning briefing says so.
        let landed: Vec<&BriefItem> = b
            .items
            .iter()
            .filter(|i| i.kind == BriefItemKind::Other("landed".into()))
            .collect();
        let [item] = &landed[..] else {
            panic!("{landed:?}")
        };
        let gid = item.target.as_ref().unwrap().id.as_str();
        let g = goal_row(&st, gid);
        assert_eq!(
            (g.phase, g.approval_mode),
            (GoalPhase::Landed, ApprovalMode::Auto)
        );
        let done = list
            .iter()
            .find(|x| x.briefing_id.as_str() == g.briefing_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(done.goal_id.as_deref(), Some(gid));
        let at = done.landing.as_ref().unwrap().at.unwrap();
        assert!((b.period_from..=b.period_to).contains(&at), "overnight");
        assert!(fyi_has(
            &st,
            &format!("briefing_unread:{}", done.briefing_id)
        ));
        // Today's goals: one line for each goal still open, with its cards left.
        let mut listed: Vec<(&str, i64)> = b
            .items
            .iter()
            .filter(|i| i.kind == BriefItemKind::Other("goal_open".into()))
            .map(|i| {
                (
                    i.target.as_ref().unwrap().id.as_str(),
                    arg_int(&i.message, "cards_left"),
                )
            })
            .collect();
        listed.sort();
        let mut open: Vec<(&str, i64)> = st
            .goals
            .iter()
            .filter(|g| {
                !matches!(
                    g.phase,
                    GoalPhase::Landed
                        | GoalPhase::Done
                        | GoalPhase::SeedOnly
                        | GoalPhase::Cancelled
                )
            })
            .map(|g| {
                let left = cards_of(&st, &g.goal_id)
                    .iter()
                    .filter(|c| !matches!(c.state, CardState::Merged | CardState::Cancelled))
                    .count() as i64;
                (g.goal_id.as_str(), left)
            })
            .collect();
        open.sort();
        assert_eq!(listed, open);
        assert_eq!(b.items[0].target, most_urgent(&st).target);
        assert!(
            b.items
                .iter()
                .any(|i| i.kind == BriefItemKind::Todo(TodoKind::M1Preview))
        );
        assert!(!b.lessons.is_empty() && !b.stats.limits.is_empty());
        let read = ActionParams::BriefingMarkRead {
            briefing_id: b.briefing_id.clone(),
        };
        assert_eq!(
            act_ok(&mut mock, "r", ActionKind::BriefingMarkRead, read),
            ActionStatus::Done
        );
        let banner = mock
            .state()
            .banners
            .iter()
            .find(|x| x.kind == "morning")
            .unwrap();
        assert!(
            banner.expires_at.is_some_and(|t| t <= mock.now()),
            "read: the banner goes"
        );
        all_used(&mock);
    }
}

/// First-run confirmation, settings, tier-2 promotion, the q modal and recovery (DESIGN.md §27.13).
mod onboarding_settings_recovery {
    use super::*;

    // Tier-1 confirmation, settings [o] with the tier-2 promotion, the q modal and the recovery banners.

    fn detect_of(mock: &mut MockEngine) -> DetectReport {
        serde_json::from_value(mock.query("detect", &serde_json::Value::Null).unwrap()).unwrap()
    }

    fn settings_of(mock: &mut MockEngine) -> SettingsView {
        serde_json::from_value(mock.query("settings", &serde_json::Value::Null).unwrap()).unwrap()
    }

    fn act(mock: &mut MockEngine, id: &str, params: ActionParams) -> ActionResponse {
        mock.act(&request(id, params.action(), None, params))
            .unwrap()
    }

    fn confirm_challenge(mock: &mut MockEngine, id: &str, c: &ConfirmChallenge) -> ActionResponse {
        let params = ActionParams::Confirm {
            challenge_id: c.challenge_id.clone(),
        };
        act(mock, id, params)
    }

    /// The CLI an offering belongs to: the scenarios name offerings `<harness>-<tier>`.
    fn harness_of(offering: &str) -> &str {
        offering.split('-').next().unwrap()
    }

    /// The tier alias of an offering `<harness>-<tier>`; tier `a` is that company's strongest.
    fn tier_of(offering: &str) -> &str {
        offering.split('-').nth(1).unwrap()
    }

    fn route<'p>(p: &'p OnboardProposal, role: &str) -> &'p [String] {
        &p.routes
            .iter()
            .find(|r| r.role == role)
            .unwrap()
            .offering_ids
    }

    /// DESIGN.md §23.1: the first-run proposal is foreground, review-important, 20 % kept for the
    /// person and no paid API fallback (§30 X5, X6), and the engine behind the screen shows the same
    /// modes on the badges (§26.1). Enter starts the foreground manager, so none runs yet: no lease,
    /// no start time, no goal.
    #[track_caller]
    fn assert_first_run_proposal(mock: &MockEngine, report: &DetectReport) {
        let p = &report.proposal;
        assert_eq!(
            (
                p.run_mode,
                p.approval,
                p.human_reserve_pct,
                p.allow_api_fallback
            ),
            (
                RunMode::Foreground,
                ApprovalMode::ReviewImportant,
                20,
                false
            )
        );
        let m = &mock.state().modes;
        assert_eq!(
            (m.run_mode, m.approval_default, m.judge_diversity),
            (p.run_mode, p.approval, p.judge_diversity)
        );
        assert_eq!(
            (m.human_reserve_pct, m.locale, m.onboarding_tier),
            (p.human_reserve_pct, p.locale, 1)
        );
        let st = mock.state();
        assert_eq!(
            (st.engine.state, st.engine.lease, st.engine.started_at),
            (EngineState::Starting, LeaseState::NotUsed, None),
            "no manager before Enter"
        );
        assert!(st.goals.is_empty() && st.cards.is_empty());
    }

    #[test]
    fn onboard_single_claude_judges_with_another_claude_tier_and_opens_screen_0() {
        let mut mock = MockEngine::load("onboard_single_claude").unwrap();
        let d = detect_of(&mut mock);
        assert!(d.blockers.is_empty(), "nothing blocks Enter");
        let [claude] = d.clis.as_slice() else {
            panic!("{:?}", d.clis)
        };
        assert_eq!(
            (
                claude.harness.as_str(),
                claude.adapter.as_str(),
                claude.login
            ),
            ("claude", "available", LoginState::Ok)
        );
        assert_eq!(claude.model_tiers, Some(2));
        // §23.1 judge table, row 2: one CLI with two tier aliases judges with the other model.
        let p = &d.proposal;
        assert_eq!(p.judge_diversity, JudgeDiversity::SameVendorDiffModel);
        for o in p.routes.iter().flat_map(|r| &r.offering_ids) {
            assert_eq!(harness_of(o), "claude", "{o}");
        }
        assert_ne!(route(p, "build")[0], route(p, "verify")[0]);
        // The verify role starts with the company's strongest model (§23.1, U56).
        assert_eq!(tier_of(&route(p, "verify")[0]), "a");
        // One warning that no other company judges (its key is a stand-in until onboard.* exists).
        assert_eq!(p.warnings.len(), 1);
        assert_first_run_proposal(&mock, &d);
        // No Docker is information only (§24.1); a Mac keeps secrets in the keychain (§27.11).
        assert!(!d.docker.installed);
        assert_eq!(
            (d.platform.os.as_str(), d.platform.secrets_backend),
            ("macos", SecretsBackend::Keychain)
        );
        // The current folder decides screen 0 over home: an empty one starts a new project.
        assert_eq!(d.folder.kind, FolderKind::Empty);
        assert!(mock.state().goals.is_empty());
    }

    #[test]
    fn onboard_two_clis_routes_both_and_judges_across_vendors() {
        let mut mock = MockEngine::load("onboard_two_clis").unwrap();
        let d = detect_of(&mut mock);
        assert!(d.blockers.is_empty());
        let harnesses: Vec<&str> = d.clis.iter().map(|c| c.harness.as_str()).collect();
        assert_eq!(harnesses, ["claude", "agy"]);
        assert!(
            d.clis
                .iter()
                .all(|c| c.adapter == "available" && c.login == LoginState::Ok)
        );
        // U44, U45: claude reports usage in its run stream and has no model list; agy has both probes.
        let sources: Vec<(QuotaSource, &str)> = d
            .clis
            .iter()
            .map(|c| (c.quota_source, c.catalog_source.as_str()))
            .collect();
        assert_eq!(
            sources,
            [
                (QuotaSource::Passive, "observed"),
                (QuotaSource::Probe, "free_list")
            ]
        );
        // §23.1 judge table, row 1: the other company judges.
        let p = &d.proposal;
        assert_eq!(p.judge_diversity, JudgeDiversity::CrossVendor);
        for r in &p.routes {
            let mut h: Vec<&str> = r.offering_ids.iter().map(|o| harness_of(o)).collect();
            h.sort_unstable();
            assert_eq!(h, ["agy", "claude"], "{}: both CLIs", r.role);
        }
        assert_ne!(
            harness_of(&route(p, "build")[0]),
            harness_of(&route(p, "verify")[0])
        );
        // The verify role starts with that company's strongest model (§23.1, U56).
        assert_eq!(tier_of(&route(p, "verify")[0]), "a");
        assert!(p.warnings.is_empty());
        assert_first_run_proposal(&mock, &d);
        assert_eq!(
            (
                d.platform.os.as_str(),
                d.platform.secrets_backend,
                d.platform.daemon_backend.as_str()
            ),
            ("linux", SecretsBackend::File0600, "systemd_user")
        );
        assert!(d.docker.running, "Docker is information only, not a route");
        // The person's default branch may have any name (§27.10 RepoProfile.default_branch).
        assert_eq!(
            (d.folder.kind, d.folder.default_branch.as_deref()),
            (FolderKind::Git, Some("trunk"))
        );
    }

    #[test]
    fn onboard_no_cli_blocks_enter_until_claude_is_installed_and_logged_in() {
        let mut mock = MockEngine::load("onboard_no_cli").unwrap();
        let d = detect_of(&mut mock);
        // §23.1 exceptions: no CLI with an adapter. A detect-only CLI does not count.
        assert!(d.clis.iter().all(|c| c.adapter != "available"));
        assert_eq!(
            (d.clis[0].harness.as_str(), d.clis[0].adapter.as_str()),
            ("gemini", "detect_only")
        );
        let codes: Vec<&str> = d.blockers.iter().map(|b| b.code.as_str()).collect();
        assert_eq!(codes, ["no_cli"]);
        assert!(d.proposal.routes.is_empty());
        assert_eq!(d.proposal.judge_diversity, JudgeDiversity::None);
        // The badges show the proposal and no manager runs: Enter is what would start one.
        assert_first_run_proposal(&mock, &d);

        let recheck = |mock: &mut MockEngine, id: &str| -> CliDetect {
            let r = act(
                mock,
                id,
                ActionParams::CliRecheck {
                    harness: "claude".into(),
                },
            );
            match (r.status, r.result) {
                (ActionStatus::Done, Some(ActionResult::CliDetect { detect })) => detect,
                other => panic!("{other:?}"),
            }
        };
        // Installed: found, with an adapter, but not logged in ("로그인 필요 [l]").
        let found = recheck(&mut mock, "r1");
        assert_eq!(
            (found.adapter.as_str(), found.login),
            ("available", LoginState::Missing)
        );
        // l: the engine names the command and the TUI hands it the terminal; no secret crosses the TUI.
        let r = act(
            &mut mock,
            "l",
            ActionParams::CredConnect {
                harness: "claude".into(),
            },
        );
        let Some(ActionResult::SuspendCommand { argv, .. }) = r.result else {
            panic!("{:?}", r.result)
        };
        assert_eq!(argv, ["claude"]);
        let ok = recheck(&mut mock, "r2");
        assert_eq!(
            (ok.adapter.as_str(), ok.login, ok.credential.as_str()),
            ("available", LoginState::Ok, "ok")
        );
        assert!(mock.sent().is_empty(), "nothing is made before Enter");
        all_used(&mock);
    }

    #[test]
    fn settings_default_lists_every_key_with_its_default_and_grades_each_option() {
        let mut mock = MockEngine::load("settings_default").unwrap();
        let v = settings_of(&mut mock);
        // One row per key, in the order of the §23.3 table (items 1 to 9).
        let keys: Vec<&str> = v.rows.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "credits.api_daily_cap_usd",
                "credits.api_use_when",
                "parser.enabled",
                "parser.pins",
                "approval.default",
                "run.mode",
                "quota.human_reserve_pct",
                "quota.save_order",
                "credits.allow_api_fallback",
                "skills.auto_scan",
                "landing.default",
                "alerts.desktop",
                "ui.locale",
                "ui.mouse",
                "seed.guardrails",
                "quality.premise_review_after",
                "quality.arena",
                "quality.verify_share_target",
            ]
        );
        let mut have: Vec<SettingKey> = v.rows.iter().map(|r| r.key).collect();
        have.sort();
        let mut all = SettingKey::ALL.to_vec();
        all.sort();
        assert_eq!(have, all, "every key once");
        // §32.2 defaults.
        let value = |k: SettingKey| v.rows.iter().find(|r| r.key == k).unwrap().value.clone();
        let s = |t: &str| Scalar::Str(t.into());
        use SettingKey as K;
        assert_eq!(
            [
                K::ApprovalDefault,
                K::RunMode,
                K::LandingDefault,
                K::SeedGuardrails,
                K::Arena,
                K::CreditsApiUseWhen,
                K::UiLocale
            ]
            .map(value),
            [
                s("review_important"),
                s("foreground"),
                s("branch"),
                s("strict"),
                s("ask"),
                s("after_subscription"),
                s("auto")
            ]
        );
        assert_eq!(
            [
                K::HumanReservePct,
                K::PremiseReviewAfter,
                K::VerifyShareTarget,
                K::CreditsApiDailyCapUsd
            ]
            .map(value),
            [
                Scalar::Int(20),
                Scalar::Int(2),
                Scalar::Float(0.7),
                Scalar::Float(5.0)
            ]
        );
        assert_eq!(
            [
                K::AllowApiFallback,
                K::AlertsDesktop,
                K::UiMouse,
                K::SkillsAutoScan,
                K::ParserEnabled
            ]
            .map(value),
            [false, false, true, true, true].map(Scalar::Bool)
        );
        for r in &v.rows {
            assert!(r.disabled_reason.is_none(), "{:?}", r.key);
            if !r.options.is_empty() {
                let current = r.options.iter().find(|o| o.value == r.value);
                assert_eq!(
                    current.map(|o| o.security.as_str()),
                    Some("neutral"),
                    "{:?}: the current value is an option, and keeping it changes nothing",
                    r.key
                );
            }
        }
        // The weakening choices are exactly those of §23.3 and X8; each needs the human-only modal.
        let weaken: Vec<(SettingKey, Scalar)> = v
            .rows
            .iter()
            .flat_map(|r| {
                r.options
                    .iter()
                    .filter(|o| o.security == "weaken")
                    .map(|o| (r.key, o.value.clone()))
            })
            .collect();
        assert_eq!(
            weaken,
            [
                (K::CreditsApiDailyCapUsd, Scalar::Float(10.0)),
                (K::CreditsApiUseWhen, s("always")),
                (K::ApprovalDefault, s("auto")),
                (K::RunMode, s("unattended")),
                (K::HumanReservePct, Scalar::Int(0)),
                (K::HumanReservePct, Scalar::Int(10)),
                (K::AllowApiFallback, Scalar::Bool(true)),
                (K::LandingDefault, s("main")),
                (K::SeedGuardrails, s("light")),
                (K::SeedGuardrails, s("off")),
            ]
        );
        // Strengthening: a lower API cap and a larger reserve; each gets the plain Enter modal.
        let strengthen: Vec<(SettingKey, Scalar)> = v
            .rows
            .iter()
            .flat_map(|r| {
                r.options
                    .iter()
                    .filter(|o| o.security == "strengthen")
                    .map(|o| (r.key, o.value.clone()))
            })
            .collect();
        assert_eq!(
            strengthen,
            [
                (K::CreditsApiDailyCapUsd, Scalar::Float(2.0)),
                (K::HumanReservePct, Scalar::Int(30)),
                (K::HumanReservePct, Scalar::Int(50)),
            ]
        );
        // §32.2: turning premise review or arena off and lowering the verify share are neutral.
        for k in [K::PremiseReviewAfter, K::Arena, K::VerifyShareTarget] {
            let row = v.rows.iter().find(|r| r.key == k).unwrap();
            assert!(row.options.iter().all(|o| o.security == "neutral"), "{k:?}");
        }
        // The badges agree with the rows, and nothing is promoted yet (§23.2 order).
        let m = &mock.state().modes;
        assert_eq!(
            (
                m.approval_default,
                m.run_mode,
                m.human_reserve_pct,
                m.onboarding_tier
            ),
            (ApprovalMode::ReviewImportant, RunMode::Foreground, 20, 1)
        );
        let harnesses: Vec<&str> = v.clis.iter().map(|c| c.harness.as_str()).collect();
        assert_eq!(harnesses, ["claude", "agy"]);
        let steps: Vec<(PromoteStep, StepStatus)> =
            v.promote.iter().map(|s| (s.step, s.status)).collect();
        assert_eq!(steps, PromoteStep::ALL.map(|s| (s, StepStatus::Pending)));
    }

    #[test]
    fn settings_weaken_human_only_asks_the_person_only_for_weakening_changes_even_in_auto() {
        let mut mock = MockEngine::load("settings_weaken_human_only").unwrap();
        let view = settings_of(&mut mock);
        let security = |key: SettingKey, value: &Scalar| -> String {
            let row = view.rows.iter().find(|r| r.key == key).unwrap();
            let opt = row.options.iter().find(|o| &o.value == value).unwrap();
            opt.security.clone()
        };
        use SettingKey as K;
        let changes = [
            (K::PremiseReviewAfter, Scalar::Int(0), false),
            (K::ApprovalDefault, Scalar::Str("auto".into()), true),
            (K::SeedGuardrails, Scalar::Str("light".into()), true),
        ];
        for (i, (key, value, human_only)) in changes.into_iter().enumerate() {
            if key == K::SeedGuardrails {
                // §27.5, §31 I2: Auto does not skip the human-only modal.
                assert_eq!(mock.state().modes.approval_default, ApprovalMode::Auto);
            }
            // The TUI sends the key and the new value; the engine grades the change (§23.3).
            assert_eq!(security(key, &value) == "weaken", human_only, "{key:?}");
            let seq = mock.state().seq;
            let params = ActionParams::SettingsSet {
                key,
                value: value.clone(),
            };
            let r = act(&mut mock, &format!("s{i}"), params);
            assert_eq!(
                r.status,
                ActionStatus::NeedsConfirm,
                "{key:?}: always a modal"
            );
            let c = r.challenge.unwrap();
            assert_eq!(
                (c.op, c.human_only),
                (ActionKind::SettingsSet, human_only),
                "{key:?}"
            );
            assert_eq!(
                mock.state().seq,
                seq,
                "{key:?}: nothing changes before Enter"
            );
            let done = confirm_challenge(&mut mock, &format!("c{i}"), &c);
            assert_eq!(done.status, ActionStatus::Done, "{key:?}");
        }
        assert_eq!(
            mock.state().modes.approval_default,
            ApprovalMode::Auto,
            "the badge shows Auto"
        );
        all_used(&mock);
    }

    /// §23.2 from settings [o]: every step waits for the human-only modal, the steps come in their
    /// order, the optional setup token and the remote VM may be skipped, and finish switches to
    /// unattended without the foreground lease. Each platform keeps its own daemon and secret store.
    fn promote_to_unattended(name: &str, daemon: &str, secrets: SecretsBackend, linger: bool) {
        let mut mock = MockEngine::load(name).unwrap();
        let view = settings_of(&mut mock);
        let pending: Vec<(PromoteStep, StepStatus)> =
            view.promote.iter().map(|s| (s.step, s.status)).collect();
        assert_eq!(pending, PromoteStep::ALL.map(|s| (s, StepStatus::Pending)));
        let st = mock.state();
        assert_eq!(
            (st.modes.run_mode, st.modes.onboarding_tier, st.engine.lease),
            (RunMode::Foreground, 1, LeaseState::Held)
        );
        let mut guide = Vec::new();
        for (i, step) in [
            PromoteStep::Daemon,
            PromoteStep::Webhook,
            PromoteStep::Finish,
        ]
        .into_iter()
        .enumerate()
        {
            let seq = mock.state().seq;
            let r = act(
                &mut mock,
                &format!("p{i}"),
                ActionParams::SettingsPromote { step },
            );
            assert_eq!(r.status, ActionStatus::NeedsConfirm, "{step:?}");
            let c = r.challenge.unwrap();
            assert!(ActionKind::SettingsPromote.always_human_only());
            assert_eq!((c.op, c.human_only), (ActionKind::SettingsPromote, true));
            assert_eq!(mock.state().seq, seq, "{step:?}: nothing before Enter");
            let done = confirm_challenge(&mut mock, &format!("c{i}"), &c);
            assert_eq!(done.status, ActionStatus::Done);
            let Some(ActionResult::PromoteGuide { steps }) = done.result else {
                panic!("{step:?}: {:?}", done.result)
            };
            let order: Vec<PromoteStep> = steps.iter().map(|s| s.step).collect();
            assert_eq!(order, PromoteStep::ALL, "§23.2 step order");
            let this = steps.iter().find(|s| s.step == step).unwrap();
            assert_eq!(this.status, StepStatus::Ok, "{step:?}");
            if step != PromoteStep::Finish {
                // Only finish switches the mode and ends the foreground lease (§23.2 step 5).
                let st = mock.state();
                assert_eq!(
                    (
                        st.modes.run_mode,
                        st.orchestration.run_mode,
                        st.modes.onboarding_tier,
                        st.engine.lease
                    ),
                    (
                        RunMode::Foreground,
                        RunMode::Foreground,
                        1,
                        LeaseState::Held
                    ),
                    "{step:?}: only finish switches"
                );
            }
            guide = steps;
        }
        use StepStatus as S;
        let status: Vec<StepStatus> = guide.iter().map(|s| s.status).collect();
        assert_eq!(status, [S::Ok, S::Skipped, S::Skipped, S::Ok, S::Ok]);
        let facts = |step: PromoteStep| {
            let s = guide.iter().find(|s| s.step == step).unwrap();
            s.detail.clone().unwrap().args
        };
        let d = facts(PromoteStep::Daemon);
        assert_eq!(d.get("backend"), Some(&Scalar::Str(daemon.into())));
        assert_eq!(d.get("jobs"), Some(&Scalar::Int(2)), "manager and watcher");
        assert_eq!(
            d.get("linger").cloned(),
            linger.then_some(Scalar::Bool(true))
        );
        let w = facts(PromoteStep::Webhook);
        assert_eq!(w.get("store"), Some(&Scalar::Str(secrets.as_str().into())));
        assert_eq!(w.get("test_sent"), Some(&Scalar::Bool(true)));
        // Finish: the blue 'unattended' badge, no foreground lease, tier 2.
        let st = mock.state();
        assert_eq!(
            (st.modes.run_mode, st.orchestration.run_mode),
            (RunMode::Unattended, RunMode::Unattended)
        );
        assert_eq!(
            (st.engine.lease, st.modes.onboarding_tier),
            (LeaseState::NotUsed, 2)
        );
        all_used(&mock);
    }

    #[test]
    fn promote_macos_installs_launchd_jobs_and_keeps_the_webhook_secret_in_the_keychain() {
        promote_to_unattended("promote_macos", "launchd", SecretsBackend::Keychain, false);
    }

    #[test]
    fn promote_linux_installs_systemd_user_units_with_linger_and_keeps_the_webhook_secret_in_a_file()
     {
        promote_to_unattended(
            "promote_linux",
            "systemd_user",
            SecretsBackend::File0600,
            true,
        );
    }

    /// What the engine derives from the cards and the to-do items agrees with them (the goal rows,
    /// the counters and the worker counts), and every stop or pause the person set has its resume
    /// item in decide-now: a full stop the human-only `resume_all`, a queue pause and a card stop a
    /// plain-Enter `resume_pause` and `resume_scope` (DESIGN.md §26.4, §26.6, §31 I2).
    #[track_caller]
    fn assert_rows_and_resume_items_follow_the_state(st: &Snapshot) {
        let count = |f: &dyn Fn(&CardRow) -> bool| {
            i64::try_from(st.cards.iter().filter(|c| f(c)).count()).unwrap()
        };
        let in_flight = |c: &CardRow| {
            matches!(
                c.state,
                CardState::Running
                    | CardState::Checking
                    | CardState::RedCheck
                    | CardState::Judging
                    | CardState::Queued
                    | CardState::Merging
                    | CardState::WaitingEnv
            )
        };
        let running = count(&|c| c.state == CardState::Running);
        let judging = count(&|c| c.state == CardState::Judging);
        let c = &st.counters;
        assert_eq!(
            (c.running, c.judging, c.held, c.waiting_human),
            (
                running,
                judging,
                count(&|c| c.state == CardState::Held),
                i64::try_from(st.todo.decide_now.len()).unwrap()
            ),
            "counters"
        );
        let o = &st.orchestration;
        let workers: i64 = o.workers_by_model.iter().map(|w| w.running).sum();
        let attempts: i64 = o.roles.iter().map(|r| r.running_attempts).sum();
        assert_eq!((workers, attempts), (running, running + judging), "workers");
        for card in &st.cards {
            assert!(
                st.goals.iter().any(|g| g.goal_id == card.goal_id),
                "{}",
                card.card_id
            );
            let live = card.state == CardState::Running;
            assert_eq!(
                (card.attempt_id.is_some(), card.model.is_some()),
                (live, live),
                "{}: only a running card has an attempt and a model",
                card.card_id
            );
        }
        for g in &st.goals {
            let mine = |m: Option<Milestone>, f: &dyn Fn(&CardRow) -> bool| {
                count(&|c| {
                    c.goal_id == g.goal_id && m.is_none_or(|m| c.milestone == Some(m)) && f(c)
                })
            };
            assert_eq!(
                (g.cards_total, g.cards_merged),
                (
                    mine(None, &|_| true),
                    mine(None, &|c| c.state == CardState::Merged)
                ),
                "{}",
                g.goal_id
            );
            for r in &g.milestones {
                let m = Some(r.milestone);
                assert_eq!(
                    (r.total, r.merged, r.running, r.held),
                    (
                        mine(m, &|_| true),
                        mine(m, &|c| c.state == CardState::Merged),
                        mine(m, &in_flight),
                        mine(m, &|c| c.state == CardState::Held)
                    ),
                    "{} {:?}",
                    g.goal_id,
                    r.milestone
                );
            }
        }
        // D2: one resume item per stop or pause the person set.
        let mut want: Vec<(TodoKind, Option<String>, bool)> = Vec::new();
        for stop in &st.engine.stops {
            match stop.scope.as_str() {
                "all" => want.push((TodoKind::ResumeAll, None, true)),
                _ => want.extend(
                    stop.targets
                        .iter()
                        .map(|t| (TodoKind::ResumeScope, Some(t.clone()), false)),
                ),
            }
        }
        let full_stop = st.engine.stops.iter().any(|s| s.scope == "all");
        if st.engine.paused_reason.as_deref() == Some("human") && !full_stop {
            want.push((TodoKind::ResumePause, None, false));
        }
        let have: Vec<(TodoKind, Option<String>, bool)> = st
            .todo
            .decide_now
            .iter()
            .filter(|i| {
                matches!(
                    i.kind,
                    TodoKind::ResumeAll | TodoKind::ResumePause | TodoKind::ResumeScope
                )
            })
            .map(|i| {
                let [resume] = i.actions.as_slice() else {
                    panic!("{}: {:?}", i.item_id, i.actions)
                };
                assert_eq!(resume.action, Some(ActionKind::Resume), "{}", i.item_id);
                assert_eq!(resume.human_only, resume.needs_confirm, "{}", i.item_id);
                (
                    i.kind,
                    i.target.as_ref().map(|t| t.id.clone()),
                    resume.human_only,
                )
            })
            .collect();
        assert_eq!(have, want, "resume items");
    }

    /// The decide-now items as (kind, item id).
    fn decide_now_of(st: &Snapshot) -> Vec<(TodoKind, &str)> {
        st.todo
            .decide_now
            .iter()
            .map(|i| (i.kind, i.item_id.as_str()))
            .collect()
    }

    #[test]
    fn exit_foreground_busy_background_keeps_working_pause_lets_attempts_finish_stop_ends_them() {
        let mut mock = MockEngine::load("exit_foreground_busy").unwrap();
        let exit = |mock: &mut MockEngine, choice: &str| {
            let r = act(
                mock,
                choice,
                ActionParams::ExitChoice {
                    choice: choice.into(),
                },
            );
            assert_eq!(r.status, ActionStatus::Done, "{choice}");
            assert!(r.challenge.is_none(), "{choice}: no confirm (§27.5)");
            assert_rows_and_resume_items_follow_the_state(mock.state());
        };
        let workers = |st: &Snapshot| -> Vec<(String, CardState, Option<String>)> {
            ["C00013", "C00015"]
                .iter()
                .map(|id| {
                    let c = st.cards.iter().find(|c| c.card_id == *id).unwrap();
                    (c.card_id.clone(), c.state, c.attempt_id.clone())
                })
                .collect()
        };
        // §26.7: the modal is for foreground with work running or waiting.
        let start = mock.state().clone();
        assert_eq!(
            (
                start.modes.run_mode,
                start.engine.lease,
                start.counters.running
            ),
            (RunMode::Foreground, LeaseState::Held, 2)
        );
        assert_rows_and_resume_items_follow_the_state(&start);
        assert!(start.todo.decide_now.is_empty());

        // [1] Keep going in the background: the lease is let go and work goes on (§22.3).
        exit(&mut mock, "background");
        let st = mock.state();
        assert_eq!(
            (
                st.engine.state,
                st.engine.lease,
                st.engine.paused_reason.as_deref()
            ),
            (EngineState::Running, LeaseState::Released, None)
        );
        assert_eq!(st.modes.run_mode, RunMode::Foreground, "not a promotion");
        assert_eq!(workers(st), workers(&start), "the workers keep going");
        assert!(st.todo.decide_now.is_empty(), "nothing to resume");
        mock.advance(600.0).unwrap();
        assert_eq!(mock.state().engine.lease, LeaseState::Held, "reopened");

        // [2] Pause and exit: no new attempt, the running ones finish; 'paused', not 'full stop',
        // lifted from decide-now with a plain Enter.
        exit(&mut mock, "pause");
        let st = mock.state();
        assert_eq!(
            (
                st.engine.state,
                st.engine.lease,
                st.engine.paused_reason.as_deref()
            ),
            (EngineState::Paused, LeaseState::Released, Some("human"))
        );
        assert!(st.engine.stops.is_empty());
        assert_eq!(workers(st), workers(&start), "running attempts finish");
        assert_eq!(
            decide_now_of(st),
            [(TodoKind::ResumePause, "resume_pause:all")]
        );
        // Reopening does not lift the person's pause (§26.6): the item is still there.
        mock.advance(600.0).unwrap();
        let st = mock.state();
        assert_eq!(
            (
                st.engine.state,
                st.engine.lease,
                st.engine.paused_reason.as_deref()
            ),
            (EngineState::Paused, LeaseState::Held, Some("human"))
        );
        assert_eq!(
            decide_now_of(st),
            [(TodoKind::ResumePause, "resume_pause:all")]
        );
        assert_rows_and_resume_items_follow_the_state(st);

        // [3] Stop everything (= orch stop): a full stop, no attempt left, and lifting it is
        // human-only (D2: paused for the person with a stop of scope all).
        exit(&mut mock, "stop_all");
        let st = mock.state();
        assert_eq!(
            (
                st.engine.state,
                st.engine.lease,
                st.engine.paused_reason.as_deref()
            ),
            (EngineState::Paused, LeaseState::Released, Some("human"))
        );
        let scopes: Vec<&str> = st.engine.stops.iter().map(|s| s.scope.as_str()).collect();
        assert_eq!(scopes, ["all"]);
        assert_eq!(st.counters.running, 0);
        assert_eq!(
            workers(st),
            [
                ("C00013".to_owned(), CardState::Stopped, None),
                ("C00015".to_owned(), CardState::Stopped, None)
            ]
        );
        assert_eq!(decide_now_of(st), [(TodoKind::ResumeAll, "resume_all:all")]);
        all_used(&mock);
    }

    /// §26.6: the banner names the interrupted goals (running, launching or preparing ones) and the
    /// cards they have left.
    #[track_caller]
    fn assert_banner_names_the_interrupted_goals(st: &Snapshot) -> RecoveryBanner {
        let banner = st.recovery.clone().expect("a recovery banner");
        let interrupted: Vec<&GoalRow> = st.goals.iter().filter(|g| g.interrupted).collect();
        let ids: Vec<&str> = interrupted.iter().map(|g| g.goal_id.as_str()).collect();
        assert_eq!(banner.goal_ids, ids);
        let left: i64 = interrupted
            .iter()
            .map(|g| g.cards_total - g.cards_merged)
            .sum();
        assert_eq!(banner.cards_left, left);
        for g in &interrupted {
            assert!(
                matches!(
                    g.phase,
                    GoalPhase::Running | GoalPhase::Launching | GoalPhase::Preparing
                ),
                "{}",
                g.goal_id
            );
            let open = st
                .cards
                .iter()
                .filter(|c| c.goal_id == g.goal_id && c.state != CardState::Merged)
                .count();
            assert_eq!(
                i64::try_from(open).unwrap(),
                g.cards_total - g.cards_merged,
                "{}",
                g.goal_id
            );
        }
        banner
    }

    #[test]
    fn recovery_lease_lost_resumes_the_banner_goals_without_asking_and_keeps_a_card_stop() {
        let mut mock = MockEngine::load("recovery_lease_lost").unwrap();
        let start = mock.state().clone();
        assert_eq!(
            (
                start.engine.state,
                start.engine.lease,
                start.engine.paused_reason.as_deref()
            ),
            (EngineState::Paused, LeaseState::Lost, Some("lease_lost"))
        );
        // The person's stop on C00015 is there from the start, with its own resume item.
        let card_stop = |st: &Snapshot| -> Vec<(String, Vec<String>)> {
            st.engine
                .stops
                .iter()
                .map(|s| (s.scope.clone(), s.targets.clone()))
                .collect()
        };
        let stopped = vec![("card".to_owned(), vec!["C00015".to_owned()])];
        assert_eq!(card_stop(&start), stopped);
        assert_eq!(
            decide_now_of(&start),
            [(TodoKind::ResumeScope, "resume_scope:C00015")]
        );
        assert_rows_and_resume_items_follow_the_state(&start);
        let banner = assert_banner_names_the_interrupted_goals(&start);
        assert_eq!(
            (banner.cause.as_str(), banner.cards_left),
            ("lease_lost", 7)
        );
        // The new screen holds the lease again (ux_subscribe with lease); that alone resumes nothing.
        mock.advance(1.0).unwrap();
        let e = &mock.state().engine;
        assert_eq!((e.state, e.lease), (EngineState::Paused, LeaseState::Held));
        // The screen resumes the banner's goals itself: no question, no modal (§26.6, §27.5).
        let params = ActionParams::RecoveryResume {
            goal_ids: banner.goal_ids.clone(),
        };
        let r = act(&mut mock, "resume", params);
        assert_eq!(r.status, ActionStatus::Done);
        assert!(r.challenge.is_none());
        let st = mock.state();
        assert_eq!(
            (st.engine.state, st.engine.paused_reason.as_deref()),
            (EngineState::Running, None)
        );
        // New attempts start again; the card the person stopped stays stopped, and so does its
        // resume item.
        assert_eq!(card_stop(st), stopped);
        let state = |id: &str| st.cards.iter().find(|c| c.card_id == id).unwrap().state;
        assert_eq!(
            (state("C00013"), state("C00015")),
            (CardState::Running, CardState::Stopped)
        );
        assert_eq!(st.counters.running, 1);
        assert_eq!(
            decide_now_of(st),
            [(TodoKind::ResumeScope, "resume_scope:C00015")]
        );
        assert_rows_and_resume_items_follow_the_state(st);
        all_used(&mock);
    }

    #[test]
    fn recovery_restart_resumes_by_itself_and_leaves_a_held_card_to_the_person() {
        let mut mock = MockEngine::load("recovery_restart").unwrap();
        // Nothing for the screen to send: the scenario scripts no response at all.
        assert!(
            mock.unused_responses().is_empty(),
            "the manager resumes by itself"
        );
        let start = mock.state().clone();
        // A new run, just started, whose recovery already resumed: running with the lease.
        assert_eq!(
            (start.run_id.as_str(), start.engine.run_id.as_str()),
            ("run-2", "run-2")
        );
        assert_eq!(
            (start.engine.state, start.engine.lease),
            (EngineState::Running, LeaseState::Held)
        );
        assert!(start.at - start.engine.started_at.unwrap() < 60.0);
        assert_rows_and_resume_items_follow_the_state(&start);
        let banner = assert_banner_names_the_interrupted_goals(&start);
        assert_eq!(
            (
                banner.cause.as_str(),
                banner.goal_ids.as_slice(),
                banner.cards_left
            ),
            ("restart", ["G3".to_owned(), "G5".to_owned()].as_slice(), 12)
        );
        mock.play_to_end().unwrap();
        let st = mock.state();
        assert_rows_and_resume_items_follow_the_state(st);
        let running: Vec<&str> = st
            .cards
            .iter()
            .filter(|c| c.state == CardState::Running)
            .map(|c| c.goal_id.as_str())
            .collect();
        assert_eq!(running, ["G3", "G5"]);
        // A hold is the person's to lift (§26.6): the card and its decide-now item stay.
        let held = st.cards.iter().find(|c| c.card_id == "C00015").unwrap();
        assert_eq!(
            (held.state, held.hold.as_ref().map(|h| h.hold_kind)),
            (CardState::Held, Some(HoldKind::Strikes))
        );
        assert_eq!(decide_now_of(st), [(TodoKind::Unhold, "unhold:C00015")]);
    }
}
