use std::collections::VecDeque;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Mutex;

use orch_contract::{
    ActionParams, ActionRequest, ActionResult, ActionStatus, AnswerChoice, Expect, FolderInfo,
    TodoKind,
};

use super::*;
use crate::human::handler::Board;
use crate::manager::resident::tests::{Nothing, StepClock, Test, apply_policy, registered};
use crate::manager::resident::{Resident, Step as Tick};
use crate::phase0::session::StartSessionRequest;

const QUESTIONS: &str = r#"{"questions":[{"topic":"scope","prompt":"Where do notes live?","options":["A file","A database","Memory"]}]}"#;
const NO_QUESTIONS: &str = r#"{"questions":[]}"#;

fn design(headline: &str) -> String {
    json!({
        "form": "cli",
        "headline": headline,
        "sections": [{"title": "Use", "body": "notes add TEXT"}],
        "zones": [{"id": "app", "name": "App", "paths": ["src/notes/**"]}],
        "skeleton": [{"path": "src/notes", "kind": "dir", "purpose": "Code"}],
        "milestones": [
            {"milestone": "M1", "goal": "Add a note", "proofs": [{
                "path": "success", "argv": ["python", "-m", "notes"], "stdin": null,
                "exit_code": 0, "stdout_contains": ["added"],
            }]},
            {"milestone": "M2", "goal": "List notes", "proofs": []},
            {"milestone": "M3", "goal": "Everything", "proofs": []},
        ],
    })
    .to_string()
}

fn card(slug: &str, kind: &str, milestone: &str, test: &str, end: bool) -> serde_json::Value {
    let file = format!("tests/test_{}.py", test.replace('-', "_"));
    json!({
        "slug": slug, "kind": kind, "title": slug, "instructions": "Do it",
        "milestone": milestone,
        "depends_on": if kind == "build" { vec![test] } else { vec![] },
        "owns_paths": if kind == "build" { vec![format!("src/notes/{slug}.py")] } else { vec![file.clone()] },
        "tests": {"card": test, "paths": [file], "test_ids": [format!("{file}::test_it")]},
        "end_to_end": end, "size": "small", "context_files": [],
    })
}

fn cards() -> String {
    json!({"cards": [
        card("add-test", "test", "M1", "add-test", false),
        card("add", "build", "M1", "add-test", false),
        card("whole-test", "test", "M3", "whole-test", true),
    ]})
    .to_string()
}

/// Gives the answers in turn and keeps what it was asked.
#[derive(Clone, Default)]
struct Script {
    answers: Arc<Mutex<VecDeque<std::result::Result<String, WorkerFailure>>>>,
    asked: Arc<Mutex<Vec<String>>>,
    /// Without an answer left: wait until nobody wants one.
    waits: bool,
}

impl Script {
    fn new(answers: &[&str]) -> Self {
        let script = Self::default();
        for a in answers {
            script.say(a);
        }
        script
    }

