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
    "exit_foreground_busy",
    "onboard_no_cli",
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
    "settings_weaken_human_only",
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