    fn say(&self, answer: &str) {
        self.answers.lock().unwrap().push_back(Ok(answer.into()));
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

impl Planner for Script {
    fn plan(&mut self, call: &PlanCall) -> PlanReply {
        self.asked.lock().unwrap().push(call.prompt.clone());
        let next = self.answers.lock().unwrap().pop_front();
        while next.is_none() && self.waits && !call.cancelled() {
            std::thread::sleep(Duration::from_millis(2));
        }
        PlanReply {
            answer: next.unwrap_or(Err(WorkerFailure::Transient)),
            usage: Some(Usage {
                input: 10,
                output: 5,
                ..Usage::default()
            }),
        }
    }
}

struct Room {
    _dir: tempfile::TempDir,
    paths: StatePaths,
    python: PathBuf,
    db: Connection,
    clock: StepClock,
    goal: String,
}

impl Room {
    /// A registered repository over an empty folder, and one goal just written on screen 0.
    fn new(mode: ApprovalMode) -> Test<Self> {
        let dir = tempfile::tempdir()?;
        let state = dir.path().join("state");
        let source = dir.path().join("source");
        fs::create_dir(&state)?;
        fs::create_dir(&source)?;
        let paths = registered(&state)?;
        let python = dir.path().join("python");
        let mut db = orch_store::open(paths.db())?;
        apply_policy(&mut db, "[hosts.mac]\nkind = 'mac'\n")?;
        let source = source.canonicalize()?;
        db.execute(
            "UPDATE repos SET source_path = ?1",
            [source.to_str().ok_or("path")?],
        )?;
        let (s, _) = session::start_session(
            &mut db,
            &paths.root,
            &StartSessionRequest {
                repo_id: "R1",
                text: "Write a small notes tool",
                attachments: &[],
                folder: FolderInfo {
                    path_display: "~/notes".to_owned(),
                    kind: orch_contract::FolderKind::Empty,
                    default_branch: None,
                    dirty_files: None,
                    manifests: Vec::new(),
                    languages: Vec::new(),
                },
                approval_mode: mode,
                has_failing_tests: false,
                has_metric_repo: false,
            },
            1.0,
        )
        .map_err(|e| format!("{e:?}"))?;
        let room = Self {
            _dir: dir,
            paths,
            python,
            db,
            clock: StepClock(std::cell::Cell::new(10.0)),
            goal: s.goal_id,
        };
        room.python_exits(0)?;
        Ok(room)
    }

    fn python_exits(&self, code: i32) -> Test {
        fs::write(&self.python, format!("#!/bin/sh\nexit {code}\n"))?;
        fs::set_permissions(&self.python, fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    fn goal(&self) -> Goal {
        load(&self.db, &self.goal).unwrap().unwrap()
    }

    fn phase(&self) -> GoalPhase {
        self.goal().session.phase
    }

    fn confirm(&mut self) {
        let bp = self.goal().blueprint.unwrap();
        let shown = BlueprintRef {
            goal_id: bp.goal_id,
            version: bp.version,
            hash: bp.hash,
        };
        let now = self.clock.now();
        let done = confirm_blueprint(&mut self.db, &self.goal, &shown, "human", now).unwrap();
        assert!(matches!(done, ConfirmBlueprintOutcome::Confirmed(_)));
    }

    fn rows(&self) -> Vec<TodoKind> {
        let facts = EngineFacts::new("run", 1.0);
        let snap = crate::uxview::snapshot(
            &self.db,
            &facts,
            self.clock.now(),
            &mut crate::uxview::TodoVersions::new(),
        )
        .unwrap();
        snap.todo.decide_now.iter().map(|i| i.kind).collect()
    }
}

fn open<'a>(
    room: &'a Room,
    measure: &'a mut dyn FnMut() -> Option<crate::admission::MacPoint>,
    script: &Script,
) -> Resident<'a, Nothing> {
    Resident::open(
        &room.paths,
        "R1",
        &room.python,
        Nothing::default(),
        measure,
        &room.clock,
    )
    .unwrap()
    .with_planner(Box::new(script.clone()))
}

/// Step until the goal waits: no call runs and nothing changes any more.
fn settle(resident: &mut Resident<'_, Nothing>) {
    let mut idle = 0;
    for _ in 0..2_000 {
        let step = resident.step(&mut Nothing::default()).unwrap();
        idle = if step == Tick::Idle && !resident.planning_busy() {
            idle + 1
        } else {
            0
        };
        if idle > 20 {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!("the goal never settled");
}

fn run_until_settled(room: &Room, script: &Script) {
    let mut measure = || None;
    settle(&mut open(room, &mut measure, script));
}

#[test]
fn a_goal_goes_from_its_text_to_a_plan_with_a_person_at_each_gate() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::new(&[QUESTIONS, &design("Notes"), &cards()]);
    run_until_settled(&room, &script);
    assert_eq!(room.phase(), GoalPhase::Questioning);
    assert_eq!(room.rows(), [TodoKind::Phase0Waiting]);

    let (id, now) = (room.goal.clone(), room.clock.now());
    session::answer_question(&mut room.db, &id, "q1", AnswerChoice::Opt2, None, now)
        .map_err(|e| format!("{e:?}"))?;
    if room.phase() == GoalPhase::Questioning {
        session::finish_questions(&mut room.db, &id, now).map_err(|e| format!("{e:?}"))?;
    }
    run_until_settled(&room, &script);
    let goal = room.goal();
    let bp = goal.blueprint.ok_or("no design")?;
    assert_eq!((goal.session.phase, bp.version), (GoalPhase::Blueprint, 1));
    assert!(bp.violations.is_empty(), "{:?}", bp.violations);
    assert!(
        goal.session.countdown_deadline.is_none(),
        "a person confirms"
    );
    assert_eq!(room.rows(), [TodoKind::Phase0Waiting]);
    assert!(
        script.asked()[1].contains("A database"),
        "the answer is used"
    );

    room.confirm();
    run_until_settled(&room, &script);
    let goal = room.goal();
    assert_eq!(goal.session.phase, GoalPhase::Launching);
    let plan = goal.session.plan.ok_or("no plan")?;
    assert_eq!((plan.cards.len(), plan.review_rounds), (3, 1));
    assert!(
        goal.session.countdown_deadline.is_none(),
        "nobody is watching"
    );
    // The seed is main, and the repository still passes its integrity check.
    let git = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
    assert!(main_tree(&git).is_some());

    let (id, now) = (room.goal.clone(), room.clock.now());
    session::launch_goal(&mut room.db, &id, LaunchMode::Now, now).map_err(|e| format!("{e:?}"))?;
    assert_eq!(room.phase(), GoalPhase::Running);
    let calls: i64 = room.db.query_row(
        "SELECT count(*) FROM ledger WHERE role_tag = 'plan'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(calls, 3);
    Ok(())
}

#[test]
fn auto_confirms_and_launches_only_after_each_countdown() -> Test {
    let room = Room::new(ApprovalMode::Auto)?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
    let mut measure = || None;
    let mut resident = open(&room, &mut measure, &script);
    settle(&mut resident);
    assert_eq!(room.phase(), GoalPhase::Blueprint);
    assert_eq!(room.goal().session.countdown_deadline, Some(30.0));
    assert!(room.rows().is_empty(), "Auto waits for nobody");

    room.clock.0.set(29.0);
    settle(&mut resident);
    assert_eq!(room.phase(), GoalPhase::Blueprint);

    room.clock.0.set(30.0);
    settle(&mut resident);
    assert_eq!(room.phase(), GoalPhase::Launching);
    assert_eq!(room.goal().session.countdown_deadline, Some(50.0));

    room.clock.0.set(50.0);
    // The launch, and then the cards need a real pytest, which this interpreter is not.
    let _ = resident.step(&mut Nothing::default());
    assert_eq!(room.phase(), GoalPhase::Running);
    Ok(())
}

#[test]
fn a_pause_starts_no_call_and_launches_nothing() -> Test {
    let mut room = Room::new(ApprovalMode::Auto)?;
    let script = Script::new(&[NO_QUESTIONS]);
    orch_store::write(&mut room.db, |tx| {
        crate::control::pause(tx, 5.0).map_err(|_| orch_store::StoreError::Invalid("pause"))
    })?;
    run_until_settled(&room, &script);
    assert_eq!(room.phase(), GoalPhase::Intake);
    assert!(script.asked().is_empty());
    Ok(())
}

#[test]
fn two_unreadable_designs_leave_a_plain_one_that_auto_does_not_confirm() -> Test {
    let mut room = Room::new(ApprovalMode::Auto)?;
    let script = Script::new(&[NO_QUESTIONS, "nonsense", "{}"]);
    run_until_settled(&room, &script);
    let goal = room.goal();
    assert_eq!(goal.session.phase, GoalPhase::Blueprint);
    let bp = goal.blueprint.ok_or("no design")?;
    assert_eq!(bp.summary.headline.text, "Write a small notes tool");
    assert!(goal.session.countdown_deadline.is_none());
    assert_eq!(room.rows(), [TodoKind::Phase0Waiting]);
    assert_eq!(script.asked().len(), 3, "it stops asking");

    // The person asks for another one, and Auto goes on with that.
    let (id, now) = (room.goal.clone(), room.clock.now());
    let shown = BlueprintRef {
        goal_id: id.clone(),
        version: 1,
        hash: bp.hash,
    };
    drive::revise_blueprint(&mut room.db, &id, Some(&shown), "Keep notes in JSON", now)
        .map_err(|e| format!("{e:?}"))?;
    script.say(&design("Notes in JSON"));
    run_until_settled(&room, &script);
    let goal = room.goal();
    let bp = goal.blueprint.ok_or("no design")?;
    assert_eq!(
        (bp.version, bp.summary.headline.text.as_str()),
        (2, "Notes in JSON")
    );
    assert!(goal.session.countdown_deadline.is_some());
    let last = script.asked().pop().ok_or("not asked")?;
    assert!(last.contains("Keep notes in JSON"));
    Ok(())
}

#[test]
fn a_plan_refused_three_times_asks_a_person_who_can_have_it_made_again() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    // Without an end-to-end card and a first milestone.
    let bad = json!({"cards": [card("add-test", "test", "M2", "add-test", false)]}).to_string();
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &bad, "[]", &bad]);
    run_until_settled(&room, &script);
    room.confirm();
    run_until_settled(&room, &script);
    let s = room.goal().session;
    assert_eq!(s.phase, GoalPhase::Planning);
    assert_eq!(s.failure.as_ref().map(|f| f.menu.as_str()), Some("plan"));
    let codes: Vec<_> = s.plan.ok_or("no plan")?.violations;
    assert!(codes.iter().any(|v| v.code == "m1_empty"), "{codes:?}");
    assert_eq!(room.rows(), [TodoKind::PlanFailed]);
    assert_eq!(script.asked().len(), 5);
    assert!(script.asked()[3].contains("m1_empty at cards"));

    let (id, now) = (room.goal.clone(), room.clock.now());
    drive::revise_plan(&mut room.db, &id, "", now).map_err(|e| format!("{e:?}"))?;
    script.say(&cards());
    run_until_settled(&room, &script);
    assert_eq!(room.phase(), GoalPhase::Launching);
    assert!(room.rows().is_empty());
    Ok(())
}

#[test]
fn a_card_file_of_the_person_is_checked_before_it_replaces_the_plan() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
    run_until_settled(&room, &script);
    room.confirm();
    run_until_settled(&room, &script);
    let before = room.goal().session.plan;
    let (id, now) = (room.goal.clone(), room.clock.now());
    let bad = r#"[{"slug":"a","kind":"build","title":"t","instructions":"i"}]"#;
    assert!(!replace_cards(&mut room.db, &id, bad, now)?.is_empty());
    assert_eq!(room.goal().session.plan, before);

    let specs = session::load_plan_specs(&room.db, &id)?.ok_or("no cards")?;
    let mut file: Vec<_> = specs
        .iter()
        .map(super::super::codec::spec_to_value)
        .collect();
    file[0]["title"] = json!("My own title");
    let file = serde_json::Value::Array(file).to_string();
    let left = replace_cards(&mut room.db, &id, &file, now)?;
    assert!(left.is_empty(), "{left:?}");
    let s = room.goal().session;
    assert_eq!(s.phase, GoalPhase::Launching);
    assert_eq!(s.plan.ok_or("no plan")?.cards[0].title.text, "My own title");
    Ok(())
}

#[test]
fn a_failed_baseline_offers_the_repair_which_makes_a_new_design() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes")]);
    run_until_settled(&room, &script);
    room.python_exits(1)?;
    room.confirm();
    run_until_settled(&room, &script);
    let s = room.goal().session;
    assert_eq!(s.phase, GoalPhase::PrepFailed);
    assert_eq!(s.failure.map(|f| f.menu), Some("prepare".to_owned()));
    assert_eq!(room.rows(), [TodoKind::PrepFailed]);

    let (id, now) = (room.goal.clone(), room.clock.now());
    drive::fix_preparation(&mut room.db, &id, now).map_err(|e| format!("{e:?}"))?;
    script.say(&design("Notes, repaired"));
    run_until_settled(&room, &script);
    let goal = room.goal();
    let bp = goal.blueprint.ok_or("no design")?;
    assert_eq!(goal.session.phase, GoalPhase::Blueprint);
    assert!(bp.confirmed.is_none(), "the person confirms the change");
    assert_eq!(bp.summary.headline.text, "Notes, repaired");
    let last = script.asked().pop().ok_or("not asked")?;
    assert!(last.contains("\"baseline\""), "{last}");
    Ok(())
}

#[test]
fn a_cancelled_goal_ends_its_call_and_drops_the_answer() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script {
        waits: true,
        ..Script::default()
    };
    let id = room.goal.clone();
    let mut other = orch_store::open(room.paths.db())?;
    {
        let mut measure = || None;
        let mut resident = open(&room, &mut measure, &script);
        resident.step(&mut Nothing::default())?;
        session::cancel_session(&mut other, &id, 11.0).map_err(|e| format!("{e:?}"))?;
        settle(&mut resident);
    }
    assert_eq!(room.phase(), GoalPhase::Cancelled);
    assert_eq!(script.asked().len(), 1);
    room.clock.0.set(500.0);
    let _ = &mut room;
    Ok(())
}

#[test]
fn a_stop_ends_the_running_call_before_the_manager_ends() -> Test {
    let room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script {
        waits: true,
        ..Script::default()
    };
    let mut measure = || None;
    let mut resident = open(&room, &mut measure, &script);
    resident.step(&mut Nothing::default())?;
    resident.request_stop();
    let mut last = Tick::Draining;
    for _ in 0..2_000 {
        last = resident.step(&mut Nothing::default())?;
        if last == Tick::Stopped {
            break;
        }
        assert_eq!(last, Tick::Draining);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(last, Tick::Stopped);
    assert_eq!(room.phase(), GoalPhase::Intake);
    Ok(())
}

#[test]
fn a_draft_becomes_a_design_and_cards_the_engine_accepts() -> Test {
    let base = draft::Base {
        goal_id: "G1",
        version: 1,
        approval_mode: ApprovalMode::Auto,
        playbook: orch_contract::PlaybookKind::Feature,
        playbook_reason: plan_violation("x").message,
        playbook_auto: true,
        python: Path::new("/opt/python"),
        now: 1.0,
    };
    let bp = draft::blueprint(&design("Notes"), &base).map_err(|e| e.0)?;
    assert_eq!(validate_blueprint(&bp), []);
    let proof = &bp.contracts.verification.proofs[0];
    let command = proof.command.as_ref().ok_or("no command")?;
    assert_eq!(command.argv, ["/opt/python", "-m", "notes"]);
    assert_eq!(bp.contracts.work.milestones[0].proofs, ["m1-cli-1"]);

    let specs = draft::cards(&cards())
        .map_err(|e| e.0)?
        .map_err(|e| format!("{e:?}"))?;
    assert_eq!(draft::milestone_problem(&specs), None);
    let criterion = &specs[1].done_criteria[0];
    assert_eq!(
        criterion.argv,
        ["python", "-m", "pytest", "tests/test_add_test.py"]
    );
    Ok(())
}

#[test]
fn a_recovery_choice_counts_only_for_the_row_on_screen() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let bad = json!({"cards": [card("add-test", "test", "M2", "add-test", false)]}).to_string();
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &bad, &bad, &bad]);
    run_until_settled(&room, &script);
    room.confirm();
    run_until_settled(&room, &script);

    let board = Board::new();
    let facts = EngineFacts::new("run", 1.0);
    let now = room.clock.now();
    board.publish(&room.db, &facts, now)?;
    let row = {
        let mut versions = crate::uxview::TodoVersions::new();
        let snap = crate::uxview::snapshot(&room.db, &facts, now, &mut versions)?;
        snap.todo.decide_now[0].clone()
    };
    assert_eq!(row.kind, TodoKind::PlanFailed);
    let mut sent = 0;
    let mut act = |params: ActionParams, change: fn(&mut ActionRequest)| {
        sent += 1;
        let mut req = ActionRequest {
            request_id: format!("r-{sent}"),
            action: params.action(),
            item_id: Some(row.item_id.clone()),
            target: row.target.clone(),
            params,
            expect: Expect {
                snapshot_seq: None,
                item_version: Some(row.version),
                blueprint: None,
                merge_id: None,
            },
        };
        change(&mut req);
        board.answer(&mut room.db, &facts, &req, 0, now).unwrap()
    };
    let again = || ActionParams::LaunchRevise {
        text: "Start with M1".into(),
    };
    let old = act(again(), |r| r.expect.item_version = Some(99));
    assert_eq!(old.status, ActionStatus::Stale);
    let other = act(again(), |r| r.item_id = Some("plan_failed:G9".into()));
    assert_eq!(other.status, ActionStatus::Rejected);
    let file = ActionParams::LaunchReplaceCards {
        cards_json: r#"[{"slug":"a","kind":"build","title":"t","instructions":"i"}]"#.into(),
    };
    let file = act(file, |_| ());
    assert_eq!(file.status, ActionStatus::Rejected);
    assert!(matches!(file.result, Some(ActionResult::Violations { .. })));
    // It is the wrong menu for this one.
    let repair = act(ActionParams::PrepareFixAuto {}, |_| ());
    assert_eq!(repair.status, ActionStatus::Stale);
    assert_eq!(act(again(), |_| ()).status, ActionStatus::Done);

    script.say(&cards());
    run_until_settled(&room, &script);
    assert_eq!(room.phase(), GoalPhase::Launching);
    let last = script.asked().pop().ok_or("not asked")?;
    assert!(last.contains("Start with M1"));
    Ok(())
}
