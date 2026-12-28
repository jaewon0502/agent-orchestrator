mod replan;

use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use orch_contract::ids::Kind;
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionResponse, ActionResult, ActionStatus,
    AnswerChoice, CauseAsk, CauseAskState, Expect, FolderInfo, LandingTarget, MessageKey,
    Milestone, OneWayFlag, OneWayKind, PrepareStep, Scalar, StepStatus, TargetRef, TodoKind,
    UxEventBody, VerdictValue,
};
use orch_store::write::kv_set;

use super::*;
use crate::human::handler::{Board, Desk};
use crate::human::server::{Handler, PeerContext};
use crate::manager::apply;
use crate::manager::engine::Engine;
use crate::manager::ports::{Check, CheckResult, Checker, Review, Verdict, Work, WorkResult};
use crate::manager::proofs::Proofs;
use crate::manager::resident::tests::{Nothing, StepClock, Test, apply_policy, registered};
use crate::manager::resident::{Resident, Step as Tick};
use crate::peercheck::{PeerLevel, PeerVerdict};
use crate::phase0::session::StartSessionRequest;
use crate::test_program::install;
use crate::uxview::card_spec;

mod feedback;
mod folders;
mod workspaces;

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
            {"milestone": "M3", "goal": "Everything", "proofs": [{
                "path": "success", "argv": ["python", "-m", "notes"], "stdin": null,
                "exit_code": 0, "stdout_contains": [],
            }]},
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
        "end_to_end": end, "size": "small", "context_files": [], "untrusted_inputs": false,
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
    /// The tree each call read.
    trees: Arc<Mutex<Vec<Option<String>>>>,
    /// Without an answer left: wait for one until nobody wants it.
    waits: bool,
    /// The limit its calls go past on bought credits.
    past_limit: Option<WorkerFailure>,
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
        self.trees.lock().unwrap().push(call.tree.clone());
        let mut next = self.answers.lock().unwrap().pop_front();
        while next.is_none() && self.waits && !call.cancelled() {
            std::thread::sleep(Duration::from_millis(2));
            next = self.answers.lock().unwrap().pop_front();
        }
        let answer = next.unwrap_or(Err(WorkerFailure::Transient));
        let ran = answer != Err(WorkerFailure::SeatBusy);
        PlanReply {
            answer,
            usage: ran.then(|| Usage {
                input: 10,
                output: 5,
                past_limit: self.past_limit.map(Box::new),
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
        let mut room = Self {
            _dir: dir,
            paths,
            python,
            db,
            clock: StepClock(std::cell::Cell::new(10.0)),
            goal: String::new(),
        };
        room.goal = room.start(mode)?;
        room.python_exits(0)?;
        Ok(room)
    }

    /// Write one more goal on screen 0.
    fn start(&mut self, mode: ApprovalMode) -> Test<String> {
        let (s, _) = session::start_session(
            &mut self.db,
            &self.paths.root,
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
            },
            1.0,
        )
        .map_err(|e| format!("{e:?}"))?;
        Ok(s.goal_id)
    }

    /// Screen 0 found these languages in the folder.
    fn speaks(&self, languages: &[&str]) -> Test {
        self.db.execute(
            "UPDATE phase0_sessions SET folder_json =
                 json_set(folder_json, '$.languages', json(?1))",
            [serde_json::to_string(languages)?],
        )?;
        Ok(())
    }

    fn python_exits(&self, code: i32) -> Test {
        self.python(&format!("exit {code}"))
    }

    fn python(&self, script: &str) -> Test {
        install(&self.python, &format!("#!/bin/sh\n{script}\n"));
        Ok(())
    }

    fn goal(&self) -> Goal {
        load(&self.db, &self.goal).unwrap().unwrap()
    }

    /// Card C00009 and the handoff its next worker gets.
    fn card(&self) -> (read::CardRow, Option<serde_json::Value>) {
        let card = read::get_card(&self.db, "C00009").unwrap().unwrap();
        let handoff = read::kv_get(&self.db, "card:C00009:handoff").unwrap();
        (card, handoff)
    }

    fn phase(&self) -> GoalPhase {
        self.goal().session.phase
    }

    /// The design on the screen.
    fn shown(&self) -> BlueprintRef {
        self.on_screen().unwrap()
    }

    fn on_screen(&self) -> Option<BlueprintRef> {
        self.goal().blueprint.map(|bp| BlueprintRef {
            goal_id: bp.goal_id,
            version: bp.version,
            hash: bp.hash,
        })
    }

    fn confirm(&mut self) {
        let (shown, now) = (self.shown(), self.clock.now());
        let done = confirm_blueprint(&mut self.db, &self.goal, &shown, "human", now).unwrap();
        assert!(matches!(done, ConfirmBlueprintOutcome::Confirmed(_)));
    }

    fn decide_now(&self) -> Vec<orch_contract::TodoItem> {
        let facts = EngineFacts::new("run", 1.0);
        let snap = crate::uxview::snapshot(
            &self.db,
            &facts,
            self.clock.now(),
            &mut crate::uxview::TodoVersions::new(),
        )
        .unwrap();
        snap.todo.decide_now
    }

    /// What the goal says the manager does for it.
    fn stage(&self) -> Option<MessageKey> {
        let facts = EngineFacts::new("run", 1.0);
        let mut versions = crate::uxview::TodoVersions::new();
        let now = self.clock.now();
        let snap = crate::uxview::explained(&self.db, &facts, now, &mut versions).unwrap();
        let goal = snap.goals.into_iter().find(|g| g.goal_id == self.goal);
        goal.unwrap().stage.map(|stage| stage.key)
    }

    /// No account is left for a model call until `until`.
    fn exhaust(&self, until: f64) -> Test {
        self.db.execute(
            "INSERT INTO limit_state(limit_owner, window_name, exhausted_until, updated_at)
             SELECT DISTINCT limit_owner, '', ?1, 1.0 FROM offerings",
            [until],
        )?;
        Ok(())
    }

    fn rows(&self) -> Vec<TodoKind> {
        self.decide_now().iter().map(|i| i.kind).collect()
    }

    /// The reasons the event log has for this goal.
    fn reasons(&self) -> Test<Vec<String>> {
        let mut q = self.db.prepare(
            "SELECT json_extract(payload, '$.reason') FROM events
             WHERE kind = 'goal_state' AND level = 'warn' ORDER BY id",
        )?;
        Ok(q.query_map([], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?)
    }
}

fn open<'a>(
    room: &'a Room,
    measure: &'a mut dyn FnMut() -> Option<crate::admission::Point>,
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
    // An installation of packages takes some seconds.
    let end = Instant::now() + Duration::from_secs(120);
    while Instant::now() < end {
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

/// The folder of `room` as an existing repository whose branch is `trunk`.
fn existing(room: &Room) -> Test<PathBuf> {
    let source: String = room
        .db
        .query_row("SELECT source_path FROM repos", [], |r| r.get(0))?;
    room.db
        .execute("UPDATE repos SET default_branch = 'trunk'", [])?;
    room.db.execute(
        "UPDATE phase0_sessions SET folder_json = json_set(folder_json, '$.kind', 'git')",
        [],
    )?;
    let source = PathBuf::from(source);
    git(&source, &["init", "-q", "-b", "trunk"]);
    Ok(source)
}

fn git(dir: &Path, args: &[&str]) {
    let done = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .status();
    assert!(done.is_ok_and(|s| s.success()), "git {args:?}");
}

/// The first goal in an existing repository is asked about, and designed for, the code there
/// (§25.1), although the canonical copy is only made later.
#[test]
fn the_first_goal_of_an_existing_repository_is_planned_from_its_code() -> Test {
    let mut room = Room::new(ApprovalMode::Auto)?;
    let source = existing(&room)?;
    fs::write(source.join("notes.py"), "NOTES = []\n")?;
    git(&source, &["add", "notes.py"]);
    git(&source, &["commit", "-q", "-m", "Start"]);
    let plan = cards().replacen("Do it", "Read notes.py", 2);
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &plan]);
    let mut measure = || None;
    let mut resident = open(&room, &mut measure, &script);
    settle(&mut resident);
    room.clock.0.set(30.0);
    settle(&mut resident);
    drop(resident);
    assert_eq!(room.phase(), GoalPhase::Launching);
    // The person sees that a card is told of a file it may not change.
    let told = |room: &Room| -> Test {
        let plan = room.goal().session.plan.ok_or("no plan")?;
        let note = |slug: &str| {
            let card = plan.cards.iter().find(|c| c.slug == slug)?;
            let [note] = &card.notes.as_ref()?[..] else {
                return None;
            };
            Some((note.key, note.text_args["path"].text().to_owned()))
        };
        let outside = (MessageKey::PlanNoteNamesOutsideFile, "notes.py".to_owned());
        assert_eq!(note("add-test"), Some(outside.clone()));
        assert_eq!(note("add"), Some(outside));
        assert_eq!(note("whole-test"), None);
        Ok(())
    };
    told(&room)?;
    // Another title in the person's own file changes nothing about that.
    let specs = session::load_plan_specs(&room.db, &room.goal)?.ok_or("no cards")?;
    let mut file: Vec<_> = specs
        .iter()
        .map(super::super::codec::spec_to_value)
        .collect();
    file[0]["title"] = json!("My own title");
    let answer = replaced(&mut room, serde_json::Value::Array(file).to_string())?;
    assert_eq!(answer.status, ActionStatus::Done, "{answer:?}");
    let plan = room.goal().session.plan.ok_or("no plan")?;
    assert_eq!(plan.cards[0].title.text, "My own title");
    told(&room)?;

    let canonical = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
    let trees = script.trees.lock().unwrap().clone();
    assert_eq!(trees.len(), 3);
    for tree in trees {
        let files = canonical.ls_tree(&tree.ok_or("an empty project")?)?;
        assert!(files.contains_key(std::ffi::OsStr::new("notes.py")));
    }
    Ok(())
}

/// The design and the cards are told of the decisions in the person's repository, and a card
/// that one of them leaves nothing to change goes back.
#[test]
fn a_plan_is_told_of_the_decisions_and_goes_back_when_a_card_can_only_break_one() -> Test {
    let room = Room::new(ApprovalMode::Auto)?;
    let source = existing(&room)?;
    let dir = source.join("docs/decisions");
    fs::create_dir_all(&dir)?;
    let forbids = "scope = [\"src/**\"]\nforbid_paths = [\"src/notes/**\"]";
    fs::write(
        dir.join("0001-flat.md"),
        format!("+++\n{forbids}\n+++\n# Keep it flat\nNo folder for each part.\n"),
    )?;
    fs::write(
        dir.join("0002-store.md"),
        "+++\nscope = [\"**\"]\norigin = \"commander\"\n+++\n# Try a database\n",
    )?;
    git(&source, &["add", "docs"]);
    git(&source, &["commit", "-q", "-m", "Start"]);
    let flat = cards().replace("src/notes/", "src/");
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards(), &flat]);
    let mut measure = || None;
    let mut resident = open(&room, &mut measure, &script);
    settle(&mut resident);
    room.clock.0.set(30.0);
    settle(&mut resident);
    drop(resident);
    assert_eq!(room.phase(), GoalPhase::Launching);

    let asked = script.asked();
    assert_eq!(asked.len(), 4);
    assert!(!asked[0].contains("Keep it flat"));
    for prompt in &asked[1..] {
        let (_, decided) = prompt
            .split_once("from=decisions>>")
            .ok_or("no decisions")?;
        let (decided, rest) = decided.split_once("<<end-untrusted").ok_or("no end")?;
        assert!(decided.contains("0001 Keep it flat (docs/decisions/0001-flat.md)"));
        assert!(decided.contains("For cards that may change: src/**"));
        assert!(decided.contains("Forbidden to change: src/notes/**"));
        assert!(decided.contains("No folder for each part."));
        assert!(!decided.contains("Try a database"));
        assert!(rest.contains("from=proposed-decisions>>") && rest.contains("Try a database"));
    }
    assert!(
        asked[3].contains("protected_path at cards.add: ForbiddenByDecision(\"0001\")"),
        "{}",
        asked[3]
    );
    Ok(())
}

/// Until the person confirms a design they may still rewrite the commit it was planned from:
/// planning brings that commit in, but leaves `main` to the preparation.
#[test]
fn a_commit_amended_after_the_first_questions_can_still_be_prepared() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let source = existing(&room)?;
    fs::write(source.join("notes.py"), "NOTES = []\n")?;
    git(&source, &["add", "notes.py"]);
    git(&source, &["commit", "-q", "-m", "Start"]);
    let script = Script::new(&[NO_QUESTIONS, &design("Notes")]);
    run_until_settled(&room, &script);
    assert_eq!(room.phase(), GoalPhase::Blueprint);
    assert!(script.trees.lock().unwrap().iter().all(Option::is_some));
    let canonical = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
    assert!(canonical.rev_parse("refs/heads/main").is_err());
    assert!(!canonical.path.join("FETCH_HEAD").exists());

    git(&source, &["commit", "-q", "--amend", "-m", "Start again"]);
    room.confirm();
    script.say(&cards());
    run_until_settled(&room, &script);
    assert_eq!(room.phase(), GoalPhase::Launching);
    Ok(())
}

/// The branch the repository was registered with is gone, but there is code: no model is paid
/// to design a new project. After a few tries the person gets the engine's plain design, and
/// the preparation shows them the step that fails.
#[test]
fn a_repository_that_cannot_be_read_is_never_planned_as_an_empty_one() -> Test {
    let mut room = Room::new(ApprovalMode::Auto)?;
    let source = existing(&room)?;
    fs::write(source.join("notes.py"), "NOTES = []\n")?;
    git(&source, &["add", "notes.py"]);
    git(&source, &["commit", "-q", "-m", "Start"]);
    git(&source, &["branch", "-m", "trunk", "renamed"]);
    let script = Script::new(&[]);
    let mut measure = || None;
    let mut resident = open(&room, &mut measure, &script);
    settle(&mut resident);
    assert_eq!(room.phase(), GoalPhase::Intake, "it may pass by itself");
    for at in [100.0, 200.0] {
        room.clock.0.set(at);
        settle(&mut resident);
    }
    drop(resident);
    let goal = room.goal();
    assert_eq!(goal.session.phase, GoalPhase::Blueprint);
    assert!(goal.blueprint.is_some());
    assert!(
        goal.session.countdown_deadline.is_none(),
        "a person reads it"
    );
    room.confirm();
    run_until_settled(&room, &script);
    let s = room.goal().session;
    assert_eq!(s.phase, GoalPhase::PrepFailed);
    let steps = s.prepare.ok_or("no progress")?.steps;
    assert!(steps.contains(&(PrepareStep::Canonical, StepStatus::Failed)));
    assert!(script.asked().is_empty(), "no call was paid for");
    Ok(())
}

/// A failure that passes costs a wait, not the design.
#[test]
fn a_repository_that_can_be_read_again_is_planned_from_its_code() -> Test {
    let room = Room::new(ApprovalMode::ReviewImportant)?;
    let source = existing(&room)?;
    fs::write(source.join("notes.py"), "NOTES = []\n")?;
    git(&source, &["add", "notes.py"]);
    git(&source, &["commit", "-q", "-m", "Start"]);
    git(&source, &["branch", "-m", "trunk", "renamed"]);
    let script = Script::new(&[QUESTIONS]);
    let mut measure = || None;
    let mut resident = open(&room, &mut measure, &script);
    settle(&mut resident);
    assert_eq!(room.phase(), GoalPhase::Intake);
    git(&source, &["branch", "-m", "renamed", "trunk"]);
    room.clock.0.set(100.0);
    settle(&mut resident);
    assert_eq!(room.phase(), GoalPhase::Questioning);
    assert!(script.trees.lock().unwrap()[0].is_some());
    Ok(())
}

/// On macOS no work folder can hold both files, so nothing is prepared from such a repository.
#[test]
fn a_repository_with_two_files_the_disk_takes_for_one_names_them_when_preparing_fails() -> Test {
    let mut room = Room::new(ApprovalMode::Auto)?;
    let source = existing(&room)?;
    fs::write(source.join("notes.py"), "NOTES = []\n")?;
    git(&source, &["add", "notes.py"]);
    git(&source, &["commit", "-q", "-m", "Start"]);
    let blob = std::process::Command::new("git")
        .arg("-C")
        .arg(&source)
        .args(["rev-parse", "HEAD:notes.py"])
        .output()?;
    for name in ["Read.md", "read.md"] {
        let blob = String::from_utf8(blob.stdout.clone())?;
        let entry = format!("100644,{},{name}", blob.trim());
        git(&source, &["update-index", "--add", "--cacheinfo", &entry]);
    }
    git(&source, &["commit", "-q", "-m", "Two files, one name"]);
    let canonical = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
    git(&canonical.path, &["config", "core.ignoreCase", "true"]);
    let baseline = canonical.integrity_baseline()?;
    orch_store::write(&mut room.db, |tx| {
        kv_set(tx, "repo:R1:integrity", &baseline, 1.0)
    })?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
    for at in [10.0, 30.0] {
        room.clock.0.set(at);
        run_until_settled(&room, &script);
    }
    let s = room.goal().session;
    assert_eq!(s.phase, GoalPhase::PrepFailed);
    let detail = s.prepare.and_then(|p| p.failed_detail).ok_or("no reason")?;
    assert_eq!(detail.key, MessageKey::PrepareDetailPathRule);
    assert_eq!(detail.text_args["path"].text, "Read.md, read.md");
    Ok(())
}

/// A worker can reach the canonical repository, and nobody checked what it puts on main there.
/// The queue stops before a goal starts from it, until the person accepts it.
#[test]
fn preparing_on_a_main_that_somebody_else_moved_waits_for_the_person() -> Test {
    let mut room = Room::new(ApprovalMode::Auto)?;
    let source = existing(&room)?;
    fs::write(source.join("notes.py"), "NOTES = []\n")?;
    git(&source, &["add", "notes.py"]);
    git(&source, &["commit", "-q", "-m", "Start"]);
    let canonical = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
    let to = canonical.path.to_str().ok_or("path")?;
    git(&source, &["push", "-q", to, "trunk:refs/heads/main"]);
    let start = canonical.rev_parse("refs/heads/main")?;
    orch_store::write(&mut room.db, |tx| {
        seed::remember_main(tx, "R1", &[Some(start)], 1.0)
    })?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
    let mut other = orch_store::open(room.paths.db())?;
    let mut measure = || None;
    let mut resident = open(&room, &mut measure, &script);
    settle(&mut resident);
    assert_eq!(room.phase(), GoalPhase::Blueprint);
    assert!(!crate::control::repository_changed(&other)?);

    git(&source, &["checkout", "-q", "-b", "theirs"]);
    git(&source, &["commit", "-q", "--allow-empty", "-m", "Theirs"]);
    git(&source, &["push", "-q", to, "theirs:refs/heads/main"]);
    git(&source, &["checkout", "-q", "trunk"]);
    let theirs = canonical.rev_parse("refs/heads/main")?;
    room.clock.0.set(30.0);
    settle(&mut resident);
    let stop = crate::control::repository_stop(&other)?.ok_or("no stop")?;
    assert_eq!(stop["changes"], json!(["main: moved"]));
    assert_eq!(room.phase(), GoalPhase::Preparing);
    assert_eq!(canonical.rev_parse("refs/heads/main")?, theirs);

    orch_store::write(&mut other, |tx| {
        crate::control::resume(tx, "repo", Some("R1"), 31.0)
            .map_err(|_| orch_store::StoreError::Invalid("resume"))
    })?;
    settle(&mut resident);
    assert!(!crate::control::repository_changed(&other)?);
    assert_ne!(room.phase(), GoalPhase::Preparing);
    assert_eq!(canonical.rev_parse("refs/heads/main")?, theirs);
    Ok(())
}

/// What an earlier goal merged and the person did not land yet is on that `main` alone. A resume
/// accepts the repository as it is, but no preparation may make another `main` then (§7.1).
#[test]
fn preparing_where_main_is_gone_makes_no_new_one_and_waits_for_the_person() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
    run_until_settled(&room, &script);
    room.confirm();
    run_until_settled(&room, &script);
    assert_eq!(room.phase(), GoalPhase::Launching);
    let canonical = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
    let main = canonical.rev_parse("refs/heads/main")?;

    room.goal = room.start(ApprovalMode::ReviewImportant)?;
    script.say(NO_QUESTIONS);
    script.say(&design("More notes"));
    script.say(&cards());
    let mut other = orch_store::open(room.paths.db())?;
    let clock = StepClock(std::cell::Cell::new(20.0));
    let (paths, python) = (room.paths.clone(), room.python.clone());
    let mut measure = || None;
    let mut resident = Resident::open(
        &paths,
        "R1",
        &python,
        Nothing::default(),
        &mut measure,
        &clock,
    )?
    .with_planner(Box::new(script.clone()));
    settle(&mut resident);
    assert_eq!(room.phase(), GoalPhase::Blueprint);
    canonical.delete_ref("refs/heads/main", Some(&main))?;
    room.confirm();
    settle(&mut resident);
    let mut waits = |room: &Room| -> Test {
        assert_eq!(canonical.ref_value("refs/heads/main")?, None);
        let stop = crate::control::repository_stop(&room.db)?.ok_or("no stop")?;
        assert_eq!(stop["changes"], json!(["main: removed"]));
        assert_eq!(room.phase(), GoalPhase::Preparing);
        orch_store::write(&mut other, |tx| {
            crate::control::resume(tx, "repo", Some("R1"), 21.0)
                .map_err(|_| orch_store::StoreError::Invalid("resume"))
        })?;
        Ok(())
    };
    waits(&room)?;
    // It is still gone: the queue stops again.
    settle(&mut resident);
    waits(&room)?;

    canonical.set_ref("refs/heads/main", &main)?;
    settle(&mut resident);
    assert!(!crate::control::repository_changed(&room.db)?);
    assert_eq!(room.phase(), GoalPhase::Launching);
    let now = canonical.rev_parse("refs/heads/main")?;
    let holds = ["merge-base", "--is-ancestor", &main, &now];
    canonical.run(&holds, crate::gitops::Run::default())?;
    Ok(())
}

/// An existing repository whose first commit is already the canonical `main`, and one with
/// `later.py` that the person made after that. The files the next planning call is given.
fn second_goal(change: impl FnOnce(&Room, &Path) -> Test) -> Test<Vec<String>> {
    let room = Room::new(ApprovalMode::ReviewImportant)?;
    let source = existing(&room)?;
    fs::write(source.join("notes.py"), "NOTES = []\n")?;
    git(&source, &["add", "notes.py"]);
    git(&source, &["commit", "-q", "-m", "Start"]);
    let canonical = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
    let from = source.to_str().ok_or("path")?;
    git(
        &canonical.path,
        &["fetch", "-q", from, "trunk:refs/heads/main"],
    );
    change(&room, &canonical.path)?;
    fs::write(source.join("later.py"), "LATER = []\n")?;
    git(&source, &["add", "later.py"]);
    git(&source, &["commit", "-q", "-m", "Later"]);

    let main = canonical.rev_parse("refs/heads/main")?;
    let script = Script::new(&[QUESTIONS]);
    run_until_settled(&room, &script);

    assert_eq!(room.phase(), GoalPhase::Questioning);
    // Another goal may be preparing from it at this moment.
    assert_eq!(canonical.rev_parse("refs/heads/main")?, main);
    let tree = script.trees.lock().unwrap()[0].clone();
    let files = canonical.ls_tree(&tree.ok_or("an empty project")?)?;
    Ok(files
        .keys()
        .map(|name| name.to_string_lossy().into_owned())
        .collect())
}

#[test]
fn a_later_goal_is_planned_from_what_the_person_committed_since() -> Test {
    let files = second_goal(|_, _| Ok(()))?;
    assert_eq!(files, ["later.py", "notes.py"]);
    Ok(())
}

/// The merges of a running goal go onto `main`: planning another one does not move it.
#[test]
fn planning_leaves_main_alone_while_another_goal_runs() -> Test {
    let files = second_goal(|room, _| {
        room.db.execute_batch(
            "INSERT INTO goals (id, repo_id, prompt, state, phase, allowed_effects, created_at, \
                 updated_at) \
             SELECT 'G9', repo_id, 'other', 'active', 'running', allowed_effects, 1, 1 \
             FROM goals LIMIT 1",
        )?;
        Ok(())
    })?;
    assert_eq!(files, ["notes.py"]);
    Ok(())
}

/// Work that has not been landed is not the person's yet, so theirs cannot be taken in.
#[test]
fn a_main_with_work_of_its_own_is_planned_as_it_is() -> Test {
    let files = second_goal(|_, canonical| {
        let git = |args: &[&str]| -> Test<String> {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(canonical)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()?;
            assert!(out.status.success(), "{args:?}");
            Ok(String::from_utf8(out.stdout)?.trim().to_owned())
        };
        let work = git(&["commit-tree", "main^{tree}", "-p", "main", "-m", "Work"])?;
        git(&["update-ref", "refs/heads/main", &work])?;
        Ok(())
    })?;
    assert_eq!(files, ["notes.py"]);
    Ok(())
}

#[test]
fn a_repository_without_a_commit_is_planned_as_a_new_project() -> Test {
    let room = Room::new(ApprovalMode::ReviewImportant)?;
    existing(&room)?;
    let script = Script::new(&[QUESTIONS]);
    run_until_settled(&room, &script);
    assert_eq!(*script.trees.lock().unwrap(), [None]);
    assert_eq!(room.phase(), GoalPhase::Questioning);
    Ok(())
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
    // A person reads and copies the command of a proof, so it is written as they would type it.
    assert!(script.asked()[1].contains("already on the import path"));

    // What the cards of earlier goals took.
    orch_store::write(&mut room.db, |tx| {
        for took in [1.0, 60.0, 70.0, 90.0, 9000.0] {
            v4::record_duration_stat(tx, "goal_card", None, None, took, now)?;
        }
        Ok(())
    })?;
    room.confirm();
    run_until_settled(&room, &script);
    // The red check refuses a test card for one listed test that passes, however often it is
    // tried, so the planner has to know.
    assert!(script.asked()[2].contains("refuses the test card if even one of them passes"));
    let goal = room.goal();
    assert_eq!(goal.session.phase, GoalPhase::Launching);
    let plan = goal.session.plan.ok_or("no plan")?;
    assert_eq!((plan.cards.len(), plan.review_rounds), (3, 1));
    let known = plan.cards.iter().filter(|c| c.milestone == Milestone::M1);
    let demo = known.count() as u64;
    assert_eq!(
        (plan.m1_eta.min_s, plan.m1_eta.max_s),
        (Some(demo * 60), Some(demo * 90))
    );
    assert_eq!(
        (plan.total_eta.min_s, plan.total_eta.max_s),
        (Some(180), Some(270))
    );
    assert!(plan.total_eta.from_history && !plan.total_eta.provisional);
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
        "SELECT count(*) FROM ledger WHERE role_tag = 'plan' AND goal_id = ?",
        [&id],
        |r| r.get(0),
    )?;
    assert_eq!(calls, 3);
    Ok(())
}

/// §12: a planning call on bought credits is told of though no worker reached the limit.
#[test]
fn a_planning_call_on_bought_credits_is_marked_as_paid() -> Test {
    let room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script {
        past_limit: Some(WorkerFailure::LimitUntil(9_000)),
        ..Script::new(&[QUESTIONS])
    };
    run_until_settled(&room, &script);
    assert_eq!(room.phase(), GoalPhase::Questioning);
    let paid: i64 = room.db.query_row(
        "SELECT count(*) FROM ledger WHERE role_tag = 'plan' AND paid = 1",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(paid, 1);
    Ok(())
}

#[test]
fn a_design_and_a_plan_name_the_schema_they_change_and_nothing_where_nobody_looked() -> Test {
    let steps = |text: String| {
        let zone = text.replace("\"src/notes/**\"", "\"src/notes/**\",\"migrations/**\"");
        zone.replace(
            "\"src/notes/add.py\"",
            "\"src/notes/add.py\",\"migrations/0001_a.sql\"",
        )
    };
    for (design, cards, named) in [
        (design("Notes"), cards(), None),
        (steps(design("Notes")), steps(cards()), Some(())),
    ] {
        let mut room = Room::new(ApprovalMode::ReviewImportant)?;
        let script = Script::new(&[NO_QUESTIONS, &design, &cards]);
        run_until_settled(&room, &script);
        let found = |flags: Option<Vec<OneWayFlag>>| flags.map(|f| (f[0].kind, f[0].paths.clone()));
        let kind = OneWayKind::DbMigration;
        let bp = room.goal().blueprint.ok_or("no design")?;
        let zone = named.map(|()| (kind, vec!["migrations/**".to_owned()]));
        assert_eq!(found(bp.one_way), zone);
        room.confirm();
        run_until_settled(&room, &script);
        let bp = room.goal().blueprint.ok_or("no design")?;
        let by = bp.one_way.and_then(|f| f[0].approval.clone());
        assert_eq!(by.map(|a| a.by), named.map(|()| "human".to_owned()));
        let plan = room.goal().session.plan.ok_or("no plan")?;
        let step = named.map(|()| (kind, vec!["migrations/0001_a.sql".to_owned()]));
        assert_eq!(found(plan.one_way), step);
    }
    Ok(())
}

#[test]
fn an_answer_is_kept_when_its_duration_cannot_be_stored() -> Test {
    let room = Room::new(ApprovalMode::ReviewImportant)?;
    room.db.execute_batch(
        "CREATE TRIGGER no_durations BEFORE INSERT ON duration_stats
           BEGIN SELECT RAISE(ABORT, 'refused'); END;",
    )?;
    let script = Script::new(&[QUESTIONS]);
    run_until_settled(&room, &script);
    assert_eq!(room.phase(), GoalPhase::Questioning);
    assert_eq!(script.asked().len(), 1);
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

/// `blueprint_hold` as the screen sends it.
fn hold(room: &mut Room, goal: &str) -> ActionResponse {
    let now = room.clock.now();
    hold_on(&Board::new(), &mut room.db, goal, now)
}

fn hold_on(board: &Board, db: &mut Connection, goal: &str, now: f64) -> ActionResponse {
    let params = ActionParams::BlueprintHold {
        goal_id: goal.to_owned(),
    };
    answer(board, db, None, params, now)
}

/// `launch_hold` as the screen sends it.
fn hold_launch(board: &Board, room: &mut Room) -> ActionResponse {
    let (goal, now) = (Some(room.goal.clone()), room.clock.now());
    answer(board, &mut room.db, goal, ActionParams::LaunchHold {}, now)
}

fn answer(
    board: &Board,
    db: &mut Connection,
    goal: Option<String>,
    params: ActionParams,
    now: f64,
) -> ActionResponse {
    let facts = EngineFacts::new("run", 1.0);
    let request = ActionRequest {
        request_id: format!("hold-{now}"),
        action: params.action(),
        item_id: None,
        target: goal.map(|id| TargetRef {
            kind: Kind::Goal,
            id,
        }),
        params,
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    };
    board.answer(db, &facts, &request, 0, now).unwrap()
}

#[test]
fn a_held_design_waits_for_the_person_while_another_goal_goes_on() -> Test {
    let mut room = Room::new(ApprovalMode::Auto)?;
    let held = room.goal.clone();
    let script = Script::new(&[NO_QUESTIONS, &design("Notes")]);
    run_until_settled(&room, &script);
    // A second goal on screen 1, whose countdown ends at the same time.
    let other = room.start(ApprovalMode::Auto)?;
    script.say(NO_QUESTIONS);
    script.say(&design("Other notes"));
    run_until_settled(&room, &script);
    let deadline = |room: &Room, goal: &str| {
        let goal = load(&room.db, goal).unwrap().unwrap();
        (goal.session.phase, goal.session.countdown_deadline)
    };
    assert_eq!(deadline(&room, &held), (GoalPhase::Blueprint, Some(30.0)));
    assert_eq!(deadline(&room, &other), (GoalPhase::Blueprint, Some(30.0)));

    // One second before the end.
    room.clock.0.set(29.0);
    let done = hold(&mut room, &held);
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    assert_eq!(deadline(&room, &held), (GoalPhase::Blueprint, None));
    assert_eq!(deadline(&room, &other), (GoalPhase::Blueprint, Some(30.0)));
    assert_eq!(
        room.rows(),
        [TodoKind::Phase0Waiting],
        "it waits for the person"
    );

    // Each round is an engine that started again.
    script.say(&cards());
    for now in [30.0, 31.0, 10_000.0] {
        room.clock.0.set(now);
        run_until_settled(&room, &script);
        assert_eq!(
            deadline(&room, &held),
            (GoalPhase::Blueprint, None),
            "{now}"
        );
        if now == 30.0 {
            assert_eq!(deadline(&room, &other).0, GoalPhase::Launching);
            // Only the held goal is of interest from here on.
            session::cancel_session(&mut room.db, &other, now).map_err(|e| format!("{e:?}"))?;
        }
    }
    assert_eq!(
        hold(&mut room, &held).status,
        done.status,
        "again is harmless"
    );

    // Another version does not start it again either.
    let shown = room.goal().blueprint.ok_or("no design")?;
    assert!(shown.confirmed.is_none());
    let now = room.clock.now();
    drive::revise_blueprint(&mut room.db, &held, None, "Keep notes in JSON", now)
        .map_err(|e| format!("{e:?}"))?;
    script.say(&design("Notes in JSON"));
    run_until_settled(&room, &script);
    room.clock.0.set(20_000.0);
    run_until_settled(&room, &script);
    assert_eq!(deadline(&room, &held), (GoalPhase::Blueprint, None));
    let next = room.goal().blueprint.ok_or("no design")?;
    assert_eq!((next.version, next.confirmed), (2, None));

    // The person's own confirmation goes on as ever, and a hold after it comes too late.
    room.confirm();
    assert_eq!(room.phase(), GoalPhase::Preparing);
    let late = hold(&mut room, &held);
    assert_eq!(late.status, ActionStatus::Stale);
    let by = room.goal().blueprint.and_then(|b| b.confirmed);
    assert_eq!(by.map(|c| c.by).as_deref(), Some("human"));
    Ok(())
}

#[test]
fn a_hold_while_the_design_is_made_again_covers_the_next_version() -> Test {
    let mut room = Room::new(ApprovalMode::Auto)?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes")]);
    let id = room.goal.clone();
    // Too early: the goal is not on screen 1.
    assert_eq!(hold(&mut room, &id).status, ActionStatus::Stale);
    run_until_settled(&room, &script);
    room.clock.0.set(11.0);
    drive::revise_blueprint(&mut room.db, &id, None, "Keep notes in JSON", 11.0)
        .map_err(|e| format!("{e:?}"))?;
    assert!(room.goal().session.countdown_deadline.is_none());
    assert_eq!(hold(&mut room, &id).status, ActionStatus::Done);

    script.say(&design("Notes in JSON"));
    run_until_settled(&room, &script);
    room.clock.0.set(10_000.0);
    run_until_settled(&room, &script);
    let goal = room.goal();
    let bp = goal.blueprint.ok_or("no design")?;
    assert_eq!((goal.session.phase, bp.version), (GoalPhase::Blueprint, 2));
    assert!(goal.session.countdown_deadline.is_none() && bp.confirmed.is_none());
    Ok(())
}

/// §25.4 `p`: the countdown stops and the plan stays on screen 3. No card is made before the
/// person starts the goal, and then the cards run as in any launch.
#[test]
fn a_held_launch_keeps_the_plan_until_the_person_starts_it() -> Test {
    let mut room = Room::new(ApprovalMode::Auto)?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
    run_until_settled(&room, &script);
    assert_eq!(
        hold_launch(&Board::new(), &mut room).status,
        ActionStatus::Stale
    );
    room.clock.0.set(30.0);
    run_until_settled(&room, &script);
    assert_eq!(room.goal().session.countdown_deadline, Some(50.0));
    assert!(room.rows().is_empty(), "it counts down");

    let (handler, desk) = Desk::pair(room.paths.root.join("stop"), || 10.0);
    let facts = EngineFacts::new("run", 1.0);
    desk.board().publish(&room.db, &facts, 30.0)?;
    let peer = PeerContext::new(
        None,
        PeerVerdict {
            level: PeerLevel::Operate,
            reasons: Vec::new(),
            agent: None,
        },
    );
    let mut events = handler
        .subscribe(None, false, &peer)
        .map_err(|e| format!("{e:?}"))?;
    room.clock.0.set(49.0);
    let done = hold_launch(desk.board(), &mut room);
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    let sent: Vec<_> = std::iter::from_fn(|| events.next(Duration::ZERO).map(|e| e.body)).collect();
    let stop = UxEventBody::Countdown {
        goal_id: room.goal.clone(),
        purpose: "launch".to_owned(),
        deadline_at: None,
    };
    assert!(sent.contains(&stop), "{sent:?}");

    let cards_made = |room: &Room| -> Test<i64> {
        Ok(room.db.query_row(
            "SELECT count(*) FROM cards WHERE goal_id = ?1",
            [&room.goal],
            |r| r.get(0),
        )?)
    };
    let waits = |room: &Room| {
        let s = room.goal().session;
        assert_eq!(
            (s.phase, s.countdown_deadline),
            (GoalPhase::Launching, None)
        );
        assert!(s.plan.is_some());
        assert_eq!(room.rows(), [TodoKind::Phase0Waiting]);
    };
    // Each round is an engine that started again.
    for now in [50.0, 10_000.0] {
        room.clock.0.set(now);
        run_until_settled(&room, &script);
        waits(&room);
    }
    assert_eq!(
        hold_launch(&Board::new(), &mut room).status,
        ActionStatus::Done
    );
    assert_eq!(cards_made(&room)?, 0);

    // A plan made again after the stop does not start by itself either.
    let (id, now) = (room.goal.clone(), room.clock.now());
    drive::revise_plan(&mut room.db, &id, "Fewer cards", now).map_err(|e| format!("{e:?}"))?;
    assert!(room.rows().is_empty(), "the engine's turn");
    script.say(&cards());
    run_until_settled(&room, &script);
    room.clock.0.set(20_000.0);
    run_until_settled(&room, &script);
    waits(&room);

    session::launch_goal(&mut room.db, &id, LaunchMode::Now, 20_000.0)
        .map_err(|e| format!("{e:?}"))?;
    assert_eq!(room.phase(), GoalPhase::Running);
    let held: i64 =
        room.db
            .query_row("SELECT count(*) FROM cards WHERE state = 'held'", [], |r| {
                r.get(0)
            })?;
    assert_eq!((cards_made(&room)?, held), (3, 0));
    Ok(())
}

/// A hold changes nothing the design is made from, however often it comes.
#[test]
fn holds_neither_end_a_running_call_nor_pay_for_another() -> Test {
    let mut room = Room::new(ApprovalMode::Auto)?;
    let id = room.goal.clone();
    run_until_settled(&room, &Script::new(&[NO_QUESTIONS, &design("Notes")]));
    drive::revise_blueprint(&mut room.db, &id, None, "Keep notes in JSON", 11.0)
        .map_err(|e| format!("{e:?}"))?;
    let script = Script {
        waits: true,
        ..Script::default()
    };
    let mut db = orch_store::open(room.paths.db())?;
    let mut measure = || None;
    let mut resident = open(&room, &mut measure, &script);
    resident.step(&mut Nothing::default())?;
    assert!(resident.planning_busy());
    for now in [12.0, 13.0, 14.0] {
        room.clock.0.set(now);
        let done = hold_on(&Board::new(), &mut db, &id, now);
        assert_eq!(done.status, ActionStatus::Done, "{done:?}");
        for _ in 0..20 {
            resident.step(&mut Nothing::default())?;
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    script.say(&design("Notes in JSON"));
    settle(&mut resident);
    drop(resident);
    assert_eq!(script.asked().len(), 1);
    let goal = room.goal();
    let bp = goal.blueprint.ok_or("no design")?;
    assert_eq!((bp.version, bp.confirmed), (2, None));
    assert!(goal.session.countdown_deadline.is_none());
    Ok(())
}

#[test]
fn the_screens_see_a_stop_as_a_countdown_without_a_deadline() -> Test {
    let mut room = Room::new(ApprovalMode::Auto)?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes")]);
    run_until_settled(&room, &script);
    let (handler, desk) = Desk::pair(room.paths.root.join("stop"), || 10.0);
    let facts = EngineFacts::new("run", 1.0);
    desk.board().publish(&room.db, &facts, room.clock.now())?;
    let peer = PeerContext::new(
        None,
        PeerVerdict {
            level: PeerLevel::Operate,
            reasons: Vec::new(),
            agent: None,
        },
    );
    let mut events = handler
        .subscribe(None, false, &peer)
        .map_err(|e| format!("{e:?}"))?;
    let id = room.goal.clone();
    let now = room.clock.now();
    hold_on(desk.board(), &mut room.db, &id, now);
    let sent: Vec<_> = std::iter::from_fn(|| events.next(Duration::ZERO).map(|e| e.body)).collect();
    let stop = UxEventBody::Countdown {
        goal_id: id,
        purpose: "blueprint".to_owned(),
        deadline_at: None,
    };
    assert!(sent.contains(&stop), "{sent:?}");
    Ok(())
}

#[test]
fn a_hold_needs_auto_and_a_design() -> Test {
    let refused = |r: ActionResponse| {
        assert_eq!(r.status, ActionStatus::Rejected, "{r:?}");
        r.error.map(|e| e.code)
    };
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes")]);
    run_until_settled(&room, &script);
    let id = room.goal.clone();
    assert_eq!(room.phase(), GoalPhase::Blueprint);
    assert_eq!(refused(hold(&mut room, &id)).as_deref(), Some("refused"));

    let mut room = Room::new(ApprovalMode::Auto)?;
    let id = room.goal.clone();
    orch_store::write(&mut room.db, |tx| {
        v4::set_goal_phase(tx, &id, "blueprint", 11.0)
    })?;
    assert!(room.goal().blueprint.is_none());
    assert_eq!(refused(hold(&mut room, &id)).as_deref(), Some("refused"));
    assert!(room.goal().session.countdown_deadline.is_none());
    assert_eq!(
        refused(hold(&mut room, "G99")).as_deref(),
        Some("not_found")
    );
    assert_eq!(
        refused(hold(&mut room, "x")).as_deref(),
        Some("bad_request")
    );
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

/// A card of the goal that failed often enough to be held, with what its last attempt left. The
/// queue is paused, so that the only call is the one a person asks for.
fn held_card(room: &mut Room) -> Test {
    let goal = room.goal.clone();
    orch_store::write(&mut room.db, |tx| {
        tx.execute(
            "INSERT INTO lineages (id, repo_id, owns_paths, test_ids, strikes, held, created_at, updated_at) \
             VALUES ('L9', 'R1', '[]', '[]', 3, 1, 1, 1)",
            [],
        )?;
        tx.execute(
            "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
                                hold_reason, created_at, updated_at) \
             VALUES ('C00009', ?1, 'R1', 'L9', 'notes', 'chore', \
                     '{\"slug\":\"notes\",\"kind\":\"chore\",\"title\":\"Notes\",\
                      \"instructions\":\"Refuse an empty note\"}', \
                     'held', 'three failures', 1, 1)",
            [&goal],
        )?;
        let handoff = json!({"attempt": 3, "checks": [{"detail": "test_empty_note failed"}]});
        kv_set(tx, "card:C00009:handoff", &handoff, 1.0)?;
        crate::control::pause(tx, 5.0).map_err(|_| orch_store::StoreError::Invalid("pause"))
    })?;
    Ok(())
}

/// `hold_ask_ai` as the screen sends it.
fn ask_about(room: &mut Room) -> ActionResponse {
    let now = room.clock.now();
    let params = ActionParams::HoldAskAi {
        card_id: "C00009".to_owned(),
    };
    answer(&Board::new(), &mut room.db, None, params, now)
}

/// What the held card's row on the board and its diagnosis say about the question.
fn asked_about(room: &Room) -> (Option<CauseAskState>, Option<CauseAsk>) {
    let facts = EngineFacts::new("run", 1.0);
    let now = room.clock.now();
    let snapshot = crate::uxview::snapshot(&room.db, &facts, now, &mut Default::default()).unwrap();
    let row = snapshot.cards.iter().find(|c| c.card_id == "C00009");
    let report =
        crate::uxview::diagnosis::load_diagnosis(&room.db, "C00009", None, None, Vec::new())
            .unwrap();
    (
        row.and_then(|c| c.cause_ask),
        report.and_then(|r| r.cause_ask),
    )
}

const CAUSE: &str = r#"{"summary":"The card never says what an empty note is.","suggested_hint":"Refuse a note of spaces too."}"#;

#[test]
fn a_question_about_a_held_card_is_asked_once_and_its_answer_changes_nothing() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    held_card(&mut room)?;
    let script = Script::new(&[CAUSE]);
    // Nobody pressed the key yet.
    run_until_settled(&room, &script);
    assert!(script.asked().is_empty());
    assert_eq!(asked_about(&room), (None, None));

    assert_eq!(ask_about(&mut room).status, ActionStatus::Accepted);
    assert_eq!(asked_about(&room).0, Some(CauseAskState::Asked));
    room.clock.0.set(11.0);
    assert_eq!(ask_about(&mut room).status, ActionStatus::Accepted);
    let before = room.card();
    run_until_settled(&room, &script);

    let asked = script.asked();
    assert_eq!(asked.len(), 1, "one question, one call");
    for said in [
        "Refuse an empty note",
        "three failures",
        "test_empty_note failed",
    ] {
        assert!(asked[0].contains(said), "{said}");
    }
    assert_eq!(*script.trees.lock().unwrap(), [None], "an empty folder");
    let (row, ask) = asked_about(&room);
    let ask = ask.ok_or("no answer")?;
    assert_eq!(row, Some(CauseAskState::Answered));
    assert_eq!((ask.state, ask.asked_at), (CauseAskState::Answered, 10.0));
    let explain = ask.explain.ok_or("no explanation")?;
    assert_eq!(
        explain.summary.text(),
        "The card never says what an empty note is."
    );
    assert_eq!(
        explain.suggested_hint.text(),
        "Refuse a note of spaces too."
    );
    assert!(explain.summary.tainted() && explain.suggested_hint.tainted());
    assert!(explain.model.requested.is_some());
    // The card and what its next worker reads are as they were.
    assert_eq!(room.card(), before);
    let calls: i64 = room.db.query_row(
        "SELECT count(*) FROM ledger WHERE attempt_id IS NULL AND role_tag = 'plan' \
         AND goal_id = (SELECT goal_id FROM cards WHERE id = 'C00009')",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(calls, 1);

    // The hold is over, and with it what was said about it.
    room.db.execute(
        "UPDATE cards SET state = 'cancelled' WHERE id = 'C00009'",
        [],
    )?;
    run_until_settled(&room, &script);
    room.db
        .execute("UPDATE cards SET state = 'held' WHERE id = 'C00009'", [])?;
    assert_eq!(asked_about(&room), (None, None));
    Ok(())
}

/// §6.4: the change of a held card may be the very one its checks refused for a secret.
#[test]
fn a_question_about_a_held_card_shows_no_secret() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    held_card(&mut room)?;
    let key = format!("ghp_{}", "a1B2".repeat(9));
    room.db.execute(
        "UPDATE cards SET spec = json_set(spec, '$.instructions', ?1) WHERE id = 'C00009'",
        [format!("Log in with {key}")],
    )?;
    let card = read::get_card(&room.db, "C00009")?.ok_or("no card")?;
    let diff = format!(
        "diff --git a/a.py b/a.py\n--- a/a.py\n+++ b/a.py\n@@ -0,0 +1 @@\n+KEY = \"{key}\"\n"
    );
    let asked = prompt::cause(&card, None, Some(diff.as_bytes()));
    assert!(!asked.contains(&key));
    assert_eq!(asked.matches("[REDACTED:").count(), 2, "{asked}");
    Ok(())
}

#[test]
fn a_question_without_a_usable_answer_says_so_and_can_be_asked_again() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    held_card(&mut room)?;
    let long = json!({"summary": "s", "suggested_hint": "h".repeat(2_001)}).to_string();
    let script = Script::new(&["Try again", &long, CAUSE]);
    let failed = |room: &Room| {
        let (row, ask) = asked_about(room);
        assert_eq!(row, Some(CauseAskState::Failed));
        ask.and_then(|a| a.failed).map(|m| m.key)
    };
    for _ in 0..2 {
        assert_eq!(ask_about(&mut room).status, ActionStatus::Accepted);
        run_until_settled(&room, &script);
        assert_eq!(failed(&room), Some(MessageKey::CauseAskNoAnswer));
    }
    room.db.execute("UPDATE offerings SET disabled = 1", [])?;
    assert_eq!(ask_about(&mut room).status, ActionStatus::Accepted);
    run_until_settled(&room, &script);
    assert_eq!(failed(&room), Some(MessageKey::CauseAskNoRoute));
    assert_eq!(script.asked().len(), 2);

    room.db.execute("UPDATE offerings SET disabled = 0", [])?;
    assert_eq!(ask_about(&mut room).status, ActionStatus::Accepted);
    run_until_settled(&room, &script);
    assert_eq!(asked_about(&room).0, Some(CauseAskState::Answered));
    Ok(())
}

#[test]
fn a_question_a_stop_interrupts_is_asked_by_the_next_manager() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    held_card(&mut room)?;
    let script = Script {
        waits: true,
        ..Script::default()
    };
    assert_eq!(ask_about(&mut room).status, ActionStatus::Accepted);
    {
        let mut measure = || None;
        let mut resident = open(&room, &mut measure, &script);
        resident.step(&mut Nothing::default())?;
        assert!(resident.planning_busy());
        resident.request_stop();
        while resident.step(&mut Nothing::default())? != Tick::Stopped {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    assert_eq!(asked_about(&room).0, Some(CauseAskState::Asked));
    script.say(CAUSE);
    run_until_settled(&room, &script);
    assert_eq!(script.asked().len(), 2);
    assert_eq!(asked_about(&room).0, Some(CauseAskState::Answered));

    // A full stop runs no model, and a card that is not held has no cause to ask for.
    orch_store::write(&mut room.db, |tx| {
        crate::control::stop(tx, "all", None, 0, 12.0)
            .map_err(|_| orch_store::StoreError::Invalid("stop"))
    })?;
    room.clock.0.set(13.0);
    assert_eq!(ask_about(&mut room).status, ActionStatus::Rejected);
    room.db
        .execute("UPDATE cards SET state = 'ready' WHERE id = 'C00009'", [])?;
    room.clock.0.set(14.0);
    assert_eq!(ask_about(&mut room).status, ActionStatus::Stale);
    Ok(())
}

#[test]
fn a_goal_without_a_free_account_says_why_and_goes_on_when_one_is_back() -> Test {
    let room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::new(&[QUESTIONS]);
    room.exhaust(500.0)?;
    // The row, and why each account is passed over and until when.
    let waits = |room: &Room| {
        let rows = room.decide_now();
        // An account without a login has a row of its own beside the goal's.
        let login = |k| matches!(k, TodoKind::AgyLogin | TodoKind::CredentialMissing);
        let shown = rows.iter().filter(|i| !login(i.kind));
        let shown = shown.map(|i| (i.kind, i.title.key, i.created_at));
        assert_eq!(
            shown.collect::<Vec<_>>(),
            [(
                TodoKind::Phase0Waiting,
                MessageKey::TodoPhase0WaitingNoRouteTitle,
                10.0
            )]
        );
        let wait = room.goal().session.waiting.unwrap();
        assert!(!wait.skipped.is_empty());
        let reasons: BTreeSet<_> = wait.skipped.iter().map(|s| s.reason.key.as_str()).collect();
        (reasons.into_iter().collect::<Vec<_>>(), wait.retry_at)
    };
    run_until_settled(&room, &script);
    assert_eq!(room.phase(), GoalPhase::Intake);
    assert_eq!(
        waits(&room),
        (vec!["route.skip.limit_exhausted"], Some(500.0))
    );
    let wait = drive::load(&room.db, &room.goal, Step::Questions)?.wait;
    assert_eq!(wait.and_then(|w| w.until), Some(500.0));

    // The same reason is written once. Another one takes its place and keeps the row's age.
    room.clock.0.set(100.0);
    run_until_settled(&room, &script);
    assert_eq!(room.reasons()?.len(), 1);
    // A manager that starts tries a route without a login again, so this one is running by then.
    let mut measure = || None;
    let mut resident = open(&room, &mut measure, &script);
    room.db.execute(
        "UPDATE offerings SET disabled = 1, disabled_reason = 'worker login required'",
        [],
    )?;
    settle(&mut resident);
    drop(resident);
    assert_eq!(waits(&room), (vec!["route.skip.login_needed"], None));
    room.db
        .execute("UPDATE offerings SET disabled_reason = 'by hand'", [])?;
    run_until_settled(&room, &script);
    assert_eq!(waits(&room), (vec!["route.skip.turned_off"], None));
    assert!(script.asked().is_empty());

    room.db.execute("UPDATE offerings SET disabled = 0", [])?;
    room.clock.0.set(500.0);
    run_until_settled(&room, &script);
    assert_eq!(room.phase(), GoalPhase::Questioning);
    assert_eq!(room.goal().session.waiting, None);
    let title = MessageKey::TodoPhase0WaitingTitle;
    assert_eq!(room.decide_now()[0].title.key, title);
    Ok(())
}

#[test]
fn a_goal_whose_first_call_finds_no_login_asks_for_one() -> Test {
    let room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::default();
    let lost = Err(WorkerFailure::LoginRequired);
    script.answers.lock().unwrap().push_back(lost);
    let mut measure = || None;
    let mut resident = open(&room, &mut measure, &script);
    for now in [10.0, 71.0, 132.0] {
        room.clock.0.set(now);
        settle(&mut resident);
    }
    assert_eq!(script.asked().len(), 1);
    let row = room.decide_now().pop().ok_or("no row")?;
    assert_eq!(row.title.key, MessageKey::TodoPhase0WaitingNoRouteTitle);
    let skipped = room.goal().session.waiting.ok_or("no wait")?.skipped;
    assert_eq!(skipped[0].reason.key, MessageKey::RouteSkipLoginNeeded);
    let wait = drive::load(&room.db, &room.goal, Step::Questions)?.wait;
    assert_eq!(wait.and_then(|w| w.until), Some(10.0 + ROUTE_REST_S));

    // The route is tried again by itself.
    script.say(QUESTIONS);
    room.clock.0.set(11.0 + ROUTE_REST_S);
    settle(&mut resident);
    assert_eq!(room.phase(), GoalPhase::Questioning);
    Ok(())
}

/// A room whose planning calls may use `offerings`, in this order.
fn room_planned_by(offerings: &str) -> Test<Room> {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let (_, others) = apply::tests::ROUTES
        .split_once("[roles.test]")
        .ok_or("no roles")?;
    let text = format!("[roles.plan]\nofferings = [{offerings}]\n[roles.test]{others}");
    let policy = apply::tests::folder("[hosts.mac]\nkind = 'mac'\n", &text);
    let plan = apply::plan(&room.db, policy.path())?;
    apply::apply(&mut room.db, policy.path(), &plan.hash, 1.0)?;
    Ok(room)
}

/// The harness and the effort of each call so far.
fn used(room: &Room) -> Test<Vec<String>> {
    let mut q = room.db.prepare(
        "SELECT o.harness || ' ' || COALESCE(o.effort, '-') FROM ledger l
         JOIN offerings o ON o.id = l.offering_id ORDER BY l.rowid",
    )?;
    let ids = q.query_map([], |r| r.get(0))?;
    Ok(ids.collect::<std::result::Result<_, _>>()?)
}

const MAX: &str = "{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' }";
const HIGH: &str =
    "{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'high' }";
const OTHER: &str = "{ harness = 'agy', route = 'google_plan', model = 'other' }";

/// A provider that is out for long looks like a passing failure each time (§5). Routes that
/// differ only in the model or the effort are one account (§4.2).
#[test]
fn an_account_that_fails_three_times_in_a_row_gives_way_to_the_next_one() -> Test {
    for (offerings, next) in [
        (MAX.to_owned(), None),
        (format!("{MAX}, {HIGH}"), None),
        (format!("{MAX}, {OTHER}"), Some("agy -")),
        (format!("{MAX}, {HIGH}, {OTHER}"), Some("agy -")),
    ] {
        let room = room_planned_by(&offerings)?;
        let script = Script::default();
        let mut measure = || None;
        let mut resident = open(&room, &mut measure, &script);
        let waits = |room: &Room| {
            let mut rows = room.decide_now().into_iter();
            rows.any(|i| i.title.key == MessageKey::TodoPhase0WaitingNoRouteTitle)
        };
        for now in [10.0, 71.0, 132.0] {
            assert!(!waits(&room), "it is only tried again");
            room.clock.0.set(now);
            settle(&mut resident);
        }
        assert_eq!(used(&room)?, ["claude max"; 3], "{offerings}");
        script.say(QUESTIONS);
        room.clock.0.set(193.0);
        settle(&mut resident);
        if let Some(next) = next {
            assert_eq!(used(&room)?[3..], [next], "{offerings}");
        } else {
            assert!(waits(&room), "nobody is left to ask: {offerings}");
            let wait = drive::load(&room.db, &room.goal, Step::Questions)?.wait;
            assert_eq!(wait.and_then(|w| w.until), Some(132.0 + ROUTE_REST_S));
            room.clock.0.set(131.0 + ROUTE_REST_S);
            settle(&mut resident);
            assert_eq!(used(&room)?.len(), 3, "{offerings}");
            room.clock.0.set(133.0 + ROUTE_REST_S);
            settle(&mut resident);
        }
        assert_eq!(room.phase(), GoalPhase::Questioning);
    }
    Ok(())
}

/// The failures of an account count together, whichever of its routes was asked.
#[test]
fn the_failures_of_two_routes_of_one_account_count_together() -> Test {
    let room = room_planned_by(&format!("{MAX}, {HIGH}, {OTHER}"))?;
    let script = Script::default();
    let mut measure = || None;
    let mut resident = open(&room, &mut measure, &script);
    for now in [10.0, 71.0, 132.0, 193.0] {
        room.clock.0.set(now);
        if now == 132.0 {
            let max = "UPDATE offerings SET disabled = 1 WHERE effort = 'max'";
            room.db.execute(max, [])?;
        }
        settle(&mut resident);
    }
    let asked = ["claude max", "claude max", "claude high", "agy -"];
    assert_eq!(used(&room)?, asked);
    Ok(())
}

/// What one route alone is to blame for leaves the other routes of its account free.
#[test]
fn a_failure_of_one_route_leaves_the_others_of_its_account() -> Test {
    for failure in [
        WorkerFailure::ModelUnavailable,
        WorkerFailure::PolicyBlock,
        WorkerFailure::Timeout,
    ] {
        let room = room_planned_by(&format!("{MAX}, {HIGH}, {OTHER}"))?;
        let script = Script::default();
        script.answers.lock().unwrap().push_back(Err(failure));
        script.say(QUESTIONS);
        let mut measure = || None;
        let mut resident = open(&room, &mut measure, &script);
        for now in [10.0, 71.0] {
            room.clock.0.set(now);
            settle(&mut resident);
        }
        assert_eq!(used(&room)?, ["claude max", "claude high"], "{failure:?}");
        assert_eq!(room.phase(), GoalPhase::Questioning);
    }
    Ok(())
}

/// The one login home of an account is in use while a worker or a judge runs on it.
#[test]
fn an_account_whose_login_home_is_in_use_is_asked_again_each_minute() -> Test {
    let room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::default();
    let (failed, busy) = (WorkerFailure::Transient, WorkerFailure::SeatBusy);
    let answers = [failed, busy, failed, busy, busy].map(Err);
    script.answers.lock().unwrap().extend(answers);
    script.say(QUESTIONS);
    let mut measure = || None;
    let mut resident = open(&room, &mut measure, &script);
    for (calls, now) in (1..).zip([10.0, 71.0, 132.0, 193.0, 254.0, 315.0]) {
        room.clock.0.set(now);
        settle(&mut resident);
        assert_eq!(script.asked().len(), calls);
        assert!(calls == 6 || room.rows().is_empty(), "nobody has to act");
    }
    assert_eq!(room.phase(), GoalPhase::Questioning);
    Ok(())
}

#[test]
fn two_unreadable_lists_of_questions_are_named_in_the_log() -> Test {
    let room = Room::new(ApprovalMode::ReviewImportant)?;
    run_until_settled(&room, &Script::new(&["nonsense", "{}", &design("Notes")]));
    assert_eq!(room.phase(), GoalPhase::Blueprint);
    assert_eq!(room.reasons()?, ["no usable questions"]);
    Ok(())
}

#[test]
fn auto_stops_at_two_unreadable_designs_until_the_person_asks_again() -> Test {
    let mut room = Room::new(ApprovalMode::Auto)?;
    let script = Script::new(&[NO_QUESTIONS, "nonsense", "{}"]);
    run_until_settled(&room, &script);
    let goal = room.goal();
    assert_eq!(goal.session.phase, GoalPhase::Blueprint);
    assert!(goal.blueprint.is_none());
    assert!(goal.session.countdown_deadline.is_none());
    assert_eq!(room.rows(), [TodoKind::PlanFailed], "the failure shows");
    assert_eq!(script.asked().len(), 3, "it stops asking");

    // The person asks for another one, and Auto goes on with that.
    let (id, now) = (room.goal.clone(), room.clock.now());
    drive::revise_blueprint(&mut room.db, &id, None, "Keep notes in JSON", now)
        .map_err(|e| format!("{e:?}"))?;
    script.say(&design("Notes in JSON"));
    run_until_settled(&room, &script);
    let goal = room.goal();
    let bp = goal.blueprint.ok_or("no design")?;
    assert_eq!(
        (bp.version, bp.summary.headline.text.as_str()),
        (1, "Notes in JSON")
    );
    assert!(goal.session.countdown_deadline.is_some());
    let last = script.asked().pop().ok_or("not asked")?;
    assert!(last.contains("Keep notes in JSON"));
    Ok(())
}

#[test]
fn a_refused_plan_goes_back_with_the_reason_of_each_problem() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    // The build card of M3 names the end-to-end card as its test card.
    let bad = json!({"cards": [
        card("add-test", "test", "M1", "add-test", false),
        card("add", "build", "M1", "add-test", false),
        card("whole-test", "test", "M3", "whole-test", true),
        card("docs", "build", "M3", "whole-test", false),
    ]})
    .to_string();
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &bad, &cards()]);
    run_until_settled(&room, &script);
    room.confirm();
    run_until_settled(&room, &script);

    let asked = script.asked();
    assert!(asked[2].contains("no build card names it"), "{}", asked[2]);
    assert!(
        asked[3].contains("bad_acceptance_card at cards.docs: AcceptanceCardEndToEnd"),
        "{}",
        asked[3]
    );
    Ok(())
}

/// The end-to-end card waits for every build card, so a card that waits for it never starts.
#[test]
fn a_plan_with_a_card_that_waits_for_the_end_to_end_card_goes_back() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let mut docs = card("docs", "build", "M1", "add-test", false);
    docs["depends_on"] = json!(["whole-test"]);
    let bad = json!({"cards": [
        card("add-test", "test", "M1", "add-test", false),
        docs,
        card("whole-test", "test", "M3", "whole-test", true),
    ]})
    .to_string();
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &bad, &cards()]);
    run_until_settled(&room, &script);
    room.confirm();
    run_until_settled(&room, &script);

    let asked = script.asked();
    assert_eq!(asked.len(), 4, "the plan was taken");
    assert!(asked[3].contains("depends_on_end_to_end"), "{}", asked[3]);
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
    // Nobody looks at the screen, so nothing counts down and a person starts the goal.
    assert_eq!(room.rows(), [TodoKind::Phase0Waiting]);
    Ok(())
}

/// The answer to the person's own card file for the goal of `room`.
fn replaced(room: &mut Room, cards_json: String) -> Test<ActionResponse> {
    replaced_from(room, cards_json, None)
}

/// As [`replaced`], for a file that was made from the cards with the hash `base_hash`.
fn replaced_from(
    room: &mut Room,
    cards_json: String,
    base_hash: Option<String>,
) -> Test<ActionResponse> {
    let params = ActionParams::LaunchReplaceCards {
        cards_json,
        base_hash,
    };
    let req = ActionRequest {
        request_id: "replace".into(),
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
    };
    let (facts, now) = (EngineFacts::new("run", 1.0), room.clock.now());
    let answer = Board::new().answer(&mut room.db, &facts, &req, 0, now);
    answer.map_err(|e| format!("{e:?}").into())
}

#[test]
fn a_card_file_of_the_person_is_checked_before_it_replaces_the_plan() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
    run_until_settled(&room, &script);
    room.confirm();
    run_until_settled(&room, &script);
    let before = room.goal().session.plan;
    let id = room.goal.clone();
    let mut refused = |file: &str| -> Test<Vec<Violation>> {
        match replaced(&mut room, file.to_owned())?.result {
            Some(ActionResult::Violations { violations }) => Ok(violations),
            other => Err(format!("{other:?}").into()),
        }
    };
    let bad = r#"[{"slug":"a","kind":"build","title":"t","instructions":"i"}]"#;
    assert!(!refused(bad)?.is_empty());
    // What the JSON reader says of it is a sentence in English, not a name in the file.
    let wrong = refused("[{")?;
    assert_eq!(
        (wrong[0].code.as_str(), &wrong[0].reason),
        ("bad_json", &None)
    );
    let bad = cards().replacen("\"Do it\"", "\"Do it\", \"owner\": \"me\"", 1);
    let wrong = refused(&bad)?;
    let own = wrong[0].reason.as_ref().map(|r| r.origin);
    assert_eq!(own, Some(TextOrigin::Human));
    // Each line names the key it is about, not only what is wrong with it.
    let found: Vec<_> = wrong
        .iter()
        .map(|v| (v.code.as_str(), v.reason.as_ref().map(|r| r.text())))
        .collect();
    assert_eq!(found[0], ("unknown_key", Some("owner")), "{wrong:?}");
    assert!(
        found.iter().all(|(_, reason)| reason.is_some()),
        "{wrong:?}"
    );
    assert_eq!(room.goal().session.plan, before);

    let specs = session::load_plan_specs(&room.db, &id)?.ok_or("no cards")?;
    let mut file: Vec<_> = specs
        .iter()
        .map(super::super::codec::spec_to_value)
        .collect();
    file[0]["title"] = json!("My own title");
    let file = serde_json::Value::Array(file).to_string();
    let answer = replaced(&mut room, file)?;
    assert_eq!(answer.status, ActionStatus::Done, "{answer:?}");
    let s = room.goal().session;
    assert_eq!(s.phase, GoalPhase::Launching);
    assert_eq!(s.plan.ok_or("no plan")?.cards[0].title.text, "My own title");
    Ok(())
}

/// The plan as the text a person edits (§27.10 `CardSpecView`), and back.
#[test]
fn an_edited_plan_replaces_only_the_plan_it_was_made_from() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
    run_until_settled(&room, &script);
    let id = room.goal.clone();
    assert_eq!(card_spec::plan(&room.db, &id)?, None);
    room.confirm();
    run_until_settled(&room, &script);
    let shown = card_spec::plan(&room.db, &id)?.ok_or("no cards")?;
    assert_eq!(shown.hash, crate::hex::sha256(&shown.cards_json));
    assert_eq!(shown.card_id, None);

    let mine = shown.cards_json.replacen("Do it", "Do it well", 1);
    let answer = replaced_from(&mut room, mine.clone(), Some(shown.hash.clone()))?;
    assert_eq!(answer.status, ActionStatus::Done, "{answer:?}");
    let now = card_spec::plan(&room.db, &id)?.ok_or("no cards")?;
    assert_eq!(now.cards_json, mine);
    // The same edit again was made from the plan before this one.
    let answer = replaced_from(&mut room, shown.cards_json, Some(shown.hash))?;
    assert_eq!(answer.status, ActionStatus::Stale);
    assert_eq!(card_spec::plan(&room.db, &id)?, Some(now));
    Ok(())
}

/// The packages of an existing project are installed on screen 2. What the installer said is
/// shown, and the person can try again after a change (§25.3).
#[test]
fn packages_that_cannot_be_installed_stop_the_preparation() -> Test {
    let Some(python) = crate::manager::local::test_python::python() else {
        return Ok(());
    };
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    room.python = python.to_path_buf();
    room.speaks(&["python"])?;
    let source = existing(&room)?;
    fs::write(source.join("notes.py"), "NOTES = []\n")?;
    fs::write(source.join("requirements.txt"), "--no-index\nnot-here==1\n")?;
    git(&source, &["add", "-A"]);
    git(&source, &["commit", "-q", "-m", "Start"]);
    let script = Script::new(&[NO_QUESTIONS, &design("Notes")]);
    run_until_settled(&room, &script);
    room.confirm();
    run_until_settled(&room, &script);
    let s = room.goal().session;
    assert_eq!(s.phase, GoalPhase::PrepFailed);
    let shown = s.prepare.ok_or("no progress")?;
    assert!(
        shown
            .steps
            .contains(&(PrepareStep::Environment, StepStatus::Failed))
    );
    let detail = shown.failed_detail.ok_or("no detail")?;
    assert_eq!(detail.key, MessageKey::PrepareDetailInstallFailed);
    let log: String = shown.log_tail.iter().map(|l| l.text.as_str()).collect();
    assert!(log.contains("not-here"), "{log}");

    fs::remove_file(source.join("requirements.txt"))?;
    git(&source, &["commit", "-q", "-a", "-m", "Need nothing"]);
    let (id, now) = (room.goal.clone(), room.clock.now());
    session::prepare_retry(&mut room.db, &id, now).map_err(|e| format!("{e:?}"))?;
    script.say(&cards());
    run_until_settled(&room, &script);
    assert_eq!(room.phase(), GoalPhase::Launching);
    let steps = room.goal().session.prepare.ok_or("no progress")?.steps;
    assert!(steps.contains(&(PrepareStep::Environment, StepStatus::Skipped)));
    Ok(())
}

/// The packages a design names are in the first commit, installed before the work starts
/// (§25.3). The one here comes from a folder and is called pytest, so that the installation
/// needs no network for it either.
#[test]
fn the_packages_of_a_design_are_installed_and_go_into_the_seed_commit() -> Test {
    let Some(python) = crate::manager::local::test_python::python() else {
        return Ok(());
    };
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    room.python = python.to_path_buf();
    room.speaks(&["python"])?;
    let source = existing(&room)?;
    let wheels = tempfile::tempdir()?;
    let wheel = "
import sys, zipfile
with zipfile.ZipFile(sys.argv[1] + '/pytest-99-py3-none-any.whl', 'w') as z:
    info = 'pytest-99.dist-info/'
    z.writestr('pytest.py', '')
    z.writestr(info + 'METADATA', 'Metadata-Version: 2.1\\nName: pytest\\nVersion: 99\\n')
    z.writestr(info + 'WHEEL', 'Wheel-Version: 1.0\\nRoot-Is-Purelib: true\\nTag: py3-none-any\\n')
    z.writestr(info + 'RECORD', '')
";
    let made = std::process::Command::new(&*python)
        .args(["-I", "-c", wheel])
        .arg(wheels.path())
        .status()?;
    assert!(made.success());
    let own = format!("--no-index\n--find-links {}\n", wheels.path().display());
    fs::write(source.join("notes.py"), "NOTES = []\n")?;
    fs::write(source.join("requirements.txt"), &own)?;
    git(&source, &["add", "-A"]);
    git(&source, &["commit", "-q", "-m", "Start"]);

    let mut answer: serde_json::Value = serde_json::from_str(&design("Notes"))?;
    answer["packages"] = json!([{"name": "pytest", "versions": "==99"}]);
    let script = Script::new(&[NO_QUESTIONS, &answer.to_string()]);
    run_until_settled(&room, &script);
    let bp = room.goal().blueprint.ok_or("no design")?;
    let named = &bp.contracts.environment.packages;
    assert_eq!(named.len(), 1);
    assert_eq!(named[0].ecosystem, orch_contract::Ecosystem::Pypi);
    assert_eq!(named[0].approved_by, "blueprint_confirm");
    assert_eq!(validate_blueprint(&bp), []);

    room.confirm();
    script.say(&cards());
    run_until_settled(&room, &script);
    let prepared = room.goal().session.prepare.ok_or("no progress")?;
    let ready = (PrepareStep::Environment, StepStatus::Ok);
    assert!(prepared.steps.contains(&ready), "{prepared:?}");
    let canonical = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
    let main = main_tree(&canonical).ok_or("no main")?;
    let tree = canonical.ls_tree(&main)?;
    let entry = &tree[std::ffi::OsStr::new("requirements.txt")];
    let text = canonical.blob_text(&entry.oid, 4096)?.text;
    assert_eq!(text, format!("{own}pytest==99\n"));
    Ok(())
}

#[test]
fn a_failed_baseline_offers_the_repair_which_makes_a_new_design() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes")]);
    run_until_settled(&room, &script);
    room.python("echo 'no such module' >&2; exit 1")?;
    room.confirm();
    run_until_settled(&room, &script);
    let s = room.goal().session;
    assert_eq!(s.phase, GoalPhase::PrepFailed);
    assert_eq!(s.failure.map(|f| f.menu), Some("prepare".to_owned()));
    let shown = s.prepare.ok_or("no steps")?;
    assert!(
        shown
            .steps
            .contains(&(PrepareStep::Canonical, StepStatus::Ok))
    );
    assert!(
        shown
            .steps
            .contains(&(PrepareStep::Baseline, StepStatus::Failed))
    );
    let why = shown.failed_detail.ok_or("no cause")?;
    assert_eq!(why.key, MessageKey::PrepareDetailCheckFailed);
    assert!(why.args.contains_key("check_id"));
    assert_eq!(
        shown.log_tail.last().map(|l| l.text()),
        Some("no such module")
    );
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
fn a_git_failure_shows_the_step_it_stopped_and_its_cause() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?.over_a_repository()?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes")]);
    run_until_settled(&room, &script);
    room.db
        .execute("UPDATE repos SET default_branch = 'gone'", [])?;
    room.confirm();
    run_until_settled(&room, &script);
    let s = room.goal().session;
    assert_eq!(s.phase, GoalPhase::PrepFailed);
    let shown = s.prepare.ok_or("no steps")?;
    assert_eq!(shown.steps[0], (PrepareStep::Canonical, StepStatus::Failed));
    assert_eq!(shown.steps[1], (PrepareStep::SeedTree, StepStatus::Pending));
    let why = shown.failed_detail.ok_or("no cause")?;
    assert_eq!(why.key, MessageKey::PrepareDetailGitError);
    let log = shown.log_tail.first().ok_or("no log")?;
    assert!(log.text().contains("no branch gone"), "{}", log.text());
    Ok(())
}

/// Step until `done`, while the manager's thread stays free.
fn step_until(resident: &mut Resident<'_, Nothing>, done: impl Fn() -> bool) {
    for _ in 0..5_000 {
        resident.step(&mut Nothing::default()).unwrap();
        if done() {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("it never came");
}

fn status_of(room: &Room, step: PrepareStep) -> Option<StepStatus> {
    let steps = room.goal().session.prepare?.steps;
    steps.iter().find(|(s, _)| *s == step).map(|(_, st)| *st)
}

#[test]
fn the_steps_show_while_the_preparation_runs() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
    run_until_settled(&room, &script);
    let go = room.python.with_file_name("go");
    room.python(&format!(
        "while [ ! -e '{}' ]; do sleep 0.02; done",
        go.display()
    ))?;
    room.confirm();
    let mut measure = || None;
    let mut resident = open(&room, &mut measure, &script);
    step_until(&mut resident, || {
        status_of(&room, PrepareStep::Baseline) == Some(StepStatus::Running)
    });
    assert_eq!(room.phase(), GoalPhase::Preparing);
    let tree = status_of(&room, PrepareStep::SeedTree);
    assert_eq!(tree, Some(StepStatus::Ok));
    let commit = status_of(&room, PrepareStep::SeedCommit);
    assert_eq!(commit, Some(StepStatus::Pending));
    fs::write(&go, "")?;
    settle(&mut resident);
    assert_eq!(room.phase(), GoalPhase::Launching);
    Ok(())
}

#[test]
fn a_changed_repository_ends_the_preparation_which_starts_again_once_accepted() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
    run_until_settled(&room, &script);
    room.python("sleep 100")?;
    room.confirm();
    let mut other = orch_store::open(room.paths.db())?;
    let mut measure = || None;
    let mut resident = open(&room, &mut measure, &script);
    step_until(&mut resident, || {
        status_of(&room, PrepareStep::Baseline) == Some(StepStatus::Running)
    });
    orch_store::write(&mut other, |tx| {
        let changes = ["hooks: added post-checkout".to_owned()];
        crate::control::stop_for_repository(tx, "R1", &changes, None, 11.0)
            .map_err(|_| orch_store::StoreError::Invalid("pause"))
    })?;
    let started = Instant::now();
    settle(&mut resident);
    assert!(started.elapsed() < Duration::from_secs(50));
    // Main did not move, and nothing failed that a person would have to repair.
    let git = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
    assert!(main_tree(&git).is_none());
    assert_eq!(room.phase(), GoalPhase::Preparing);

    room.python_exits(0)?;
    orch_store::write(&mut other, |tx| {
        crate::control::resume(tx, "repo", Some("R1"), 12.0)
            .map_err(|_| orch_store::StoreError::Invalid("resume"))
    })?;
    settle(&mut resident);
    assert_eq!(room.phase(), GoalPhase::Launching);
    Ok(())
}

#[test]
fn a_stop_ends_the_check_and_the_next_manager_prepares_again() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
    run_until_settled(&room, &script);
    room.python("sleep 100")?;
    room.confirm();
    {
        let mut measure = || None;
        let mut resident = open(&room, &mut measure, &script);
        step_until(&mut resident, || {
            status_of(&room, PrepareStep::Baseline) == Some(StepStatus::Running)
        });
        let started = Instant::now();
        resident.request_stop();
        while resident.step(&mut Nothing::default())? != Tick::Stopped {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(started.elapsed() < Duration::from_secs(50));
    }
    assert_eq!(room.phase(), GoalPhase::Preparing);
    room.python_exits(0)?;
    run_until_settled(&room, &script);
    assert_eq!(room.phase(), GoalPhase::Launching);
    Ok(())
}

impl Room {
    fn source(&self) -> Test<PathBuf> {
        let source: String = self
            .db
            .query_row("SELECT source_path FROM repos", [], |r| r.get(0))?;
        Ok(source.into())
    }

    /// Make the person's folder a repository that holds `notes.txt`.
    fn over_a_repository(self) -> Test<Self> {
        let source = self.source()?;
        let git = |args: &[&str]| -> Test {
            let done = std::process::Command::new("git")
                .args(["-c", "user.name=Ana", "-c", "user.email=ana@home"])
                .args(args)
                .current_dir(&source)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()?;
            assert!(done.status.success(), "{args:?}");
            Ok(())
        };
        fs::write(source.join("notes.txt"), "mine\n")?;
        git(&["init", "-q", "-b", "main"])?;
        git(&["add", "-A"])?;
        git(&["commit", "-q", "-m", "mine"])?;
        self.db.execute(
            "UPDATE phase0_sessions SET folder_json = json_set(folder_json, '$.kind', 'git')",
            [],
        )?;
        Ok(self)
    }

    /// Confirm the design over that repository, whose baseline check fails.
    fn failed_over_a_repository() -> Test<Self> {
        let mut room = Self::new(ApprovalMode::ReviewImportant)?.over_a_repository()?;
        let script = Script::new(&[NO_QUESTIONS, &design("Notes")]);
        run_until_settled(&room, &script);
        room.python_exits(1)?;
        room.confirm();
        run_until_settled(&room, &script);
        assert_eq!(room.phase(), GoalPhase::PrepFailed);
        Ok(room)
    }
}

#[test]
fn a_cancelled_preparation_leaves_nothing_in_a_canonical_repository_only_it_used() -> Test {
    let mut room = Room::failed_over_a_repository()?;
    room.db
        .execute("UPDATE goals SET phase = 'cancelled' WHERE id = 'G1'", [])?;
    let git = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
    let main = git.rev_parse("refs/heads/main")?;
    // An earlier goal that was cancelled too was prepared to the end.
    orch_store::write(&mut room.db, |tx| {
        seed::remember_main(tx, "R1", &[Some(main)], 10.0)
    })?;

    let cancel = ActionParams::PrepareCancel {};
    let done = room.answer("c-1", TodoKind::PrepFailed, cancel);
    assert_eq!(done.status, ActionStatus::Done);
    assert_eq!(room.phase(), GoalPhase::Cancelled);
    assert!(git.list_refs("refs")?.is_empty());
    let objects = git.run(&["count-objects", "-v"], crate::gitops::Run::default())?;
    let objects = String::from_utf8(objects.stdout)?;
    assert!(
        objects.contains("count: 0\n") && objects.contains("in-pack: 0\n"),
        "{objects}"
    );
    // The next goal is the first one again, and nobody has to accept that `main` is gone.
    assert!(seed::is_known_main(&room.db, "R1", None)?);
    // The repository is still the registered one, and the person's folder is as it was.
    crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
    let source = room.source()?;
    assert_eq!(fs::read_to_string(source.join("notes.txt"))?, "mine\n");
    assert!(crate::phase0::folder::has_branch(&source, "main"));
    Ok(())
}

/// The person gives up the only goal that was prepared. Whether the manager emptied the canonical
/// repository then or its `main` was gone before that, the next goal is the first one again. The
/// record still has the old `main`, as managers have left it that long.
#[test]
fn the_goal_after_the_only_prepared_one_was_cancelled_starts_a_new_project() -> Test {
    for lost in [false, true] {
        let mut room = Room::new(ApprovalMode::ReviewImportant)?;
        room.db
            .execute("UPDATE goals SET phase = 'cancelled' WHERE id = 'G1'", [])?;
        let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
        run_until_settled(&room, &script);
        room.confirm();
        run_until_settled(&room, &script);
        assert_eq!(room.phase(), GoalPhase::Launching);
        let git = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
        let main = git.rev_parse("refs/heads/main")?;
        let key = "repo:R1:known_main";
        let record = read::kv_get(&room.db, key)?.ok_or("no record")?;
        assert_eq!(record["commits"], json!([main]));

        room.clock.0.set(30.0);
        room.back_to_the_design()?;
        if lost {
            git.delete_ref("refs/heads/main", Some(&main))?;
            run_until_settled(&room, &script);
            let stop = crate::control::repository_stop(&room.db)?.ok_or("no stop")?;
            assert_eq!(stop["changes"], json!(["main: removed"]));
        }
        let cancel = ActionParams::BlueprintCancel {};
        let board = Board::new();
        let asked = room.send_to(&board, "c-1", None, cancel);
        let challenge_id = asked.challenge.ok_or("no confirmation")?.challenge_id;
        let done = room.send_to(&board, "c-2", None, ActionParams::Confirm { challenge_id });
        assert_eq!(done.status, ActionStatus::Done, "{done:?}");
        assert!(git.list_refs("refs")?.is_empty());
        orch_store::write(&mut room.db, |tx| {
            if lost {
                crate::control::resume(tx, "repo", Some("R1"), 30.0).expect("resume");
            }
            kv_set(tx, key, &record, 10.0)
        })?;

        room.goal = room.start(ApprovalMode::ReviewImportant)?;
        script.say(NO_QUESTIONS);
        script.say(&design("Other notes"));
        script.say(&cards());
        run_until_settled(&room, &script);
        assert!(!crate::control::repository_changed(&room.db)?, "{lost}");
        room.confirm();
        run_until_settled(&room, &script);
        assert_eq!(room.phase(), GoalPhase::Launching, "{lost}");
        // This one has a `main` to lose again.
        assert!(!seed::is_known_main(&room.db, "R1", None)?);
    }
    Ok(())
}

#[test]
fn a_cancelled_preparation_keeps_the_main_another_goal_uses() -> Test {
    let mut room = Room::failed_over_a_repository()?;
    // The fixture's G1 ran in this repository.
    let git = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
    let main = main_tree(&git);
    let cancel = ActionParams::PrepareCancel {};
    let done = room.answer("c-1", TodoKind::PrepFailed, cancel);
    assert_eq!(done.status, ActionStatus::Done);
    assert!(main.is_some());
    assert_eq!(main_tree(&git), main);
    Ok(())
}

#[test]
fn a_result_lands_in_a_folder_that_filled_up_without_touching_its_files() -> Test {
    for target in [LandingTarget::Branch, LandingTarget::Main] {
        let mut room = Room::new(ApprovalMode::ReviewImportant)?;
        let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
        run_until_settled(&room, &script);
        let source = room.source()?;
        fs::write(source.join("todo.txt"), "mine\n")?;
        room.confirm();
        run_until_settled(&room, &script);
        let prepare = room.goal().session.prepare.ok_or("no preparation")?;
        let why = prepare.skipped_detail.ok_or("the person is not told")?;
        assert_eq!(why.key, MessageKey::PrepareDetailFolderNotEmpty);
        assert_eq!(fs::read_dir(&source)?.count(), 1);

        room.db.execute(
            "UPDATE goals SET phase = 'briefing' WHERE id = ?1",
            [&room.goal],
        )?;
        let board = Board::new();
        let goal_id = room.goal.clone();
        let land = ActionParams::LandingApply {
            goal_id,
            target,
            branch: None,
        };
        let asked = room.send_to(&board, "l-1", None, land);
        let challenge_id = asked.challenge.ok_or("no confirmation")?.challenge_id;
        // Nothing is made before the person confirms.
        assert_eq!(fs::read_dir(&source)?.count(), 1);
        let done = room.send_to(&board, "l-2", None, ActionParams::Confirm { challenge_id });
        assert_eq!(done.status, ActionStatus::Done);
        // With files of the person's own there, main gets a branch as well.
        let branch = format!("orch/{}", room.goal);
        assert!(crate::phase0::folder::has_branch(&source, &branch));
        assert!(!crate::phase0::folder::has_branch(&source, "main"));
        assert_eq!(fs::read_to_string(source.join("todo.txt"))?, "mine\n");
        assert_eq!(fs::read_dir(&source)?.count(), 2, "only .git is new");
    }
    Ok(())
}

/// §7.1: a landing copies canonical main into the person's repository, so it waits as a merge
/// does until they accepted what changed.
#[test]
fn nothing_lands_from_a_repository_that_nobody_accepted() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
    run_until_settled(&room, &script);
    room.confirm();
    run_until_settled(&room, &script);
    room.db.execute(
        "UPDATE goals SET phase = 'briefing' WHERE id = ?1",
        [&room.goal],
    )?;
    let (source, board) = (room.source()?, Board::new());
    let branch = format!("orch/{}", room.goal);
    let landed = || crate::phase0::folder::has_branch(&source, &branch);
    let land = ActionParams::LandingApply {
        goal_id: room.goal.clone(),
        target: LandingTarget::Branch,
        branch: None,
    };
    let confirm = |asked: ActionResponse| -> Test<ActionParams> {
        let challenge_id = asked.challenge.ok_or("no confirmation")?.challenge_id;
        Ok(ActionParams::Confirm { challenge_id })
    };
    let code = |r: ActionResponse| r.error.map(|e| e.code);

    let asked = room.send_to(&board, "l-1", None, land.clone());
    let hooks = room.paths.root.join("repos/R1.git/hooks");
    fs::create_dir_all(&hooks)?;
    fs::write(hooks.join("post-checkout"), "#!/bin/sh\n")?;
    let refused = room.send_to(&board, "l-2", None, confirm(asked)?);
    assert_eq!(code(refused).as_deref(), Some("conflict"));
    // The person finds the reason in the list, and is not asked to confirm in vain.
    assert!(crate::control::repository_changed(&room.db)?);
    let refused = room.send_to(&board, "l-3", None, land.clone());
    assert_eq!(code(refused).as_deref(), Some("conflict"));
    assert!(!landed());

    orch_store::write(&mut room.db, |tx| {
        crate::control::resume(tx, "repo", Some("R1"), 11.0)
            .map_err(|_| orch_store::StoreError::Invalid("resume"))
    })?;
    let asked = room.send_to(&board, "l-4", None, land);
    let done = room.send_to(&board, "l-5", None, confirm(asked)?);
    assert_eq!(done.status, ActionStatus::Done);
    assert!(landed());
    Ok(())
}

/// Auto looks at the repository right before it lands, as it does for a person's landing.
#[test]
fn auto_lands_nothing_from_a_repository_that_changed() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
    run_until_settled(&room, &script);
    room.confirm();
    run_until_settled(&room, &script);
    let mut other = orch_store::open(room.paths.db())?;
    let (source, branch) = (room.source()?, format!("orch/{}", room.goal));
    let landed = || crate::phase0::folder::has_branch(&source, &branch);

    let mut measure = || None;
    let mut resident = open(&room, &mut measure, &script);
    let hooks = room.paths.root.join("repos/R1.git/hooks");
    fs::create_dir_all(&hooks)?;
    fs::write(hooks.join("post-checkout"), "#!/bin/sh\n")?;
    other.execute(
        "UPDATE goals SET state = 'done', phase = 'briefing', approval_mode = 'auto', \
         landing_target = 'branch' WHERE id = ?1",
        [&room.goal],
    )?;
    orch_store::write(&mut other, |tx| {
        crate::manager::finish::lands_alone(tx, &room.goal, 11.0)
    })?;
    settle(&mut resident);
    assert!(crate::control::repository_changed(&other)?);
    assert!(!landed());

    orch_store::write(&mut other, |tx| {
        crate::control::resume(tx, "repo", Some("R1"), 11.0)
            .map_err(|_| orch_store::StoreError::Invalid("resume"))
    })?;
    settle(&mut resident);
    assert!(landed());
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

/// §17.2: the Mac's own swapping is what it does while nothing of orch runs. A planning call
/// holds no reservation that would show it.
#[test]
fn the_swapping_during_a_planning_call_is_not_taken_for_the_macs_own() -> Test {
    use crate::admission::{MacPoint, Point};

    let room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script {
        waits: true,
        ..Script::default()
    };
    let mut measure = || {
        Some(Point::Mac(MacPoint {
            ts: room.clock.now(),
            h: 64 << 30,
            pressure: "normal".into(),
            swapin_bps: Some(30e6),
            swapout_bps: Some(0.0),
            ..MacPoint::default()
        }))
    };
    let mut resident = open(&room, &mut measure, &script);
    let learned_in_100_s = |resident: &mut Resident<'_, Nothing>| -> Test<bool> {
        for _ in 0..50 {
            room.clock.0.set(room.clock.now() + 2.0);
            resident.step(&mut Nothing::default())?;
        }
        let sql = "SELECT count(*) FROM kv WHERE key LIKE '%swap_hours'";
        Ok(room.db.query_row(sql, [], |r| r.get::<_, i64>(0))? > 0)
    };
    assert!(!learned_in_100_s(&mut resident)?);
    assert!(resident.planning_busy());
    let mut other = orch_store::open(room.paths.db())?;
    session::cancel_session(&mut other, &room.goal, 11.0).map_err(|e| format!("{e:?}"))?;
    settle(&mut resident);
    assert!(learned_in_100_s(&mut resident)?);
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

/// §6.3: a planning call that finds no login has the login checked, as a worker's does.
#[test]
fn a_call_without_a_login_has_it_checked_soon() -> Test {
    let room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::default();
    let gone = Arc::new(AtomicBool::new(false));
    let lost = Arc::clone(&gone);
    let mut measure = || None;
    let mut resident =
        open(&room, &mut measure, &script).with_login_check(Arc::new(move |_: &str| {
            if lost.load(Ordering::Relaxed) {
                orch_contract::LoginState::Missing
            } else {
                orch_contract::LoginState::Ok
            }
        }));
    // The first call fails for another reason, with every login there.
    settle(&mut resident);
    script
        .answers
        .lock()
        .unwrap()
        .push_back(Err(WorkerFailure::LoginRequired));
    room.clock.0.set(room.clock.now() + RETRY_S + 1.0);
    settle(&mut resident);
    gone.store(true, Ordering::Relaxed);
    room.clock.0.set(room.clock.now() + ROUTE_REST_S);
    settle(&mut resident);
    drop(resident);
    let off: i64 = room.db.query_row(
        "SELECT COUNT(*) FROM offerings WHERE disabled_reason = ?1",
        [crate::manager::logins::LOGIN_MISSING],
        |r| r.get(0),
    )?;
    assert!(off > 0);
    Ok(())
}

/// A stop pressed and lifted between two steps has ended the call: its route did not fail,
/// so the goal asks again at once.
#[test]
fn a_call_ended_by_a_stop_that_was_lifted_meanwhile_is_no_failure() -> Test {
    let room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::default();
    script
        .answers
        .lock()
        .unwrap()
        .push_back(Err(WorkerFailure::Timeout));
    script.say(NO_QUESTIONS);
    let mut other = orch_store::open(room.paths.db())?;
    let mut measure = || None;
    let mut resident = open(&room, &mut measure, &script);
    resident.step(&mut Nothing::default())?;
    assert!(resident.planning_busy());
    orch_store::write(&mut other, |tx| {
        crate::control::stop(tx, "all", None, 0, 11.0)
            .map_err(|_| orch_store::StoreError::Invalid("stop"))
    })?;
    orch_store::write(&mut other, |tx| {
        crate::control::resume(tx, "all", None, 11.0)
            .map_err(|_| orch_store::StoreError::Invalid("resume"))
    })?;
    settle(&mut resident);
    drop(resident);
    assert_eq!(room.phase(), GoalPhase::Blueprint);
    Ok(())
}

/// What the designs of these tests start from.
fn drafted(stacks: Vec<Stack>, datasets: Datasets) -> draft::Base<'static> {
    draft::Base {
        goal_id: "G1",
        version: 1,
        approval_mode: ApprovalMode::Auto,
        playbook: PlaybookKind::Feature,
        playbook_reason: plan_violation("x").message,
        playbook_auto: true,
        python: Path::new("/opt/python"),
        landing: LandingTarget::Branch,
        available: vec![LandingTarget::Branch],
        limits: super::limit_choice(&Connection::open_in_memory().unwrap()),
        left_out: Vec::new(),
        stacks,
        datasets,
        now: 1.0,
    }
}

#[test]
fn a_draft_becomes_a_design_and_cards_the_engine_accepts() -> Test {
    let base = drafted(vec![Stack::Pytest], Datasets::default());
    let bp = draft::blueprint(&design("Notes"), &base).map_err(|e| e.0)?;
    assert_eq!(validate_blueprint(&bp), []);
    let proof = &bp.contracts.verification.proofs[0];
    let command = proof.command.as_ref().ok_or("no command")?;
    assert_eq!(command.argv, ["/opt/python", "-m", "notes"]);
    assert_eq!(bp.contracts.work.milestones[0].proofs, ["m1-cli-1"]);
    // The text of a proof's command is copied from the screen into a shell (DESIGN.md §27.8).
    let inline = design("Notes").replace(r#""-m","notes""#, r#""-c","print(1); print('added')""#);
    let bp = draft::blueprint(&inline, &base).map_err(|e| e.0)?;
    let command = bp.contracts.verification.proofs[0].command.as_ref();
    assert_eq!(
        command.ok_or("no command")?.display,
        r#"python -c 'print(1); print('"'"'added'"'"')'"#
    );

    let specs = draft::cards(&cards(), Stack::designed(&bp), &[])
        .map_err(|e| e.0)?
        .map_err(|e| format!("{e:?}"))?;
    assert_eq!(draft::plan_problem(&specs), None);
    let criterion = &specs[1].done_criteria[0];
    assert_eq!(
        criterion.argv,
        ["python", "-m", "pytest", "tests/test_add_test.py"]
    );

    // A build card can name a proof of the design, and no other.
    let naming = |id: &str| -> Test<_> {
        let mut answer: serde_json::Value = serde_json::from_str(&cards())?;
        answer["cards"][1]["proofs"] = json!([id]);
        let proofs = &bp.contracts.verification.proofs;
        draft::cards(&answer.to_string(), Stack::designed(&bp), proofs).map_err(|e| e.0.into())
    };
    let specs = naming("m1-cli-1")?.map_err(|e| format!("{e:?}"))?;
    assert_eq!(specs[1].proofs, ["m1-cli-1"]);
    assert_eq!(specs[1].done_criteria.len(), 1);
    let refused = naming("m1-cli-2")?.expect_err("not in the design");
    assert_eq!(refused[0].code.as_str(), "unknown_ref");
    Ok(())
}

#[test]
fn a_goal_of_a_number_is_designed_with_the_scripts_there_are() -> Test {
    let dir = tempfile::tempdir()?;
    let paths = registered(dir.path())?;
    let base = |datasets| draft::Base {
        playbook: PlaybookKind::Hillclimb,
        ..drafted(vec![Stack::Pytest], datasets)
    };
    let mut answer: serde_json::Value = serde_json::from_str(&design("Spam"))?;
    let metric = json!({
        "path": "success", "argv": ["python", "-m", "spam"], "stdin": null, "exit_code": 0,
        "stdout_contains": [], "metric": {
            "name": "f1", "direction": "maximize", "scorer": "f1", "holdout": "labels.csv",
        },
    });
    for stage in 0..3 {
        answer["milestones"][stage]["proofs"] = json!([metric]);
    }
    let answer = answer.to_string();

    // Without a script there is nothing to choose, and nothing is asked for.
    let none = Datasets::of(&paths);
    assert!(!draft::blueprint_schema(&[Stack::Pytest], &none).contains("\"metric\""));
    assert!(draft::blueprint(&answer, &base(none)).is_err());

    std::fs::create_dir(paths.datasets())?;
    std::fs::write(paths.datasets().join("f1.py"), "print(1)")?;
    std::fs::write(paths.datasets().join("labels.csv"), "1")?;
    let known = Datasets::of(&paths);
    let schema = draft::blueprint_schema(&[Stack::Pytest], &known);
    assert!(schema.contains(r#""scorer":{"enum":["f1"]"#), "{schema}");
    let bp = draft::blueprint(&answer, &base(known)).map_err(|e| e.0)?;
    assert_eq!(validate_blueprint(&bp), []);
    // The three proofs take one score, so that the later ones have a baseline.
    let checks = bp.contracts.verification.checks.iter();
    let metrics: Vec<_> = checks
        .filter_map(|c| match c {
            orch_contract::Check::MetricCheck(m) => Some(m),
            _ => None,
        })
        .collect();
    let [check] = &metrics[..] else {
        return Err(format!("{metrics:?}").into());
    };
    assert_eq!(check.predict.argv, ["/opt/python", "-m", "spam"]);
    assert_eq!((check.seeds, check.baseline), (3, None));
    let proofs = &bp.contracts.verification.proofs;
    let ids: Vec<_> = proofs.iter().map(|p| p.proof_id.as_str()).collect();
    assert_eq!(ids, ["m1-metric-1", "m2-metric-1", "m3-metric-1"]);
    assert!(proofs.iter().all(|p| {
        p.kind == orch_contract::ProofKind::Metric
            && p.expect.metric_check.as_ref() == Some(&check.check_id)
    }));

    // Its command runs in a copy of its own, so no command before it repairs it.
    let add = command(&["python", "-m", "spam", "prepare"]).to_string();
    let python = Path::new("/opt/python");
    let refused = draft::repair(&add, &bp, "m1-metric-1", python).err();
    assert!(refused.is_some_and(|e| e.0.contains("repair it with cards")));

    // The goal says where it is scored, which the badge of its row shows.
    let mut db = orch_store::open(paths.db())?;
    let scoring = |db: &Connection| -> Test<Option<String>> {
        Ok(db.query_row(
            "SELECT metric_scoring FROM goals WHERE id = 'G1'",
            [],
            |r| r.get(0),
        )?)
    };
    save_blueprint(&mut db, &bp).map_err(|e| format!("{e:?}"))?;
    assert_eq!(scoring(&db)?.as_deref(), Some("local"));
    let plain = draft::blueprint(
        &design("Notes"),
        &draft::Base {
            version: 2,
            playbook: PlaybookKind::Feature,
            ..base(Datasets::default())
        },
    );
    save_blueprint(&mut db, &plain.map_err(|e| e.0)?).map_err(|e| format!("{e:?}"))?;
    assert_eq!(scoring(&db)?, None);
    Ok(())
}

/// A test card also owns the data its tests read, and may own a whole folder. Pytest stops at
/// an argument it cannot collect, so it gets neither the data file nor the glob itself.
#[test]
fn pytest_is_given_test_files_and_folders_not_globs_or_data() -> Test {
    let of = |paths: &[&str], ids: &[&str]| -> Test<(Vec<String>, Vec<String>)> {
        let mut test = card("add-test", "test", "M1", "add-test", false);
        test["owns_paths"] = json!(paths);
        test["tests"]["paths"] = json!(paths);
        test["tests"]["test_ids"] = json!(ids);
        let specs = draft::cards(&json!({"cards": [test]}).to_string(), Stack::Pytest, &[])
            .map_err(|e| e.0)?
            .map_err(|e| format!("{e:?}"))?;
        let argv = specs[0].done_criteria[0].argv[3..].to_vec();
        Ok((argv, specs[0].acceptance.clone().ok_or("no tests")?.paths))
    };
    let ids = ["tests/test_a.py::test_one", "tests/test_a.py::test_two"];
    for (paths, args) in [
        (
            vec!["tests/test_a.py", "tests/data/a.csv"],
            "tests/test_a.py",
        ),
        (
            vec!["tests/a/**", "tests/a/test_b.py"],
            "tests/a tests/a/test_b.py",
        ),
        (vec!["tests/a/"], "tests/a"),
        // The rest of the folder belongs to other cards.
        (vec!["tests/test_*.py"], "tests/test_a.py"),
    ] {
        let (argv, owned) = of(&paths, &ids)?;
        assert_eq!(argv.join(" "), args, "{paths:?}");
        assert_eq!(owned.len(), paths.len(), "the card still owns {paths:?}");
    }
    // Pytest without an argument runs the whole repository.
    assert!(of(&["tests/data/a.csv"], &ids).is_err());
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
        base_hash: None,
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

impl Room {
    /// A person's action on this goal, from `item` when it is named.
    fn send(&mut self, item: Option<&str>, params: ActionParams) -> ActionResponse {
        let board = Board::new();
        let confirms = matches!(params, ActionParams::BlueprintConfirm {});
        let req = ActionRequest {
            request_id: "r-1".into(),
            action: params.action(),
            item_id: item.map(|kind| format!("{kind}:{}", self.goal)),
            target: orch_contract::TargetRef::new(orch_contract::ids::Kind::Goal, &self.goal).ok(),
            params,
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: self.on_screen().filter(|_| confirms),
                merge_id: None,
            },
        };
        let (facts, now) = (EngineFacts::new("run", 1.0), self.clock.now());
        board.answer(&mut self.db, &facts, &req, 0, now).unwrap()
    }

    fn exported(&mut self, item: Option<&str>) -> Test<(i64, String, String)> {
        match self.send(item, ActionParams::BlueprintExport {}).result {
            Some(ActionResult::BlueprintExport {
                version,
                toml,
                markdown,
            }) => Ok((version, toml, markdown)),
            other => Err(format!("{other:?}").into()),
        }
    }

    fn replaced(&mut self, base_version: i64, toml: &str, markdown: &str) -> ActionResponse {
        let params = ActionParams::BlueprintReplace {
            base_version,
            toml: toml.into(),
            markdown: markdown.into(),
        };
        self.send(None, params)
    }
}

/// DESIGN.md §25.2: Enter confirms the design the person asked for last, never the version it
/// was to replace.
#[test]
fn an_older_design_is_not_confirmed_while_or_after_another_one_is_made() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes")]);
    run_until_settled(&room, &script);
    let enter = || ActionParams::BlueprintConfirm {};
    let another = || ActionParams::BlueprintRevise {
        text: "Keep notes in JSON".into(),
    };
    assert_eq!(room.send(None, another()).status, ActionStatus::Done);
    let refused = room.send(None, enter());
    assert_eq!(refused.status, ActionStatus::Rejected);
    assert_eq!(refused.error.ok_or("no reason")?.code, "conflict");

    // Two answers cannot be read: the engine gives up and the first version stays.
    script.say("nonsense");
    script.say("nonsense");
    run_until_settled(&room, &script);
    assert_eq!(room.rows(), [TodoKind::PlanFailed]);
    assert_eq!(room.shown().version, 1);
    assert_eq!(room.send(None, enter()).status, ActionStatus::Rejected);
    assert_eq!(room.phase(), GoalPhase::Blueprint);
    assert!(room.goal().blueprint.is_some_and(|b| b.confirmed.is_none()));

    assert_eq!(room.send(None, another()).status, ActionStatus::Done);
    script.say(&design("Notes in JSON"));
    run_until_settled(&room, &script);
    assert_eq!(room.shown().version, 2);
    assert_eq!(room.send(None, enter()).status, ActionStatus::Done);
    assert_eq!(room.phase(), GoalPhase::Preparing);
    Ok(())
}

#[test]
fn a_failed_design_is_made_again_or_written_by_the_person() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::new(&[NO_QUESTIONS, "nonsense", "{}"]);
    run_until_settled(&room, &script);
    let row = room.decide_now().pop().ok_or("no row")?;
    let offered: Vec<_> = row.actions.iter().filter_map(|a| a.action).collect();
    let menu = [
        ActionKind::BlueprintRevise,
        ActionKind::BlueprintExport,
        ActionKind::BlueprintCancel,
    ];
    assert_eq!(
        (row.kind, offered.as_slice()),
        (TodoKind::PlanFailed, &menu[..])
    );

    // There is no design at all, and nothing goes on without the person (§27.7).
    let failed = room.goal();
    assert!(failed.blueprint.is_none());
    let shown = failed.session.failure.ok_or("no menu")?;
    assert_eq!(
        (shown.menu.as_str(), &shown.actions),
        ("blueprint", &row.actions)
    );
    let enter = room.send(None, ActionParams::BlueprintConfirm {});
    assert_eq!(enter.status, ActionStatus::Rejected);
    room.clock.0.set(500.0);
    run_until_settled(&room, &script);
    assert_eq!(script.asked().len(), 3, "no call is made again by itself");
    assert_eq!(room.phase(), GoalPhase::Blueprint);

    // Again, without a word: this one fails too and the row stays.
    let again = || ActionParams::BlueprintRevise {
        text: String::new(),
    };
    assert_eq!(
        room.send(Some("plan_failed"), again()).status,
        ActionStatus::Done
    );
    assert!(room.goal().session.failure.is_none(), "it is being made");
    let early = room.send(None, ActionParams::BlueprintExport {});
    assert_eq!(early.status, ActionStatus::Rejected);
    script.say("nonsense");
    script.say("nonsense");
    run_until_settled(&room, &script);
    assert_eq!(room.rows(), [TodoKind::PlanFailed]);

    // The person writes theirs in the empty form.
    let (version, toml, markdown) = room.exported(Some("plan_failed"))?;
    assert_eq!(version, 0);
    let toml = toml.replace("src/**", "src/notes/**");
    let markdown = markdown.replace("Write a small notes tool", "Notes in a file");
    assert_eq!(
        room.replaced(version, &toml, &markdown).status,
        ActionStatus::Done
    );
    let made = room.goal();
    assert!(made.session.failure.is_none());
    let bp = made.blueprint.ok_or("no design")?;
    assert_eq!(
        (bp.version, bp.origin),
        (1, orch_contract::TextOrigin::Human)
    );
    assert_eq!(bp.summary.headline.text, "Notes in a file");
    assert_eq!(bp.contracts.work.zones[0].owns_paths, ["src/notes/**"]);
    assert_eq!(room.rows(), [TodoKind::Phase0Waiting]);
    // A design that did not fail is made again only with a request.
    assert_eq!(room.send(None, again()).status, ActionStatus::Rejected);
    let cancel = room.send(None, ActionParams::BlueprintCancel {});
    assert_eq!(cancel.status, ActionStatus::NeedsConfirm);
    Ok(())
}

/// The kind and its reason were picked together, so a goal of an older program, which read other
/// words in the same text, keeps both.
#[test]
fn a_goal_keeps_the_reason_its_kind_was_picked_for() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let mut folder = room.goal().session.folder;
    folder.kind = orch_contract::FolderKind::Git;
    let (s, _) = session::start_session(
        &mut room.db,
        &room.paths.root,
        &StartSessionRequest {
            repo_id: "R1",
            text: "The page shows an error",
            attachments: &[],
            folder,
            approval_mode: ApprovalMode::ReviewImportant,
            has_failing_tests: false,
        },
        1.0,
    )
    .map_err(|e| format!("{e:?}"))?;
    let guess = json!({
        "playbook": "feature",
        "reason": {"key": "playbook.signal.none", "args": {}, "text_args": {}},
    });
    orch_store::write(&mut room.db, |tx| {
        kv_set(
            tx,
            &format!("goal:{}:playbook_guess", s.goal_id),
            &guess,
            1.0,
        )?;
        tx.execute(
            "UPDATE goals SET playbook = 'feature' WHERE id = ?1",
            [&s.goal_id],
        )?;
        Ok(())
    })?;
    let goal = load(&room.db, &s.goal_id)?.ok_or("no goal")?;
    let (kind, reason, auto) = goal_playbook(&room.db, &room.paths.root, &goal)?;
    assert_eq!((kind.as_str(), auto), ("feature", true));
    assert_eq!(reason.key, MessageKey::PlaybookSignalNone);
    Ok(())
}

#[test]
fn an_attached_trace_makes_a_bug_fix_and_stays_the_reason() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let mut folder = room.goal().session.folder;
    folder.kind = orch_contract::FolderKind::Git;
    let (s, _) = session::start_session(
        &mut room.db,
        &room.paths.root,
        &StartSessionRequest {
            repo_id: "R1",
            text: "Look at this",
            attachments: &[orch_contract::AttachmentIn {
                name: "log.txt".into(),
                text: "Traceback (most recent call last):".into(),
            }],
            folder,
            approval_mode: ApprovalMode::ReviewImportant,
            has_failing_tests: false,
        },
        1.0,
    )
    .map_err(|e| format!("{e:?}"))?;
    let goal = load(&room.db, &s.goal_id)?.ok_or("no goal")?;
    let (kind, reason, auto) = goal_playbook(&room.db, &room.paths.root, &goal)?;
    assert_eq!((kind.as_str(), auto), ("bugfix", true));
    assert_eq!(reason.key, MessageKey::PlaybookSignalStackTrace);

    // Its first question is how to make the fault happen; a new feature has no fault.
    let script = Script::new(&[NO_QUESTIONS, NO_QUESTIONS]);
    run_until_settled(&room, &script);
    let asked = script.asked();
    let of = |goal: &str| asked.iter().find(|p| p.contains(goal)).ok_or("not asked");
    let (fault, feature) = (of("Look at this")?, of("Write a small notes tool")?);
    assert!(fault.contains("how to make the fault happen"));
    assert!(!feature.contains("how to make the fault happen"));
    assert!(feature.contains("hard to change later"));
    Ok(())
}

#[test]
fn what_intake_notices_about_accepted_cards_is_in_the_log() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let mut drawn: serde_json::Value = serde_json::from_str(&design("Notes"))?;
    drawn["skeleton"] = json!([
        {"path": "src/notes/store.py", "kind": "stub", "purpose": "Keeps notes"},
    ]);
    let mut plan: serde_json::Value = serde_json::from_str(&cards())?;
    plan["cards"][1]["instructions"] = json!("Keep notes as src/notes/store.py does.");
    let script = Script::new(&[NO_QUESTIONS, &drawn.to_string(), &plan.to_string()]);
    run_until_settled(&room, &script);
    room.confirm();
    run_until_settled(&room, &script);
    assert_eq!(room.phase(), GoalPhase::Launching);
    let noted = |db: &Connection, kind: &str, path: &str| -> Test<Vec<String>> {
        let mut q = db.prepare(
            "SELECT json_extract(payload, ?2) FROM events
             WHERE kind = ?1 AND level = 'info' AND json_extract(payload, ?2) IS NOT NULL",
        )?;
        Ok(q.query_map([kind, path], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?)
    };
    let files = noted(&room.db, "goal_state", "$.cards.add")?;
    let outside = r#"[{"instruction_outside":"src/notes/store.py"}]"#;
    assert_eq!(files, [outside]);

    // The person's own card file is looked at like the model's.
    let specs = session::load_plan_specs(&room.db, &room.goal)?.ok_or("no cards")?;
    let mut file: Vec<_> = specs
        .iter()
        .map(super::super::codec::spec_to_value)
        .collect();
    file[2]["instructions"] = json!("Test what src/notes/store.py keeps.");
    let params = ActionParams::LaunchReplaceCards {
        cards_json: serde_json::Value::Array(file).to_string(),
        base_hash: None,
    };
    let done = room.send(None, params);
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    let files = noted(&room.db, "goal_state", "$.cards.\"whole-test\"")?;
    assert_eq!(files, [outside]);

    // Two older lines of work own the file of the build card: it joins the first.
    let own = ["src/notes/add.py".to_owned()];
    orch_store::write(&mut room.db, |tx| {
        work::insert_lineage(tx, "L901", "R1", &own, &[], 1.0)?;
        work::insert_lineage(tx, "L902", "R1", &own, &[], 2.0)
    })?;
    session::launch_goal(&mut room.db, &room.goal, LaunchMode::Now, 11.0)
        .map_err(|e| format!("{e:?}"))?;
    let joined = noted(&room.db, "card_added", "$.notes")?;
    assert_eq!(joined, [r#"[{"joined_oldest":["L901",["L902"]]}]"#]);
    Ok(())
}

#[test]
fn a_card_that_reads_outside_text_runs_like_the_others() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let mut plan: serde_json::Value = serde_json::from_str(&cards())?;
    plan["cards"][1]["untrusted_inputs"] = json!(true);
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &plan.to_string()]);
    run_until_settled(&room, &script);
    room.confirm();
    run_until_settled(&room, &script);
    assert_eq!(room.phase(), GoalPhase::Launching);
    session::launch_goal(&mut room.db, &room.goal, LaunchMode::Now, 11.0)
        .map_err(|e| format!("{e:?}"))?;
    let marked: Vec<String> = read::list_cards(&room.db, read::CardFilter::default())?
        .into_iter()
        .filter(|c| c.spec["untrusted_inputs"] == json!(true))
        .map(|c| c.slug)
        .collect();
    assert_eq!(marked, ["add"]);
    let goal = read::get_goal(&room.db, &room.goal)?.expect("the goal");
    assert_eq!(goal.allowed_effects, ["SE0", "SE1", "SE2"]);
    Ok(())
}

#[test]
fn the_countdown_follows_the_mode_a_person_changes_the_goal_to() -> Test {
    let script = Script::default();
    let mut room = designed(&script, &design("Notes"))?;
    let set = |room: &mut Room, mode: ApprovalMode| -> Test {
        let board = Board::new();
        let goal = room.goal.clone();
        let mut act = |id: &str, params: ActionParams| {
            let req = ActionRequest {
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
            };
            let (facts, now) = (EngineFacts::new("run", 1.0), room.clock.now());
            board.answer(&mut room.db, &facts, &req, 0, now).unwrap()
        };
        let asked = act(
            "a",
            ActionParams::GoalSetApprovalMode {
                goal_id: goal,
                mode,
            },
        );
        let challenge = asked.challenge.ok_or("no question")?;
        // Auto does things by itself, and the question says which.
        let question = match mode {
            ApprovalMode::Auto => MessageKey::ConfirmGoalSetAuto,
            _ => MessageKey::ActionGoalSetApprovalModeLabel,
        };
        assert_eq!(challenge.op_label.key, question);
        let challenge_id = challenge.challenge_id;
        let done = act("b", ActionParams::Confirm { challenge_id });
        assert_eq!(done.status, ActionStatus::Done);
        Ok(())
    };
    let first = room.goal().blueprint.ok_or("no design")?;

    // Auto: the design is a new version that lands by itself, and it is confirmed in time.
    set(&mut room, ApprovalMode::Auto)?;
    let auto = room.goal().blueprint.ok_or("no design")?;
    assert_eq!((auto.version, auto.approval_mode), (2, ApprovalMode::Auto));
    assert!(auto.contracts.work.landing.auto_apply && auto.hash != first.hash);
    run_until_settled(&room, &script);
    assert_eq!(room.goal().session.countdown_deadline, Some(30.0));

    // Back again: nothing goes on without the person.
    set(&mut room, ApprovalMode::ReviewImportant)?;
    room.clock.0.set(40.0);
    run_until_settled(&room, &script);
    let goal = room.goal();
    assert_eq!(goal.session.phase, GoalPhase::Blueprint);
    assert_eq!(goal.session.countdown_deadline, None);
    assert!(
        !goal
            .blueprint
            .ok_or("no design")?
            .contracts
            .work
            .landing
            .auto_apply
    );

    // On screen 3 nobody watched the plan, so it had no countdown.
    room.confirm();
    script.say(&cards());
    run_until_settled(&room, &script);
    assert_eq!(room.phase(), GoalPhase::Launching);
    assert_eq!(room.goal().session.countdown_deadline, None);
    let confirmed = room.goal().blueprint.map(|b| b.version);
    set(&mut room, ApprovalMode::Auto)?;
    assert_eq!(room.goal().session.countdown_deadline, Some(60.0));
    assert_eq!(room.goal().blueprint.map(|b| b.version), confirmed);
    room.clock.0.set(60.0);
    // The launch, and then the cards need a real pytest, which this interpreter is not.
    let mut measure = || None;
    let _ = open(&room, &mut measure, &script).step(&mut Nothing::default());
    assert_eq!(room.phase(), GoalPhase::Running);

    // A finished goal has only its landing left. Auto would land it at once, and the question
    // does not say where. Taking Auto back is always possible.
    for (phase, mode, status) in [
        ("briefing", ApprovalMode::Auto, ActionStatus::Rejected),
        (
            "briefing",
            ApprovalMode::ReviewImportant,
            ActionStatus::NeedsConfirm,
        ),
        ("landed", ApprovalMode::Auto, ActionStatus::Rejected),
    ] {
        room.db
            .execute("UPDATE goals SET phase = ?1 WHERE id = 'G2'", [phase])?;
        let params = ActionParams::GoalSetApprovalMode {
            goal_id: room.goal.clone(),
            mode,
        };
        assert_eq!(room.send(None, params).status, status, "{phase} {mode:?}");
    }
    Ok(())
}

/// Step until the planner was asked `n` times, and some time more.
fn step_until_asked(resident: &mut Resident<'_, Nothing>, script: &Script, n: usize) {
    let mut more = 50;
    for _ in 0..2_000 {
        resident.step(&mut Nothing::default()).unwrap();
        std::thread::sleep(Duration::from_millis(1));
        more -= u32::from(script.asked().len() >= n);
        if more == 0 {
            return;
        }
    }
    panic!("the planner was not asked");
}

#[test]
fn a_choice_of_the_person_does_not_end_the_call_that_writes_the_design() -> Test {
    let room = Room::new(ApprovalMode::ReviewImportant)?;
    let id = room.goal.as_str();
    let script = Script {
        waits: true,
        ..Script::new(&[NO_QUESTIONS])
    };
    let mut db = orch_store::open(room.paths.db())?;
    let mode = |db: &mut Connection, mode| {
        crate::phase0::blueprint::set_approval_mode(db, id, None, mode, 11.0)
            .map_err(|e| format!("{e:?}"))
    };
    let mut measure = || None;
    let mut resident = open(&room, &mut measure, &script);
    step_until_asked(&mut resident, &script, 2);
    assert!(mode(&mut db, ApprovalMode::Auto)?);
    step_until_asked(&mut resident, &script, 2);
    script.say(&design("Notes"));
    settle(&mut resident);
    let bp = room.goal().blueprint.ok_or("no design")?;
    assert_eq!((bp.version, bp.approval_mode), (1, ApprovalMode::Auto));
    assert!(bp.contracts.work.landing.auto_apply);

    // The same while a design on the screen is made again: the next one takes the choices over.
    drive::revise_blueprint(&mut db, id, None, "Keep notes in JSON", 12.0)
        .map_err(|e| format!("{e:?}"))?;
    step_until_asked(&mut resident, &script, 3);
    assert!(mode(&mut db, ApprovalMode::ReviewImportant)?);
    let bp = room.goal().blueprint.ok_or("no design")?;
    let shown = BlueprintRef {
        goal_id: bp.goal_id,
        version: bp.version,
        hash: bp.hash,
    };
    let less = Scalar::Str("reserve_10".into());
    crate::phase0::blueprint::set_field(&mut db, id, &shown, ("limits.preset", &less), 13.0)
        .map_err(|e| format!("{e:?}"))?;
    step_until_asked(&mut resident, &script, 3);
    script.say(&design("Notes in JSON"));
    settle(&mut resident);
    assert_eq!(script.asked().len(), 3, "each design was paid for once");
    let bp = room.goal().blueprint.ok_or("no design")?;
    assert_eq!(bp.summary.headline.text, "Notes in JSON");
    assert_eq!(bp.approval_mode, ApprovalMode::ReviewImportant);
    let work = &bp.contracts.work;
    assert!(!work.landing.auto_apply);
    assert_eq!(work.limits.preset, LimitPreset::Reserve10);
    Ok(())
}

/// §25.1, §26.13: a wait for a model or for the preparation says when it began, and how long
/// that took before once enough of it was measured.
#[test]
fn the_step_that_runs_says_since_when_and_how_long_it_took_before() -> Test {
    use crate::human::server::{PeerContext, ServerOptions};
    use crate::peercheck::{PeerLevel, PeerVerdict};
    let anyone = || {
        let verdict = || PeerVerdict {
            level: PeerLevel::Operate,
            reasons: Vec::new(),
            agent: None,
        };
        ServerOptions::new(Arc::new(move |_| PeerContext::new(None, verdict())))
    };
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script {
        waits: true,
        ..Script::default()
    };
    let go = room.python.with_file_name("go");
    room.python(&format!(
        "while [ ! -e '{}' ]; do sleep 0.02; done",
        go.display()
    ))?;
    let mut db = orch_store::open(room.paths.db())?;
    let running = |resident: &Resident<'_, Nothing>| {
        let snap = resident.shown()?;
        assert!(snap.phase0.len() < 2);
        let eta = |eta: orch_contract::EtaEstimate| (eta.stage, eta.min_s, eta.max_s);
        let run = snap.phase0.into_iter().next()?.running?;
        Some((run.started_at, run.eta.map(eta)))
    };
    let (id, clock) = (room.goal.clone(), room.clock.now());
    {
        let mut measure = || None;
        let mut resident = open(&room, &mut measure, &script);
        resident.serve_humans(anyone())?;
        step_until_asked(&mut resident, &script, 1);
        assert_eq!(
            running(&resident),
            Some((clock, None)),
            "nothing measured yet"
        );

        script.say(QUESTIONS);
        settle(&mut resident);
        assert_eq!(room.phase(), GoalPhase::Questioning);
        assert_eq!(running(&resident), None, "it waits for the person");
        // §25.1: until there is a design, the first guess and what it came from.
        let guess = |snap: orch_contract::Snapshot| snap.phase0[0].playbook_guess.clone();
        let first = guess(resident.shown().ok_or("no screens")?).ok_or("no guess")?;
        assert_eq!(first.playbook, orch_contract::PlaybookKind::Feature);
        assert_eq!(first.reason.key, MessageKey::PlaybookSignalNone);

        let model: String = db.query_row(
            "SELECT model_key FROM duration_stats WHERE stage = 'questions'",
            [],
            |r| r.get(0),
        )?;
        orch_store::write(&mut db, |tx| {
            for took in [30.0, 40.0, 50.0, 60.0, 70.0] {
                v4::record_duration_stat(tx, "blueprint", Some(&model), None, took, 1.0)?;
                v4::record_duration_stat(tx, "prepare", None, None, 2.0 * took, 1.0)?;
            }
            Ok(())
        })?;
        room.clock.0.set(50.0);
        session::finish_questions(&mut db, &id, 50.0).map_err(|e| format!("{e:?}"))?;
        step_until_asked(&mut resident, &script, 2);
        let writing = ("blueprint".to_owned(), Some(40), Some(60));
        assert_eq!(running(&resident), Some((50.0, Some(writing))));
        script.say(&design("Notes"));
        settle(&mut resident);
        assert_eq!(guess(resident.shown().ok_or("no screens")?), None);
    }
    room.confirm();
    let mut measure = || None;
    let mut resident = open(&room, &mut measure, &script);
    resident.serve_humans(anyone())?;
    step_until(&mut resident, || {
        status_of(&room, PrepareStep::Baseline) == Some(StepStatus::Running)
    });
    let prepare = ("prepare".to_owned(), Some(80), Some(120));
    assert_eq!(running(&resident), Some((50.0, Some(prepare))));
    fs::write(&go, "")?;
    script.say(&cards());
    settle(&mut resident);
    assert_eq!(room.phase(), GoalPhase::Launching);
    assert_eq!(running(&resident), None);
    Ok(())
}

/// Applies the test routes, whose judges come from two vendors, with `policy`.
fn apply_settings(db: &mut Connection, policy: &str) -> Test {
    let folder = apply::tests::folder("[hosts.mac]\nkind = 'mac'\n", apply::tests::ROUTES);
    fs::write(folder.path().join("policy.toml"), policy)?;
    let plan = apply::plan(db, folder.path())?;
    apply::apply(db, folder.path(), &plan.hash, 1.0)?;
    Ok(())
}

#[test]
fn a_new_goal_leaves_the_person_the_share_the_settings_say() -> Test {
    for (pct, preset) in [
        (30, LimitPreset::Reserve20),
        (20, LimitPreset::Reserve20),
        (15, LimitPreset::Reserve10),
        (5, LimitPreset::Reserve0),
    ] {
        let mut room = Room::new(ApprovalMode::ReviewImportant)?;
        let policy = format!("[quota]\nhuman_reserve_pct = {pct}\n");
        apply_settings(&mut room.db, &policy)?;
        let limits = super::limit_choice(&room.db);
        assert_eq!((limits.preset, limits.human_reserve_pct), (preset, pct));
        assert!(!limits.allow_api_fallback);
    }
    Ok(())
}

#[test]
fn a_new_goal_lands_where_the_settings_say() -> Test {
    // A draft PR cannot be made yet, so a policy file that asks for one gives a branch.
    for (wanted, lands) in [
        ("main", "main"),
        ("draft_pr", "branch"),
        ("branch", "branch"),
    ] {
        let mut room = Room::new(ApprovalMode::ReviewImportant)?;
        let policy = format!("[landing]\ndefault = '{wanted}'\n[quota]\nhuman_reserve_pct = 15\n");
        apply_settings(&mut room.db, &policy)?;
        let script = Script::new(&[NO_QUESTIONS, &design("Notes")]);
        run_until_settled(&room, &script);
        let landing = room.goal().blueprint.ok_or("no design")?.contracts.work;
        assert_eq!(landing.landing.target.as_str(), lands, "{wanted}");
        assert_eq!(landing.limits.human_reserve_pct, 15);
        let stored: String = room.db.query_row(
            "SELECT landing_target FROM goals WHERE id = ?1",
            [&room.goal],
            |r| r.get(0),
        )?;
        assert_eq!(stored, lands, "{wanted}");
    }
    Ok(())
}

#[test]
fn a_person_sets_where_the_goal_lands_and_what_stays_theirs() -> Test {
    let script = Script::default();
    let mut room = designed(&script, &design("Notes"))?;
    let mut set = |field: &str, value: &str| {
        let params = ActionParams::BlueprintSet {
            field: field.into(),
            value: Scalar::Str(value.into()),
        };
        room.send(None, params).status
    };
    assert_eq!(set("landing.target", "draft_pr"), ActionStatus::Rejected);
    assert_eq!(set("landing.target", "main"), ActionStatus::Done);
    assert_eq!(set("limits.preset", "reserve_10"), ActionStatus::Done);
    let bp = room.goal().blueprint.ok_or("no design")?;
    let work = &bp.contracts.work;
    assert_eq!((bp.version, work.landing.target.as_str()), (3, "main"));
    assert_eq!(work.limits.human_reserve_pct, 10);

    // The next draft of the model keeps both.
    let ask = ActionParams::BlueprintRevise {
        text: "Shorter".into(),
    };
    assert_eq!(room.send(None, ask).status, ActionStatus::Done);
    script.say(&design("Short notes"));
    run_until_settled(&room, &script);
    let next = room.goal().blueprint.ok_or("no design")?;
    assert_eq!(next.version, 4);
    // So does the person's own text of it, and both still say who chose.
    let (version, toml, markdown) = room.exported(None)?;
    let done = room.replaced(version, &toml, &markdown);
    assert_eq!(done.status, ActionStatus::Done);
    let edited = room.goal().blueprint.ok_or("no design")?;
    for later in [next, edited] {
        assert_eq!(later.contracts.work.landing, work.landing);
        assert_eq!(later.contracts.work.limits, work.limits);
        for field in ["landing.target", "limits.preset"] {
            let origin = later.field_origins.get(&format!("contracts.work.{field}"));
            assert_eq!(origin, Some(&orch_contract::FieldOrigin::Human), "{field}");
        }
    }
    Ok(())
}

#[test]
fn the_text_of_a_design_comes_back_from_the_editor_as_it_was() -> Test {
    let body = "Run it:\n\n```sh\n# add a note\nnotes add TEXT\n```\n\n# Not a headline\n\
                ## Nor a section\n\\# kept\n~~~~\n```\n## code\n~~~~\nDone";
    let mut drawn: serde_json::Value = serde_json::from_str(&design("Notes"))?;
    drawn["sections"] = json!([
        {"title": "Use", "body": body},
        {"title": "Open", "body": "```\n# never closed"},
        {"title": "Last", "body": "The end"},
    ]);
    let script = Script::default();
    let mut room = designed(&script, &drawn.to_string())?;
    let texts = |room: &Room| -> Test<Vec<(String, String)>> {
        let sections = room.goal().blueprint.ok_or("no design")?.summary.sections;
        let pair = |s: orch_contract::FreeSection| (s.title.text, s.body.text);
        Ok(sections.into_iter().map(pair).collect())
    };
    let mut before = texts(&room)?;
    let (version, toml, markdown) = room.exported(None)?;
    assert!(markdown.contains("\n# add a note\n"), "{markdown}");
    let done = room.replaced(version, &toml, &markdown);
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    // Only a block that nothing ended gets its end.
    before[1].1.push_str("\n```");
    assert_eq!(texts(&room)?, before);

    // A person writes a comment in a block as anywhere else.
    let (version, toml, markdown) = room.exported(None)?;
    let more = markdown.replace("The end", "```sh\n# list them\nnotes list\n```");
    let done = room.replaced(version, &toml, &more);
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    assert_eq!(texts(&room)?[2].1, "```sh\n# list them\nnotes list\n```");
    Ok(())
}

#[test]
fn an_edited_design_keeps_what_it_does_not_name_and_refuses_what_it_does_not_know() -> Test {
    let script = Script::default();
    let mut room = designed(&script, &design("Notes"))?;
    let before = room.goal().blueprint.ok_or("no design")?;
    let (version, toml, markdown) = room.exported(None)?;
    // Unchanged files give the same contract.
    assert_eq!(
        room.replaced(version, &toml, &markdown).status,
        ActionStatus::Done
    );
    let same = room.goal().blueprint.ok_or("no design")?;
    let theirs = serde_json::to_string(&before.contracts)?.replace(
        r#""origin":"model","tainted":true"#,
        r#""origin":"human","tainted":false"#,
    );
    assert_eq!(
        (same.version, theirs),
        (2, serde_json::to_string(&same.contracts)?)
    );
    assert_eq!(same.summary.sections.len(), before.summary.sections.len());

    // The screen shows another version now.
    let old = room.replaced(version, &toml, &markdown);
    assert_eq!(old.status, ActionStatus::Stale);
    let place = |answer: ActionResponse| match answer.result {
        Some(ActionResult::Violations { violations }) => violations[0].field_path.clone(),
        other => format!("{other:?}"),
    };
    let unknown = format!("{toml}\nlanguage = \"go\"\n");
    let line = toml.lines().count() + 2;
    assert_eq!(
        place(room.replaced(2, &unknown, &markdown)),
        format!("toml:{line}")
    );
    let outside = toml.replace("src/notes/**", "../elsewhere");
    assert_eq!(place(room.replaced(2, &outside, &markdown)), "toml");
    for (text, at) in [
        ("## Use\n\nnotes", "markdown"),
        ("no headline", "markdown:1"),
        ("# One\n\n## Use\n\n# Two", "markdown:5"),
        (
            "# One\n\n## Use\n\n```sh\nnotes\n\n## More\n\nx",
            "markdown:5",
        ),
    ] {
        assert_eq!(place(room.replaced(2, &toml, text)), at, "{text}");
    }
    assert_eq!(room.goal().blueprint.map(|b| b.version), Some(2));

    // A design that breaks a rule is on the screen with it.
    let twice = format!(
        "{toml}\n[[zones]]\nid = \"other\"\nname = \"Other\"\npaths = [\"src/notes/a.py\"]\n"
    );
    let answer = room.replaced(2, &twice, &markdown);
    assert_eq!(answer.status, ActionStatus::Done);
    assert_eq!(place(answer), "contracts.work.zones[0].owns_paths");
    let shown = room.goal().blueprint.ok_or("no design")?;
    assert_eq!((shown.version, shown.violations.len()), (3, 1));
    Ok(())
}

impl Room {
    /// The goal launched, and the cards of `milestone` (or all) merged at `at`.
    fn launched(script: &Script) -> Test<Self> {
        Self::launched_with(script, &design("Notes"))
    }

    fn launched_with(script: &Script, design: &str) -> Test<Self> {
        let mut room = Self::new(ApprovalMode::ReviewImportant)?;
        for answer in [NO_QUESTIONS, design, &cards()] {
            script.say(answer);
        }
        run_until_settled(&room, script);
        room.confirm();
        run_until_settled(&room, script);
        session::launch_goal(&mut room.db, &room.goal, LaunchMode::Now, 10.0)
            .map_err(|e| format!("{e:?}"))?;
        Ok(room)
    }

    fn merge(&mut self, milestone: Option<&str>, at: f64) -> Test {
        orch_store::write(&mut self.db, |tx| {
            tx.execute(
                "INSERT INTO merges (id, repo_id, card_id, status, enqueued_at, updated_at, \
                     merged_at)
                 SELECT 'M' || c.id, c.repo_id, c.id, 'merged', ?2, ?2, ?2 FROM cards c \
                 WHERE c.goal_id = 'G2' AND c.state != 'merged' \
                   AND (?1 IS NULL OR c.milestone = ?1)",
                (milestone, at),
            )?;
            tx.execute(
                "UPDATE cards SET state = 'merged' \
                 WHERE goal_id = 'G2' AND (?1 IS NULL OR milestone = ?1)",
                [milestone],
            )?;
            // As the manager does with the last card: only the briefing ends the phase.
            tx.execute(
                "UPDATE goals SET state = 'done' WHERE id = 'G2' AND NOT EXISTS \
                 (SELECT 1 FROM cards WHERE goal_id = 'G2' AND state != 'merged')",
                [],
            )?;
            Ok(())
        })?;
        self.clock.0.set(at + 1.0);
        Ok(())
    }

    /// The interpreter prints `text`, as the product under proof would.
    fn python_prints(&self, text: &str) -> Test {
        fs::write(&self.python, format!("#!/bin/sh\necho {text}\n"))?;
        Ok(())
    }

    fn proof(&self, milestone: Milestone) -> Option<ProofBundle> {
        load_bundle(&self.db, ProofSelector::Goal(&self.goal, Some(milestone))).unwrap()
    }

    fn decide(&mut self, id: &str, params: ActionParams) -> ActionResponse {
        self.answer(id, TodoKind::ProofFailed, params)
    }

    /// Answer the goal's `row`.
    fn answer(&mut self, id: &str, row: TodoKind, params: ActionParams) -> ActionResponse {
        self.send_to(&Board::new(), id, Some(row), params)
    }

    fn send_to(
        &mut self,
        board: &Board,
        id: &str,
        row: Option<TodoKind>,
        params: ActionParams,
    ) -> ActionResponse {
        let facts = EngineFacts::new("run", 1.0);
        let now = self.clock.now();
        let req = ActionRequest {
            request_id: id.into(),
            action: params.action(),
            item_id: row.map(|row| format!("{}:{}", row.as_str(), self.goal)),
            target: orch_contract::TargetRef::new(orch_contract::ids::Kind::Goal, &self.goal).ok(),
            params,
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        };
        board.answer(&mut self.db, &facts, &req, 0, now).unwrap()
    }
}

/// Drive the proofs, and the planner, without the cards' own work.
fn prove(room: &mut Room, script: &Script) {
    let mut planning = Planning::default();
    planning.connect(Box::new(script.clone()));
    go_on(room, &mut Proofs::default(), &mut planning);
}

/// [`prove`] with what an earlier step of the same manager left.
fn go_on(room: &mut Room, proofs: &mut Proofs, planning: &mut Planning) {
    let git = Arc::new(crate::manager::runtime::canonical(&room.paths, &room.db, "R1").unwrap());
    let guard = FolderGuard::default();
    let mut idle = 0;
    while idle < 20 {
        let cx = Context {
            git: &git,
            paths: &room.paths,
            repo: "R1",
            python: &room.python,
            tools: &crate::stacks::Tools::from_env(),
            guard: &guard,
            clock: &room.clock,
            watched: false,
            undoing: false,
            facts: None,
        };
        let mut changed = planning.collect(&mut room.db, &cx).unwrap();
        changed |= planning.advance(&mut room.db, &cx).unwrap();
        changed |= proofs.collect(&mut room.db, &room.clock).unwrap();
        changed |= proofs
            .advance(&mut room.db, &git, &room.paths, "R1", &room.clock)
            .unwrap();
        let waits = changed || planning.busy() || proofs.busy();
        idle = if waits { 0 } else { idle + 1 };
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_finished_milestone_is_proved_once_and_shows_its_preview() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    room.python_prints("added a note")?;
    prove(&mut room, &script);
    assert_eq!(room.proof(Milestone::M1), None, "its cards are open");

    room.merge(Some("M1"), 20.0)?;
    prove(&mut room, &script);
    let bundle = room.proof(Milestone::M1).ok_or("no proof")?;
    assert_eq!(bundle.artifacts.len(), 1);
    assert_eq!(bundle.artifacts[0].status, "pass");
    assert!(crate::phase0::proof::m1_preview_ready(
        &room.db, &room.goal
    )?);
    prove(&mut room, &script);
    assert_eq!(room.proof(Milestone::M1), Some(bundle), "not run again");
    assert!(room.rows().is_empty());
    Ok(())
}

#[test]
fn a_failed_proof_waits_for_a_person_who_runs_it_again() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    room.python_prints("nothing")?;
    room.merge(None, 20.0)?;
    prove(&mut room, &script);
    let failed = room.proof(Milestone::M1).ok_or("no proof")?;
    assert_eq!(room.rows(), [TodoKind::ProofFailed]);
    assert!(gate::holds_briefing(&room.db, &room.goal)?);

    let of = |bundle_id: &str| ActionParams::ProofRerun {
        bundle_id: bundle_id.into(),
    };
    let unknown = room.decide("r-1", of("G2-M1-9"));
    assert_eq!(unknown.status, ActionStatus::Rejected);
    room.python_prints("added")?;
    let again = room.decide("r-2", of(&failed.bundle_id));
    assert_eq!(again.status, ActionStatus::Accepted);
    assert!(room.rows().is_empty(), "it runs again");
    let twice = room.decide("r-3", of(&failed.bundle_id));
    assert_eq!(twice.status, ActionStatus::Stale);

    room.clock.0.set(30.0);
    prove(&mut room, &script);
    let passed = room.proof(Milestone::M1).ok_or("no proof")?;
    assert_ne!(passed.bundle_id, failed.bundle_id);
    assert_eq!(
        (passed.sha, passed.artifacts[0].status.as_str()),
        (failed.sha, "pass")
    );
    assert!(room.rows().is_empty());
    assert!(!gate::holds_briefing(&room.db, &room.goal)?);
    Ok(())
}

#[test]
fn a_repair_adds_cards_to_the_failed_milestone_and_opens_a_done_goal() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    room.python_prints("nothing")?;
    room.merge(None, 20.0)?;
    orch_store::write(&mut room.db, |tx| {
        work::set_goal_state(tx, "G2", "done", 21.0)?;
        v4::set_goal_phase(tx, "G2", "running", 21.0).map(|_| ())
    })?;
    prove(&mut room, &script);
    let failed = room.proof(Milestone::M1).ok_or("no proof")?;
    let fix = ActionParams::ProofFixCard {
        bundle_id: failed.bundle_id,
    };
    // The first answer reuses a slug of the goal, the second one is good.
    script.say(&cards());
    script.say(
        &json!({"cards": [
            card("repair-test", "test", "M2", "repair-test", true),
            card("repair", "build", "M2", "repair-test", false),
        ]})
        .to_string(),
    );
    assert_eq!(room.decide("r-1", fix).status, ActionStatus::Accepted);
    prove(&mut room, &script);
    let asked = script.asked();
    assert!(asked[asked.len() - 2].contains("nothing"), "the transcript");
    let added: i64 = room.db.query_row(
        "SELECT count(*) FROM cards WHERE slug IN ('repair-test', 'repair') \
             AND milestone = 'M1' AND goal_id = 'G2'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(added, 2);
    let goal = read::get_goal(&room.db, "G2")?.ok_or("no goal")?;
    assert_eq!(goal.state, "active");
    assert_eq!(room.phase(), GoalPhase::Running);
    assert!(room.rows().is_empty(), "the repair is under way");

    // Once merged, the milestone is proved again.
    room.python_prints("added")?;
    room.merge(None, 40.0)?;
    prove(&mut room, &script);
    let now = room.proof(Milestone::M1).ok_or("no proof")?;
    assert_eq!(now.artifacts[0].status, "pass");
    Ok(())
}

/// The row of the failed proof goes with the person's answer, so something else has to say what
/// comes of it (§25.1, §27.12).
#[test]
fn a_repair_says_that_it_is_planned_or_that_it_waits_for_an_account() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    room.python_prints("nothing")?;
    room.merge(None, 20.0)?;
    prove(&mut room, &script);
    let failed = room.proof(Milestone::M1).ok_or("no proof")?;
    let done = Some(MessageKey::StageMilestoneProofDone);
    assert_eq!(room.rows(), [TodoKind::ProofFailed]);
    assert_eq!(room.stage(), done, "that of M3");
    let fix = ActionParams::ProofFixCard {
        bundle_id: failed.bundle_id,
    };
    assert_eq!(room.decide("r-1", fix).status, ActionStatus::Accepted);
    assert!(room.rows().is_empty());
    assert_eq!(room.stage(), Some(MessageKey::StageRepairPlanning));

    room.exhaust(500.0)?;
    prove(&mut room, &script);
    assert_eq!(room.stage(), done);
    let [row] = &room.decide_now()[..] else {
        return Err("not one row".into());
    };
    assert_eq!(row.kind, TodoKind::Phase0Waiting);
    assert_eq!(row.title.key, MessageKey::TodoPhase0WaitingNoRouteTitle);
    assert_eq!((row.created_at, row.actions.len()), (21.0, 0));
    let facts = EngineFacts::new("run", 1.0);
    let snap = crate::uxview::snapshot(&room.db, &facts, 21.0, &mut Default::default())?;
    let mut notes = snap.todo.fyi.iter();
    assert!(notes.any(|i| i.kind == TodoKind::LimitsExhausted));

    script.say(
        &json!({"cards": [
            card("repair-test", "test", "M2", "repair-test", true),
            card("repair", "build", "M2", "repair-test", false),
        ]})
        .to_string(),
    );
    room.clock.0.set(500.0);
    prove(&mut room, &script);
    assert!(room.rows().is_empty() && room.stage() == done);
    let goal = read::get_goal(&room.db, "G2")?.ok_or("no goal")?;
    assert_eq!(goal.state, "active", "the repair is under way");
    Ok(())
}

/// §26.4: proofs that cannot even be started are tried twice more, and then are a person's.
#[test]
fn proofs_that_cannot_be_run_get_the_row_after_the_third_try() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    room.python_prints("added")?;
    let git = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
    let main = git.rev_parse(crate::mergeq::MAIN_REF)?;
    room.merge(None, 20.0)?;
    room.db
        .execute("UPDATE merges SET candidate_sha = ?1", [&main])?;
    let (objects, away) = (git.path.join("objects"), git.path.join("away"));
    fs::rename(&objects, &away)?;
    let (mut proofs, mut planning) = (Proofs::default(), Planning::default());
    for now in [21.0, 82.0, 143.0] {
        assert!(room.rows().is_empty() && gate::holds_briefing(&room.db, &room.goal)?);
        room.clock.0.set(now);
        go_on(&mut room, &mut proofs, &mut planning);
    }
    let [row] = &room.decide_now()[..] else {
        return Err("not one row".into());
    };
    assert_eq!(row.kind, TodoKind::ProofFailed);
    let count = |name: &str| row.title.args[name].clone();
    assert_eq!(
        (count("not_run"), count("failed")),
        (Scalar::Int(1), Scalar::Int(0))
    );
    let shown = room.proof(Milestone::M1).ok_or("no proof")?;
    assert_eq!(shown.sha, main);
    // It is for the person now, also a minute later.
    room.clock.0.set(204.0);
    go_on(&mut room, &mut proofs, &mut planning);
    assert_eq!(room.proof(Milestone::M1).as_ref(), Some(&shown));

    fs::rename(&away, &objects)?;
    let again = ActionParams::ProofRerun {
        bundle_id: shown.bundle_id,
    };
    assert_eq!(room.decide("r-1", again).status, ActionStatus::Accepted);
    room.clock.0.set(205.0);
    go_on(&mut room, &mut proofs, &mut planning);
    let now = room.proof(Milestone::M1).ok_or("no proof")?;
    assert_eq!(now.artifacts[0].status, "pass");
    Ok(())
}

impl Room {
    /// The cards of M1 merged, `main` gone with all its commits left, and an interpreter that writes
    /// down that it ran. The commit of `main`, and where that is written.
    fn without_main(script: &Script) -> Test<(Self, crate::gitops::Canonical, String, PathBuf)> {
        let mut room = Self::launched(script)?;
        let ran = room.python.with_extension("ran");
        let writes = format!("#!/bin/sh\necho >> '{}'\necho added\n", ran.display());
        fs::write(&room.python, writes)?;
        let git = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
        room.merge(Some("M1"), 20.0)?;
        let main = room.lose_main()?.1;
        room.db
            .execute("UPDATE merges SET candidate_sha = ?1", [&main])?;
        Ok((room, git, main, ran))
    }

    /// Take `main` away and leave its commits. The repository, and the commit it was on.
    fn lose_main(&self) -> Test<(crate::gitops::Canonical, String)> {
        let git = crate::manager::runtime::registered(&self.paths, &self.db, "R1")?;
        let main = git.rev_parse(crate::mergeq::MAIN_REF)?;
        git.run(
            &["update-ref", "-d", crate::mergeq::MAIN_REF],
            crate::gitops::Run::default(),
        )?;
        Ok((git, main))
    }
}

/// The database still names the commit of the last merge, but nothing says that it is `main`.
#[test]
fn proofs_are_not_run_on_the_last_merge_while_main_cannot_be_read() -> Test {
    let script = Script::default();
    let (mut room, git, main, ran) = Room::without_main(&script)?;
    let preview = room.paths.root.join("previews").join(&room.goal);
    let (mut proofs, mut planning) = (Proofs::default(), Planning::default());
    for now in [21.0, 82.0, 143.0] {
        assert!(room.rows().is_empty() && gate::holds_briefing(&room.db, &room.goal)?);
        assert_eq!(room.proof(Milestone::M1), None);
        room.clock.0.set(now);
        go_on(&mut room, &mut proofs, &mut planning);
        assert!(!ran.exists() && !preview.exists(), "at {now}");
    }
    let [row] = &room.decide_now()[..] else {
        return Err("not one row".into());
    };
    assert_eq!(row.kind, TodoKind::ProofFailed);
    let counts = ["not_run", "failed"].map(|name| row.title.args[name].clone());
    assert_eq!(counts, [Scalar::Int(1), Scalar::Int(0)]);
    let shown = room.proof(Milestone::M1).ok_or("no proof")?;
    assert_eq!(shown.artifacts[0].status, "skipped");

    git.set_ref(crate::mergeq::MAIN_REF, &main)?;
    let again = ActionParams::ProofRerun {
        bundle_id: shown.bundle_id,
    };
    assert_eq!(room.decide("r-1", again).status, ActionStatus::Accepted);
    room.clock.0.set(205.0);
    go_on(&mut room, &mut proofs, &mut planning);
    let now = room.proof(Milestone::M1).ok_or("no proof")?;
    assert_eq!((now.sha, now.artifacts[0].status.as_str()), (main, "pass"));
    assert!(ran.exists() && preview.exists());
    Ok(())
}

/// What was stored of a run in which nothing ran is no evidence of its commit.
#[test]
fn proofs_of_which_none_ran_are_run_again_on_main_as_it_is_then() -> Test {
    let script = Script::default();
    let (mut room, git, main, ran) = Room::without_main(&script)?;
    let (mut proofs, mut planning) = (Proofs::default(), Planning::default());
    let mut at = |room: &mut Room, now| {
        room.clock.0.set(now);
        go_on(room, &mut proofs, &mut planning);
    };
    for now in [21.0, 82.0, 143.0] {
        at(&mut room, now);
    }
    let shown = room.proof(Milestone::M1).ok_or("no proof")?;
    let again = ActionParams::ProofRerun {
        bundle_id: shown.bundle_id.clone(),
    };
    assert_eq!(
        room.decide("r-1", again.clone()).status,
        ActionStatus::Accepted
    );
    assert!(room.rows().is_empty(), "it runs again");
    assert_eq!(room.decide("r-2", again).status, ActionStatus::Stale);
    at(&mut room, 205.0);
    assert!(!ran.exists(), "main is still gone");
    assert_eq!(room.proof(Milestone::M1), Some(shown));

    let newer = git.commit_for_tree(&git.tree_of(&main)?, Some(&main))?;
    git.set_ref(crate::mergeq::MAIN_REF, &newer)?;
    at(&mut room, 266.0);
    let now = room.proof(Milestone::M1).ok_or("no proof")?;
    assert_eq!((now.sha, now.artifacts[0].status.as_str()), (newer, "pass"));
    assert!(room.rows().is_empty());
    Ok(())
}

/// The row of proofs that did not run offers a repair, too. Its cards run on `main`.
#[test]
fn a_repair_is_not_planned_while_main_cannot_be_read() -> Test {
    let script = Script::default();
    let (mut room, git, main, _) = Room::without_main(&script)?;
    let (mut proofs, mut planning) = (Proofs::default(), Planning::default());
    planning.connect(Box::new(script.clone()));
    let mut at = |room: &mut Room, now| {
        room.clock.0.set(now);
        go_on(room, &mut proofs, &mut planning);
    };
    for now in [21.0, 82.0, 143.0] {
        at(&mut room, now);
    }
    let shown = room.proof(Milestone::M1).ok_or("no proof")?;
    let fix = ActionParams::ProofFixCard {
        bundle_id: shown.bundle_id,
    };
    let asked = script.asked().len();
    let accepted = |r: ActionResponse| r.status == ActionStatus::Accepted;
    assert!(accepted(room.decide("r-1", fix.clone())));
    for now in [205.0, 266.0, 327.0] {
        assert!(room.rows().is_empty(), "before {now}");
        at(&mut room, now);
        assert_eq!(script.asked().len(), asked, "at {now}");
    }
    assert_eq!(room.rows(), [TodoKind::ProofFailed], "for the person again");

    git.set_ref(crate::mergeq::MAIN_REF, &main)?;
    script.say(
        &json!({"cards": [
            card("repair-test", "test", "M2", "repair-test", true),
            card("repair", "build", "M2", "repair-test", false),
        ]})
        .to_string(),
    );
    assert!(accepted(room.decide("r-2", fix)));
    at(&mut room, 388.0);
    assert_eq!(script.asked().len(), asked + 1);
    assert!(room.rows().is_empty(), "the repair is under way");
    Ok(())
}

/// The cards run on `main`. Without it the planner would get an empty folder.
#[test]
fn no_cards_are_planned_while_main_cannot_be_read() -> Test {
    let script = Script::new(&[NO_QUESTIONS, &design("Notes")]);
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    run_until_settled(&room, &script);
    room.confirm();
    // Prepared, and the first call for its cards gets no answer.
    run_until_settled(&room, &script);
    assert_eq!(room.phase(), GoalPhase::Planning);
    let (git, main) = room.lose_main()?;
    let asked = script.asked().len();
    let mut planning = Planning::default();
    planning.connect(Box::new(script.clone()));
    let mut at = |room: &mut Room, now| {
        room.clock.0.set(now);
        go_on(room, &mut Proofs::default(), &mut planning);
    };
    for now in [2000.0, 2061.0, 2122.0] {
        assert!(!crate::control::repository_changed(&room.db)?);
        at(&mut room, now);
        assert_eq!(script.asked().len(), asked, "at {now}");
    }
    // Nothing else may look at the repository now, and the goal would wait unseen.
    assert!(crate::control::repository_changed(&room.db)?);

    git.set_ref(crate::mergeq::MAIN_REF, &main)?;
    script.say(&cards());
    at(&mut room, 2183.0);
    assert_eq!(script.asked().len(), asked + 1);
    let tree = script.trees.lock().unwrap().last().cloned().flatten();
    assert_eq!(tree, Some(git.tree_of(&main)?));
    assert_eq!(room.phase(), GoalPhase::Launching);
    Ok(())
}

/// Without a `main` a repository is a new project only while orch never gave it one.
#[test]
fn a_later_goal_is_not_asked_about_as_a_new_project_while_main_is_gone() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    let (git, main) = room.lose_main()?;
    room.goal = room.start(ApprovalMode::ReviewImportant)?;
    let asked = script.asked().len();
    let mut planning = Planning::default();
    planning.connect(Box::new(script.clone()));
    script.say(QUESTIONS);
    room.clock.0.set(21.0);
    go_on(&mut room, &mut Proofs::default(), &mut planning);
    assert_eq!(script.asked().len(), asked);
    assert_eq!(room.phase(), GoalPhase::Intake);

    git.set_ref(crate::mergeq::MAIN_REF, &main)?;
    room.clock.0.set(82.0);
    go_on(&mut room, &mut Proofs::default(), &mut planning);
    assert_eq!(room.phase(), GoalPhase::Questioning);
    Ok(())
}

/// A person can skip the goal's end-to-end card. A proof that fails later is repaired all the
/// same: a repair cannot bring another such card, so none may be asked of it.
#[test]
fn a_repair_is_taken_after_the_end_to_end_card_was_skipped() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    room.python_prints("nothing")?;
    let skipped = room.db.execute(
        "UPDATE cards SET state = 'cancelled' WHERE json_extract(spec, '$.end_to_end')",
        [],
    )?;
    assert_eq!(skipped, 1);
    room.merge(Some("M1"), 20.0)?;
    prove(&mut room, &script);
    let failed = room.proof(Milestone::M1).ok_or("no proof")?;
    script.say(
        &json!({"cards": [
            card("repair-test", "test", "M2", "repair-test", false),
            card("repair", "build", "M2", "repair-test", false),
        ]})
        .to_string(),
    );
    let fix = ActionParams::ProofFixCard {
        bundle_id: failed.bundle_id,
    };
    assert_eq!(room.decide("r-1", fix).status, ActionStatus::Accepted);
    prove(&mut room, &script);
    let added: i64 = room.db.query_row(
        "SELECT count(*) FROM cards WHERE slug IN ('repair-test', 'repair')",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(added, 2);
    assert!(room.rows().is_empty(), "the repair is under way");
    Ok(())
}

impl Room {
    /// Every card merged, and the proof of M2 failed: a search for a note that nothing stored,
    /// which no right result can pass.
    fn searching(script: &Script) -> Test<Self> {
        let mut draft: serde_json::Value = serde_json::from_str(&design("Notes"))?;
        draft["milestones"][1]["proofs"] = json!([{
            "path": "success", "argv": ["python", "-m", "notes", "search", "milk"],
            "stdin": null, "exit_code": 0, "stdout_contains": ["milk"],
        }]);
        let mut room = Self::launched_with(script, &draft.to_string())?;
        fs::write(
            &room.python,
            "#!/bin/sh\ncase \"$3\" in\nsearch) grep \"$4\" notes.txt || echo no note ;;\n\
             add | '') echo \"$4\" >> notes.txt; echo added ;;\n\
             *) echo \"no command $3\"; exit 2 ;;\nesac\n",
        )?;
        room.merge(None, 20.0)?;
        prove(&mut room, script);
        assert_eq!(room.rows(), [TodoKind::ProofFailed]);
        Ok(room)
    }

    /// The person asks for the repair of the last proof of M2, and the planner gives `answers`.
    fn repair(&mut self, script: &Script, id: &str, answers: &[serde_json::Value]) -> Test {
        for answer in answers {
            script.say(&answer.to_string());
        }
        let failed = self.proof(Milestone::M2).ok_or("no proof")?;
        let fix = ActionParams::ProofFixCard {
            bundle_id: failed.bundle_id,
        };
        assert_eq!(self.decide(id, fix).status, ActionStatus::Accepted);
        prove(self, script);
        Ok(())
    }

    /// The last proof of M2: what it showed of each command.
    fn searched(&self) -> Test<Vec<(String, String)>> {
        let proof = self.proof(Milestone::M2).ok_or("no proof")?;
        let shown = proof.artifacts.into_iter();
        Ok(shown
            .map(|a| (a.proof_id.unwrap_or_default(), a.status))
            .collect())
    }
}

/// An answer that repairs a proof with one command.
fn command(argv: &[&str]) -> serde_json::Value {
    json!({"cards": [], "commands": [{"argv": argv, "stdin": null}]})
}

fn said(shown: &[(&str, &str)]) -> Vec<(String, String)> {
    let owned = |(id, status): &(&str, &str)| ((*id).to_owned(), (*status).to_owned());
    shown.iter().map(owned).collect()
}

/// The repair adds what stores the note, and not a program that prints the word anyway.
#[test]
fn a_proof_without_its_data_gets_the_command_that_stores_it() -> Test {
    let script = Script::default();
    let mut room = Room::searching(&script)?;
    let asked = script.asked();
    let planned = asked.last().ok_or("no plan")?;
    assert!(planned.contains("depends on every build card that brings one of them"));
    let failed = room.proof(Milestone::M2).ok_or("no proof")?;
    let before = room.goal().blueprint.ok_or("no design")?;

    let add = command(&["python", "-m", "notes", "add", "milk"]);
    let mut both = add.clone();
    both["cards"] = json!([card("repair", "build", "M2", "add-test", false)]);
    // Neither may a command store the note past the product.
    let past = command(&["sh", "-c", "echo milk > notes.txt"]);
    room.repair(&script, "r-1", &[both, past, add])?;
    let asked = script.asked();
    assert!(asked[asked.len() - 3].contains("whose only use is to satisfy a proof"));
    assert!(asked[asked.len() - 2].contains("cards or commands, not both"));
    assert!(asked[asked.len() - 1].contains("starts the program that a proof of the design"));

    let shown = said(&[("m2-cli-1-data-1", "pass"), ("m2-cli-1", "pass")]);
    assert_eq!(room.searched()?, shown);
    let now = room.proof(Milestone::M2).ok_or("no proof")?;
    assert_eq!(now.sha, failed.sha);
    assert!(room.rows().is_empty() && !gate::holds_briefing(&room.db, &room.goal)?);
    let cards: i64 =
        room.db
            .query_row("SELECT count(*) FROM cards WHERE goal_id = 'G2'", [], |r| {
                r.get(0)
            })?;
    assert_eq!(cards, 3, "none was added");

    // The design has one command more, and is the confirmed one that workers and judges read.
    let mut after = room.goal().blueprint.ok_or("no design")?;
    assert_eq!(after.confirmed, before.confirmed);
    assert_eq!(after.version, before.version + 1);
    assert!(room.brief().contains("m2-cli-1-data-1"));
    let proofs = &mut after.contracts.verification.proofs;
    proofs.retain(|p| p.proof_id != "m2-cli-1-data-1");
    assert_eq!(*proofs, before.contracts.verification.proofs);
    Ok(())
}

/// The planner guesses the commands. What a wrong one shows is not asked, and the next repair
/// puts another in its place.
#[test]
fn a_wrong_command_before_a_proof_does_not_stay_in_the_way() -> Test {
    let script = Script::default();
    let mut room = Room::searching(&script)?;
    let store = command(&["python", "-m", "notes", "store", "milk"]);
    room.repair(&script, "r-1", &[store])?;
    let shown = said(&[("m2-cli-1-data-1", "fail"), ("m2-cli-1", "fail")]);
    assert_eq!(room.searched()?, shown);
    assert_eq!(room.rows(), [TodoKind::ProofFailed]);

    let mut add = command(&["python3", "-m", "notes", "add", "milk"]);
    let unknown = json!({"argv": ["python", "-m", "notes", "sync"], "stdin": null});
    let commands = add["commands"].as_array_mut().ok_or("no commands")?;
    commands.push(unknown);
    room.repair(&script, "r-2", &[add])?;
    let asked = script.asked();
    let last = asked.last().ok_or("not asked")?;
    assert!(last.contains("no command store"), "{last}");
    // The search passes, whatever the useless command beside the right one does.
    let shown = said(&[
        ("m2-cli-1-data-2", "pass"),
        ("m2-cli-1-data-3", "fail"),
        ("m2-cli-1", "pass"),
    ]);
    assert_eq!(room.searched()?, shown);
    assert!(room.rows().is_empty() && !gate::holds_briefing(&room.db, &room.goal)?);
    let design = room.goal().blueprint.ok_or("no design")?;
    let ids = &design.contracts.work.milestones[1].proofs;
    assert_eq!(ids, &["m2-cli-1-data-2", "m2-cli-1-data-3", "m2-cli-1"]);
    let mut proofs = design.contracts.verification.proofs.iter();
    assert!(!proofs.any(|p| p.proof_id == "m2-cli-1-data-1"));
    Ok(())
}

/// No proof that the person confirmed is taken for a command of an earlier repair: not an
/// optional one right before the proof that failed, and none with an id like that of a command.
#[test]
fn a_repair_leaves_the_proofs_of_the_design() -> Test {
    let script = Script::default();
    let mut room = Room::searching(&script)?;
    let mut bp = room.goal().blueprint.ok_or("no design")?;
    let proofs = &mut bp.contracts.verification.proofs;
    let at = proofs.iter().position(|p| p.proof_id == "m2-cli-1");
    let at = at.ok_or("no search")?;
    let search = proofs[at].clone();
    let mut stored = search.clone();
    stored.proof_id = "m2-cli-1-data-7".into();
    let command = stored.command.as_mut().ok_or("no command")?;
    let words = command.argv.len() - 2;
    command.argv[words..].clone_from_slice(&["add".into(), "bread".into()]);
    stored.expect.stdout_contains = vec!["added".into()];
    let optional = |id: &str| orch_contract::ProofStep {
        proof_id: id.into(),
        required: false,
        ..search.clone()
    };
    let of_m2 = [
        stored,
        optional("m2-cli-9"),
        optional("m2-cli-1-data-manual"),
        optional("m2-cli-1-data-3"),
    ];
    let kept: Vec<String> = of_m2.iter().map(|p| p.proof_id.clone()).collect();
    proofs.splice(at..at, of_m2);
    proofs.insert(0, optional("m2-cli-1-data-5"));
    let stages = &mut bp.contracts.work.milestones;
    stages[1].proofs.splice(0..0, kept.clone());
    stages[0].proofs.insert(0, "m2-cli-1-data-5".into());
    let origin = |n: u8| format!("contracts.verification.proofs.m2-cli-1-data-{n}");
    let theirs = [
        (origin(7), orch_contract::FieldOrigin::Human),
        (origin(3), orch_contract::FieldOrigin::AiDecided),
    ];
    bp.field_origins.extend(theirs);
    bp.version += 1;
    bp.hash.clear();
    save_blueprint(&mut room.db, &bp).map_err(|e| format!("{e:?}"))?;

    for (id, word, added) in [("r-1", "store", "8"), ("r-2", "add", "9")] {
        let answer = self::command(&["python", "-m", "notes", word, "milk"]);
        room.repair(&script, id, &[answer])?;
        let design = room.goal().blueprint.ok_or("no design")?;
        let mut ids = kept.clone();
        ids.extend([format!("m2-cli-1-data-{added}"), "m2-cli-1".into()]);
        assert_eq!(design.contracts.work.milestones[1].proofs, ids);
        assert!(
            design.contracts.work.milestones[0]
                .proofs
                .contains(&"m2-cli-1-data-5".into())
        );
        ids.insert(0, "m2-cli-1-data-5".into());
        let proofs = design.contracts.verification.proofs.iter();
        let of_m2 = proofs.filter(|p| p.proof_id.starts_with("m2-"));
        assert!(of_m2.map(|p| &p.proof_id).eq(&ids));
        // The next repair tells its own by this.
        let origins = design.field_origins.iter();
        let origins = origins.filter(|(f, _)| f.starts_with("contracts.verification.proofs."));
        let added = origins.filter(|(_, by)| **by == orch_contract::FieldOrigin::AiAuto);
        assert_eq!(added.count(), 1);
    }
    assert!(room.rows().is_empty());
    Ok(())
}

/// A design from before a rule was confirmed without it. No new version of it can be stored, so
/// the person gets the row back, and the manager goes on.
#[test]
fn commands_for_a_design_that_breaks_a_newer_rule_give_the_row_back() -> Test {
    let script = Script::default();
    let mut room = Room::searching(&script)?;
    room.db.execute(
        "UPDATE blueprints SET contracts_json =
             json_set(contracts_json, '$.work.milestones[2].proofs', json('[]'))",
        [],
    )?;
    let before = room.goal().blueprint.ok_or("no design")?;
    let add = command(&["python", "-m", "notes", "add", "milk"]);
    room.repair(&script, "r-1", &[add.clone(), add.clone(), add])?;
    let asked = script.asked();
    let last = asked.last().ok_or("not asked")?;
    assert!(last.contains("no_success_proof at"), "{last}");
    assert_eq!(room.rows(), [TodoKind::ProofFailed]);
    assert_eq!(room.goal().blueprint, Some(before));
    Ok(())
}

#[test]
fn an_unusable_repair_gives_the_row_back() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    room.python_prints("nothing")?;
    room.merge(Some("M1"), 20.0)?;
    prove(&mut room, &script);
    let failed = room.proof(Milestone::M1).ok_or("no proof")?;
    let before = script.asked().len();
    for _ in 0..3 {
        script.say("{}");
    }
    let fix = ActionParams::ProofFixCard {
        bundle_id: failed.bundle_id,
    };
    assert_eq!(room.decide("r-1", fix).status, ActionStatus::Accepted);
    prove(&mut room, &script);
    assert_eq!(script.asked().len(), before + 3);
    assert_eq!(room.rows(), [TodoKind::ProofFailed]);
    Ok(())
}

/// DESIGN.md §25.5, §27.8: a proof's two runs are the same SHA run twice, so flakiness means
/// the product, not the first run. A notes tool that keeps its notes in the folder it runs
/// in, and refuses a note it already has, is correct and must pass.
#[test]
fn the_second_run_of_a_proof_does_not_see_what_the_first_one_wrote() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    fs::write(
        &room.python,
        "#!/bin/sh\nif [ -e notes.txt ]; then echo 'that note is already there'; exit 1; fi\n\
         echo note > notes.txt\necho added a note\n",
    )?;
    room.merge(Some("M1"), 20.0)?;
    prove(&mut room, &script);
    let bundle = room.proof(Milestone::M1).ok_or("no proof")?;
    let artifact = &bundle.artifacts[0];
    let excerpt = artifact.excerpt.as_ref().map(|e| e.text.clone());
    assert_eq!(
        (artifact.status.as_str(), artifact.flaky),
        ("pass", false),
        "{excerpt:?}"
    );
    assert!(room.rows().is_empty(), "{:?}", room.rows());
    assert!(!gate::holds_briefing(&room.db, &room.goal)?);
    Ok(())
}

/// Each run has a scratch HOME and TMPDIR of its own, as the local checks do (local.rs), so a
/// tool that keeps its state under `~` never reads or writes the person's own home.
#[test]
fn a_proof_run_has_a_home_of_its_own() -> Test {
    let script = Script::default();
    let mut room = Room::launched(&script)?;
    fs::write(
        &room.python,
        "#!/bin/sh\necho added home=${HOME:-unset} tmp=${TMPDIR:-unset}\n",
    )?;
    room.merge(Some("M1"), 20.0)?;
    prove(&mut room, &script);
    let bundle = room.proof(Milestone::M1).ok_or("no proof")?;
    let text = bundle.artifacts[0]
        .excerpt
        .as_ref()
        .map(|e| e.text.clone())
        .unwrap_or_default();
    assert!(
        !text.contains("home=unset") && !text.contains("tmp=unset"),
        "{text}"
    );
    Ok(())
}

// ------------------------------------------------- what the worker and the judge are told

const KEPT: &str = "Keep notes in notes.json";

impl Room {
    /// Like [`Self::launched`], after a person answered one question in their own words.
    fn launched_with_an_answer(script: &Script) -> Test<Self> {
        let mut room = Self::new(ApprovalMode::ReviewImportant)?;
        for answer in [QUESTIONS, &design("Notes"), &cards()] {
            script.say(answer);
        }
        run_until_settled(&room, script);
        let (id, now) = (room.goal.clone(), room.clock.now());
        session::answer_question(&mut room.db, &id, "q1", AnswerChoice::Free, Some(KEPT), now)
            .map_err(|e| format!("{e:?}"))?;
        if room.phase() == GoalPhase::Questioning {
            session::finish_questions(&mut room.db, &id, now).map_err(|e| format!("{e:?}"))?;
        }
        run_until_settled(&room, script);
        room.confirm();
        run_until_settled(&room, script);
        session::launch_goal(&mut room.db, &room.goal, LaunchMode::Now, 10.0)
            .map_err(|e| format!("{e:?}"))?;
        Ok(room)
    }

    fn brief(&self) -> String {
        self.brief_for("C1")
    }

    fn brief_for(&self, card: &str) -> String {
        let goal = read::get_goal(&self.db, &self.goal).unwrap().unwrap();
        goal_brief(&self.db, &goal, card).unwrap()
    }
}

fn at(text: &str, part: &str) -> usize {
    text.find(part)
        .unwrap_or_else(|| panic!("{part:?} is not in:\n{text}"))
}

#[test]
fn the_brief_puts_what_the_person_confirmed_ahead_of_the_goal_words() -> Test {
    let script = Script::default();
    let room = Room::launched_with_an_answer(&script)?;
    let brief = room.brief();
    let words = at(&brief, "Write a small notes tool");
    for confirmed in [
        "Where do notes live?",
        KEPT,
        "Result: Notes",
        "Use: notes add TEXT",
        "M1: Add a note",
        "output contains \"added\"",
    ] {
        assert!(at(&brief, confirmed) < words, "{confirmed}");
    }
    Ok(())
}

const WINS: &str = "where they differ, this design wins";

impl Room {
    /// From screen 2 or 3 back to screen 1: the engine copies the design to the next version.
    fn back_to_the_design(&mut self) -> Test {
        self.db.execute(
            "UPDATE goals SET phase = 'planning' WHERE id = ?1",
            [&self.goal],
        )?;
        session::prepare_back_to_blueprint(&mut self.db, &self.goal, 20.0)
            .map_err(|e| format!("{e:?}"))?;
        Ok(())
    }

    /// Auto's countdown ran out on the latest version.
    fn auto_confirms(&mut self) -> Test {
        let goal = self.goal.clone();
        orch_store::write(&mut self.db, |tx| {
            let latest = v4::latest_blueprint(tx, &goal)?.map_or(0, |b| b.version);
            v4::confirm_blueprint(tx, &goal, latest, "auto", 30.0).map(|_| ())
        })?;
        Ok(())
    }
}

#[test]
fn a_design_outranks_the_answer_only_after_a_person_acted_on_it() -> Test {
    let script = Script::default();
    let mut room = Room::launched_with_an_answer(&script)?;
    assert!(room.brief().contains(WINS), "{}", room.brief());

    // Auto's first design is a model's reading of the answer, not a change of it.
    room.db
        .execute("UPDATE blueprints SET confirmed_by = 'auto'", [])?;
    assert!(!room.brief().contains(WINS), "{}", room.brief());

    // Going back copies it unchanged: still nobody's decision.
    room.back_to_the_design()?;
    room.auto_confirms()?;
    assert!(!room.brief().contains(WINS), "{}", room.brief());

    // A design made after a person asked for a change is theirs, whoever confirms it.
    room.back_to_the_design()?;
    let id = room.goal.clone();
    drive::revise_blueprint(&mut room.db, &id, None, "Use SQLite instead", 25.0)
        .map_err(|e| format!("{e:?}"))?;
    let mut next = room.goal().blueprint.ok_or("no design")?;
    next.version += 1;
    next.hash.clear();
    next.confirmed = None;
    next.summary.headline.text = "Notes in SQLite".into();
    save_blueprint(&mut room.db, &next).map_err(|e| format!("{e:?}"))?;
    room.auto_confirms()?;
    assert!(room.brief().contains(WINS), "{}", room.brief());
    Ok(())
}

#[test]
fn a_copy_of_a_design_a_person_confirmed_keeps_its_rank() -> Test {
    let script = Script::default();
    let mut room = Room::launched_with_an_answer(&script)?;
    room.back_to_the_design()?;
    room.auto_confirms()?;
    assert!(room.brief().contains(WINS), "{}", room.brief());
    Ok(())
}

#[test]
fn a_design_that_is_opened_again_says_the_mode_the_goal_has_now() -> Test {
    let script = Script::default();
    let mut room = Room::launched_with_an_answer(&script)?;
    let id = room.goal.clone();
    for mode in [ApprovalMode::Auto, ApprovalMode::ReviewImportant] {
        crate::phase0::blueprint::set_approval_mode(&mut room.db, &id, None, mode, 15.0)
            .map_err(|e| format!("{e:?}"))?;
        room.back_to_the_design()?;
        let bp = room.goal().blueprint.ok_or("no design")?;
        assert_eq!((bp.approval_mode, bp.confirmed.as_ref()), (mode, None));
        let alone = bp.contracts.work.landing.auto_apply;
        assert_eq!(alone, mode == ApprovalMode::Auto);
        let hash = crate::phase0::blueprint::canonical_blueprint_hash(&bp);
        assert_eq!(hash.map_err(|e| format!("{e:?}"))?, bp.hash);
        // The person confirmed all of it but the mode.
        room.auto_confirms()?;
        assert!(room.brief().contains(WINS), "{}", room.brief());
    }
    Ok(())
}

impl Room {
    fn answered_with(&mut self, text: &str) -> Test {
        self.db.execute(
            "UPDATE phase0_sessions SET questions_json =
                 json_set(questions_json, '$[0].answer.free_text.text', ?1)",
            [text],
        )?;
        Ok(())
    }
}

#[test]
fn a_long_korean_goal_reaches_the_brief_whole() -> Test {
    let script = Script::default();
    let mut room = Room::launched_with_an_answer(&script)?;
    room.answered_with(&"\u{b098}".repeat(2_000))?;
    let words = format!("{}END", "\u{ac00}".repeat(3_900));
    room.db.execute("UPDATE goals SET prompt = ?1", [&words])?;
    let brief = room.brief();
    assert!(brief.ends_with(&words), "{}", brief.len());
    Ok(())
}

#[test]
fn one_long_answer_is_kept_whole_when_there_is_room() -> Test {
    let script = Script::default();
    let mut room = Room::launched_with_an_answer(&script)?;
    let answer = format!("{}END", "\u{b098}".repeat(1_500));
    room.answered_with(&answer)?;
    assert!(room.brief().contains(&answer), "{}", room.brief());
    Ok(())
}

#[test]
fn a_goal_without_a_design_reads_as_it_was_written() -> Test {
    let room = Room::new(ApprovalMode::ReviewImportant)?;
    assert_eq!(room.brief(), "Write a small notes tool");
    Ok(())
}

#[test]
fn the_brief_follows_the_latest_confirmed_design() -> Test {
    let script = Script::default();
    let mut room = Room::launched_with_an_answer(&script)?;
    let mut next = room.goal().blueprint.ok_or("no design")?;
    next.version += 1;
    next.hash.clear();
    next.confirmed = None;
    next.summary.headline.text = "Notes with tags".into();
    let next = save_blueprint(&mut room.db, &next).map_err(|e| format!("{e:?}"))?;
    assert!(
        !room.brief().contains("Notes with tags"),
        "not confirmed yet"
    );

    orch_store::write(&mut room.db, |tx| {
        v4::confirm_blueprint(tx, &next.goal_id, next.version, "human", 30.0).map(|_| ())
    })?;
    let brief = room.brief();
    assert!(brief.contains("Result: Notes with tags"), "{brief}");
    assert!(brief.contains("version 2"), "{brief}");
    Ok(())
}

#[test]
fn an_oversized_design_is_cut_with_a_note_and_keeps_the_answers() -> Test {
    let script = Script::default();
    let mut room = Room::launched_with_an_answer(&script)?;
    let mut next = room.goal().blueprint.ok_or("no design")?;
    next.version += 1;
    next.hash.clear();
    next.confirmed = None;
    let section = next.summary.sections[0].clone();
    next.summary.sections = (0..40)
        .map(|i| {
            let mut s = section.clone();
            s.title.text = format!("Part {i}");
            s.body.text = "a detail of the result. ".repeat(60);
            s
        })
        .collect();
    let next = save_blueprint(&mut room.db, &next).map_err(|e| format!("{e:?}"))?;
    orch_store::write(&mut room.db, |tx| {
        v4::confirm_blueprint(tx, &next.goal_id, next.version, "human", 30.0).map(|_| ())
    })?;
    let words = "please keep every word of this request ".repeat(900);
    room.db.execute("UPDATE goals SET prompt = ?1", [&words])?;
    let brief = room.brief();
    assert!(brief.len() <= 24_000, "{}", brief.len());
    assert!(at(&brief, KEPT) < at(&brief, "Part 0"));
    assert!(!brief.contains("Part 39"));
    assert!(brief.contains("confirmed items did not fit"), "{brief}");
    let kept_words = &brief[at(&brief, "Original request")..];
    assert!(kept_words.len() > 1_000, "the goal words keep a share");
    assert!(kept_words.contains("characters left out"), "{kept_words}");
    Ok(())
}

#[test]
fn the_planner_is_asked_to_say_what_the_goal_leaves_out() -> Test {
    let room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes")]);
    run_until_settled(&room, &script);
    assert!(script.asked()[1].contains("leaves out"));
    Ok(())
}

#[test]
fn the_planner_is_asked_to_say_in_words_that_the_result_is_python() -> Test {
    let room = Room::new(ApprovalMode::ReviewImportant)?;
    room.speaks(&["python"])?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes")]);
    run_until_settled(&room, &script);
    let asked = &script.asked()[1];
    assert!(asked.contains("the result is a Python program"), "{asked}");
    Ok(())
}

/// The result of a goal is what was seen to work. A design that proves neither the first
/// milestone nor the last goes back to the planner. If it stays so, the screen says it, and
/// neither Auto nor a person can confirm it.
#[test]
fn a_design_without_a_success_proof_is_asked_for_again() -> Test {
    let without = |milestone: usize| -> Test<String> {
        let mut draft: serde_json::Value = serde_json::from_str(&design("Unproved"))?;
        draft["milestones"][milestone]["proofs"] = json!([]);
        Ok(draft.to_string())
    };
    let failing = design("Unproved").replace(r#""path":"success""#, r#""path":"error""#);
    for (bad, named) in [
        (without(0)?, "contracts.work.milestones[0].proofs"),
        (without(2)?, "contracts.work.milestones[2].proofs"),
        (failing, "contracts.work.milestones[0].proofs"),
    ] {
        let room = Room::new(ApprovalMode::Auto)?;
        let script = Script::new(&[NO_QUESTIONS, &bad, &design("Notes")]);
        run_until_settled(&room, &script);
        let asked = script.asked();
        let hint = format!("no_success_proof at {named}");
        assert!(asked[2].contains(&hint), "{}", asked[2]);
        let bp = room.goal().blueprint.ok_or("no design")?;
        assert_eq!(
            (bp.version, bp.summary.headline.text.as_str()),
            (1, "Notes")
        );
        assert!(
            room.goal().session.countdown_deadline.is_some(),
            "Auto goes on"
        );

        let mut room = Room::new(ApprovalMode::Auto)?;
        run_until_settled(&room, &Script::new(&[NO_QUESTIONS, &bad, &bad]));
        let shown = room.goal();
        assert_eq!(shown.session.phase, GoalPhase::Blueprint);
        assert_eq!(shown.session.countdown_deadline, None, "Auto stops");
        let bp = shown.blueprint.ok_or("no design")?;
        let first = bp.violations.first().ok_or("not said")?;
        assert_eq!(first.field_path, named);
        let shown = BlueprintRef {
            goal_id: bp.goal_id.clone(),
            version: bp.version,
            hash: bp.hash.clone(),
        };
        let refused = confirm_blueprint(&mut room.db, &bp.goal_id, &shown, "human", 20.0)
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(refused, ConfirmBlueprintOutcome::Violations(bp.violations));
    }
    Ok(())
}

/// The person sees which files `git_init` did not commit before they confirm anything.
#[test]
fn a_design_names_the_files_left_out_of_the_first_commit() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let id = room.goal.clone();
    let files: Vec<String> = (0..21).map(|n| format!("keys/{n}.pem")).collect();
    orch_store::write(&mut room.db, |tx| {
        drive::note_left_out(tx, &id, &files, 1.0)
    })?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &design("Notes in JSON")]);
    run_until_settled(&room, &script);
    drive::revise_blueprint(&mut room.db, &id, None, "Use JSON", 11.0)
        .map_err(|e| format!("{e:?}"))?;
    run_until_settled(&room, &script);
    let bp = room.goal().blueprint.ok_or("no design")?;
    assert_eq!(bp.version, 2);
    let sections = bp.summary.sections.iter();
    let told: Vec<_> = sections
        .filter(|s| s.title.text == "git status --ignored")
        .map(|s| s.body.text.lines().collect::<Vec<_>>())
        .collect();
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!((told[0].len(), told[0][0]), (21, "keys/0.pem"));
    assert_eq!(told[0][20], "+1", "a long list is cut and says so");
    Ok(())
}

/// Keeps the prompt each worker got and the goal text each judge got.
#[derive(Default)]
struct Told {
    worker: Vec<String>,
    judge: Vec<String>,
    tree: String,
}

struct ToldWorker<'a>(&'a std::cell::RefCell<Told>);
struct ToldJudge<'a>(&'a std::cell::RefCell<Told>);
struct AllPass;

impl crate::manager::ports::Worker for ToldWorker<'_> {
    fn run(&mut self, job: Work<'_>) -> WorkResult {
        let mut told = self.0.borrow_mut();
        told.worker
            .push(crate::manager::prompt::render(&job, &[], None));
        WorkResult::Succeeded {
            tree: told.tree.clone(),
            served_model: None,
        }
    }
}

impl crate::manager::ports::Judge for ToldJudge<'_> {
    fn judge(&mut self, job: Review<'_>) -> Verdict {
        self.0.borrow_mut().judge.push(job.goal_prompt.to_owned());
        Verdict::new(VerdictValue::Pass, None)
    }
}

impl Checker for AllPass {
    fn check(&mut self, _: Check<'_>) -> CheckResult {
        CheckResult::Pass
    }
}

/// Main with the first test card's file added.
fn with_a_test_file(git: &Canonical) -> String {
    with_files(git, "pass", &[])
}

/// Main with a test whose body is `body`, and `more` files at the root.
fn with_files(git: &Canonical, body: &str, more: &[(&str, &str)]) -> String {
    let run = |args: &[&str], input: &str| {
        let out = git
            .run(
                args,
                crate::gitops::Run {
                    input: Some(input.as_bytes()),
                    ..Default::default()
                },
            )
            .unwrap()
            .stdout;
        String::from_utf8(out).unwrap().trim().to_owned()
    };
    let blob = run(
        &["hash-object", "-w", "--stdin"],
        &format!("def test_it():\n    {body}\n"),
    );
    let tests = run(
        &["mktree"],
        &format!("100644 blob {blob}\ttest_add_test.py\n"),
    );
    let base = main_tree(git).unwrap();
    let mut root = run(&["ls-tree", &base], "");
    root.push_str(&format!("\n040000 tree {tests}\ttests\n"));
    for (name, content) in more {
        let blob = run(&["hash-object", "-w", "--stdin"], content);
        root.push_str(&format!("100644 blob {blob}\t{name}\n"));
    }
    run(&["mktree"], &root)
}

fn offered(vendor: &str) -> Offering {
    Offering {
        id: Offering::make_id("fake", "local", vendor, None),
        harness: "fake".into(),
        route: "local".into(),
        model_alias: vendor.into(),
        model: vendor.into(),
        effort: None,
        model_vendor: vendor.into(),
        limit_owner: vendor.into(),
    }
}

#[test]
fn a_requirement_no_card_names_still_reaches_the_worker_and_the_judge() -> Test {
    let script = Script::default();
    let mut room = Room::launched_with_an_answer(&script)?;
    let specs: String = room.db.query_row(
        "SELECT group_concat(spec, ' ') FROM cards WHERE goal_id = ?1",
        [&room.goal],
        |r| r.get(0),
    )?;
    assert!(!specs.contains("notes.json"), "the planner left it out");

    let told = work(&mut room)?;
    assert!(told.worker[0].contains(KEPT), "{}", told.worker[0]);
    assert!(told.judge[0].contains(KEPT), "{}", told.judge[0]);
    Ok(())
}

/// Write skills in a home of the test, `(folder, about, body)`, and confirm all of them.
fn confirmed_skills(room: &mut Room, skills: &[(&str, &str, &str)]) -> Test<PathBuf> {
    let home = room._dir.path().join("home");
    for (name, about, body) in skills {
        let folder = home.join(".claude/skills").join(name);
        fs::create_dir_all(&folder)?;
        let text = format!("---\nname: {name}\ndescription: {about}\n---\n{body}\n");
        fs::write(folder.join("SKILL.md"), text)?;
    }
    let roots = skills::default_skill_roots(&home);
    let found = skills::sync_skills(&mut room.db, &roots, 2.0)?;
    let (ids, hashes): (Vec<_>, Vec<_>) = found.into_iter().map(|s| (s.skill_id, s.sha256)).unzip();
    let done = skills::confirm_skills(&mut room.db, &ids, &hashes, 3.0)?;
    assert_eq!(done, skills::ConfirmOutcome::Confirmed(skills.len()));
    Ok(home.join(".claude/skills"))
}

/// Run the workers of the goal until one was judged or none starts any more.
fn work(room: &mut Room) -> Test<Told> {
    let git = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
    let told = std::cell::RefCell::new(Told {
        tree: with_a_test_file(&git),
        ..Told::default()
    });
    let offerings = [offered("one"), offered("two")];
    let (mut worker, mut judge, mut checker) = (ToldWorker(&told), ToldJudge(&told), AllPass);
    let mut engine = Engine::new(
        &mut room.db,
        "R1",
        &git,
        &offerings,
        crate::manager::ports::Ports {
            worker: &mut worker,
            checker: &mut checker,
            judge: &mut judge,
            clock: &room.clock,
        },
    );
    for _ in 0..8 {
        if !told.borrow().judge.is_empty() {
            break;
        }
        engine.tick()?;
    }
    Ok(told.into_inner())
}

const MY_SKILLS: [(&str, &str, &str); 4] = [
    (
        "python-cli",
        "How I write command programs",
        "Print errors to stderr.",
    ),
    (
        "python-terminal",
        "Python terminal output",
        "Use plain colours.",
    ),
    (
        "react-pages",
        "React components for web pages",
        "Use hooks.",
    ),
    (
        "python-release",
        "Release a Python cli",
        "Then git push the tag.",
    ),
];

/// §24.4: only a confirmed skill that fits and works here goes along, and only to workers.
#[test]
fn a_worker_gets_the_confirmed_skills_that_fit_and_the_judge_none() -> Test {
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let folder = confirmed_skills(&mut room, &MY_SKILLS)?;
    run_until_settled(&room, &script);
    let bp = room.goal().blueprint.ok_or("no design")?;
    assert_eq!(bp.applied_skills, ["python-cli", "python-terminal"]);
    let origin = orch_contract::FieldOrigin::AiAuto;
    assert_eq!(bp.field_origins.get("applied_skills"), Some(&origin));

    room.confirm();
    run_until_settled(&room, &script);
    let plan = room.goal().session.plan.ok_or("no plan")?;
    for card in &plan.cards {
        assert_eq!(card.skills.as_ref(), Some(&bp.applied_skills));
    }
    session::launch_goal(&mut room.db, &room.goal, LaunchMode::Now, 10.0)
        .map_err(|e| format!("{e:?}"))?;

    // One was edited after the person confirmed it, and nobody looked again since.
    let edited = "---\nname: python-terminal\ndescription: Python terminal\n---\nOther.\n";
    fs::write(folder.join("python-terminal/SKILL.md"), edited)?;
    let told = work(&mut room)?;
    assert!(!told.judge.is_empty());
    for prompt in &told.worker {
        let (_, skills) = prompt.split_once("\n<<skills-").ok_or("no skills")?;
        let (skills, rules) = skills.split_once("\n<<end-skills-").ok_or("no end")?;
        let (_, text) = skills.split_once('\n').ok_or("no text")?;
        assert!(text.starts_with("Personal skills (advisory): orch rules take precedence"));
        assert!(text.contains("### Skill: python-cli\n"));
        assert!(text.contains("Print errors to stderr."));
        assert!(rules.contains("\nRules\n"), "the rules have the last word");
        for other in ["Use plain colours.", "Other.", "Use hooks.", "git push"] {
            assert!(!prompt.contains(other), "{other}");
        }
    }
    assert!(!told.judge.iter().any(|p| p.contains("stderr")));
    let used: String = room.db.query_row(
        "SELECT group_concat(DISTINCT skills_used) FROM attempts",
        [],
        |r| r.get(0),
    )?;
    let hash: String = room.db.query_row(
        "SELECT sha256 FROM personal_skills WHERE name = 'python-cli'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(used, format!("[\"python-cli {hash}\"]"));
    Ok(())
}

#[test]
fn no_worker_gets_a_skill_the_person_turned_off() -> Test {
    for policy in [
        "[skills]\nauto_scan = false\n",
        "[skills]\ndisabled = [\"K1\", \"K2\"]\n",
    ] {
        let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
        let mut room = Room::new(ApprovalMode::ReviewImportant)?;
        confirmed_skills(&mut room, &MY_SKILLS[..2])?;
        run_until_settled(&room, &script);
        room.confirm();
        run_until_settled(&room, &script);
        let bp = room.goal().blueprint.ok_or("no design")?;
        assert_eq!(bp.applied_skills.len(), 2);
        session::launch_goal(&mut room.db, &room.goal, LaunchMode::Now, 10.0)
            .map_err(|e| format!("{e:?}"))?;
        apply_settings(&mut room.db, policy)?;
        let told = work(&mut room)?;
        assert!(!told.worker.is_empty(), "{policy}");
        assert!(
            !told.worker.iter().any(|p| p.contains("skills-")),
            "{policy}"
        );
    }
    Ok(())
}

/// Fails the first `.0` checks as the executable stages report it, then passes.
struct Failing(usize);

impl Checker for Failing {
    fn check(&mut self, _: Check<'_>) -> CheckResult {
        if self.0 == 0 {
            return CheckResult::Pass;
        }
        self.0 -= 1;
        CheckResult::Fail("acceptance criteria failed".into())
    }
}

#[test]
fn a_failed_check_is_in_the_next_workers_prompt_and_a_repeat_is_named() -> Test {
    let script = Script::default();
    let mut room = Room::launched_with_an_answer(&script)?;
    let git = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
    let told = std::cell::RefCell::new(Told {
        tree: with_a_test_file(&git),
        ..Told::default()
    });
    let offerings = [offered("one"), offered("two")];
    let (mut worker, mut judge, mut checker) = (ToldWorker(&told), ToldJudge(&told), Failing(2));
    let mut engine = Engine::new(
        &mut room.db,
        "R1",
        &git,
        &offerings,
        crate::manager::ports::Ports {
            worker: &mut worker,
            checker: &mut checker,
            judge: &mut judge,
            clock: &room.clock,
        },
    );
    for _ in 0..12 {
        if told.borrow().worker.len() >= 3 {
            break;
        }
        engine.tick()?;
    }
    let told = told.borrow();
    let second = &told.worker[1];
    for part in [
        "\"cause\": \"implementation\"",
        "acceptance criteria failed",
        "python -m pytest tests/test_add_test.py",
        "\"required_tests\"",
        "tests/test_add_test.py::test_it",
    ] {
        let body = &second[at(second, "from=handoff")..];
        assert!(body.contains(part), "{part:?} is not in:\n{second}");
    }
    assert!(!second.contains("_as_attempt\": "), "{second}");
    assert!(
        told.worker[2].contains("\"same_change_as_attempt\": 1"),
        "{}",
        told.worker[2]
    );
    Ok(())
}

/// Gives the next of its trees for each attempt, and keeps what it was told.
struct Changing<'a>(&'a std::cell::RefCell<Told>, Vec<String>);

impl crate::manager::ports::Worker for Changing<'_> {
    fn run(&mut self, job: Work<'_>) -> WorkResult {
        let mut told = self.0.borrow_mut();
        told.worker
            .push(crate::manager::prompt::render(&job, &[], None));
        WorkResult::Succeeded {
            tree: self.1[(told.worker.len() - 1) % self.1.len()].clone(),
            served_model: None,
        }
    }
}

/// The prompts of the first `want` attempts, when the first `fails` checks fail.
fn retried(room: &mut Room, trees: &[&str], (fails, want): (usize, usize)) -> Test<Vec<String>> {
    let git = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
    let told = std::cell::RefCell::new(Told::default());
    let trees = trees
        .iter()
        .map(|body| with_files(&git, body, &[]))
        .collect();
    let offerings = [offered("one"), offered("two")];
    let (mut worker, mut judge, mut checker) =
        (Changing(&told, trees), ToldJudge(&told), Failing(fails));
    let mut engine = Engine::new(
        &mut room.db,
        "R1",
        &git,
        &offerings,
        crate::manager::ports::Ports {
            worker: &mut worker,
            checker: &mut checker,
            judge: &mut judge,
            clock: &room.clock,
        },
    );
    for _ in 0..12 {
        if told.borrow().worker.len() >= want {
            break;
        }
        engine.tick()?;
    }
    drop(engine);
    Ok(told.into_inner().worker)
}

#[test]
fn a_different_change_that_fails_the_same_way_is_not_called_the_same() -> Test {
    let script = Script::default();
    let mut room = Room::launched_with_an_answer(&script)?;
    let told = retried(&mut room, &["pass", "assert 1"], (2, 3))?;
    assert!(
        told[2].contains("acceptance criteria failed"),
        "{}",
        told[2]
    );
    assert!(!told[2].contains("_as_attempt\": "), "{}", told[2]);
    Ok(())
}

#[test]
fn a_test_cards_handoff_names_the_ids_its_builds_list_for_it() -> Test {
    let script = Script::default();
    let mut room = Room::launched_with_an_answer(&script)?;
    let changed = room.db.execute(
        "UPDATE cards SET spec = json_remove(spec, '$.acceptance')
         WHERE json_extract(spec, '$.kind') = 'test'",
        [],
    )?;
    assert!(changed > 0);
    let told = retried(&mut room, &["pass"], (1, 2))?;
    let handed = &told[1][at(&told[1], "from=handoff")..];
    assert!(
        handed.contains("tests/test_add_test.py::test_it"),
        "{}",
        told[1]
    );
    Ok(())
}

struct Summaries(Vec<String>);

impl crate::manager::ports::LiveJudge for Summaries {
    fn try_judge(
        &mut self,
        _: Review<'_>,
        check_summary: &str,
    ) -> std::result::Result<Verdict, crate::manager::ports::WorkerFailure> {
        self.0.push(check_summary.to_owned());
        Ok(Verdict::new(VerdictValue::Pass, None))
    }
}

/// What the judge reads of a passed check over the change to `tree`.
fn proved_summary(tree: impl Fn(&Canonical) -> String) -> Test<String> {
    let script = Script::default();
    let mut room = Room::launched_with_an_answer(&script)?;
    let git = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
    let told = std::cell::RefCell::new(Told {
        tree: tree(&git),
        ..Told::default()
    });
    let offerings = [offered("one"), offered("two")];
    let (mut worker, mut judge, mut checker) = (ToldWorker(&told), ToldJudge(&told), AllPass);
    let judging = |db: &Connection| {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM cards WHERE state = 'judging')",
            [],
            |row| row.get::<_, bool>(0),
        )
    };
    for _ in 0..12 {
        if judging(&room.db)? {
            break;
        }
        Engine::new(
            &mut room.db,
            "R1",
            &git,
            &offerings,
            crate::manager::ports::Ports {
                worker: &mut worker,
                checker: &mut checker,
                judge: &mut judge,
                clock: &room.clock,
            },
        )
        .tick()?;
    }
    assert!(judging(&room.db)?);
    // What a local check that passed leaves behind (no pytest in this test run).
    let rows = room.db.execute(
        "INSERT INTO check_results (repo_id, purpose, from_tree, tree, config_key, outcome,
             card_id, attempt_id, checked_at)
         SELECT c.repo_id, 'attempt', a.start_tree, a.result_tree, 'k', 'pass', c.id, a.id, 1.0
         FROM attempts a JOIN cards c ON c.id = a.card_id WHERE c.state = 'judging'",
        [],
    )?;
    assert_eq!(rows, 1);
    let card: String =
        room.db
            .query_row("SELECT id FROM cards WHERE state = 'judging'", [], |row| {
                row.get(0)
            })?;
    orch_store::write(&mut room.db, |tx| {
        orch_store::write::kv_set(
            tx,
            &format!("card:{card}:check_summary"),
            &json!("Checks passed."),
            1.0,
        )
    })?;
    let mut live = Summaries(Vec::new());
    let mut engine = Engine::new(
        &mut room.db,
        "R1",
        &git,
        &offerings,
        crate::manager::ports::Ports {
            worker: &mut worker,
            checker: &mut checker,
            judge: &mut judge,
            clock: &room.clock,
        },
    );
    engine.live_judge = Some(&mut live);
    for _ in 0..4 {
        engine.tick()?;
    }
    Ok(live.0.remove(0))
}

#[test]
fn the_judge_is_told_only_the_rules_the_checks_proved() -> Test {
    let summary = proved_summary(with_a_test_file)?;
    assert!(
        summary.starts_with("Checks passed.\n- Proved by the manager: "),
        "{summary}"
    );
    assert!(summary.contains("owns_paths scope"), "{summary}");
    assert!(summary.contains("no secrets in known formats"), "{summary}");
    // No local interpreter ran, so no criteria or full test may be claimed.
    assert!(
        !summary.contains("acceptance criteria") && !summary.contains("passing on the base"),
        "{summary}"
    );
    Ok(())
}

#[test]
fn the_judge_is_told_how_much_of_the_added_code_is_comments() -> Test {
    // The two lines of the test file are code too, and prose is not.
    let summary = proved_summary(|git| {
        with_files(
            git,
            "pass",
            &[
                ("a.py", "# set x\nx = 1\n\n# set y\ny = 2\n"),
                ("notes.md", "# a title\n"),
            ],
        )
    })?;
    assert!(
        summary
            .ends_with("\n- comment_density: 2 of the 6 code lines this change adds are comments"),
        "{summary}"
    );
    Ok(())
}

#[test]
fn a_binary_file_no_check_read_is_counted_beside_the_secret_rule() -> Test {
    let summary = proved_summary(|git| with_files(git, "pass", &[("seed.db", "\0key")]))?;
    assert!(
        summary.contains("no secrets in known formats in added text"),
        "{summary}"
    );
    assert!(summary.contains("binary files not scanned: 1"), "{summary}");
    Ok(())
}

// ------------------------------------------------- what the checks can show

fn designed(script: &Script, design: &str) -> Test<Room> {
    let room = Room::new(ApprovalMode::ReviewImportant)?;
    for answer in [NO_QUESTIONS, design] {
        script.say(answer);
    }
    run_until_settled(&room, script);
    Ok(room)
}

#[test]
fn a_design_tells_the_person_that_it_is_a_python_program() -> Test {
    let titles = |room: &Room| -> Vec<String> {
        let bp = room.goal().blueprint.unwrap();
        let sections = bp.summary.sections.into_iter();
        sections.map(|s| s.title.text).collect()
    };
    let silent = designed(&Script::default(), &design("Notes"))?;
    assert_eq!(titles(&silent), ["Use", "Python"]);
    let body = silent.goal().blueprint.unwrap().summary.sections[1]
        .body
        .text
        .clone();
    assert_eq!(body, "python -m pytest");

    // A mention of Python says nothing about what is being built.
    let other = designed(
        &Script::default(),
        &design("A Go version of the Python notes"),
    )?;
    assert_eq!(titles(&other), ["Use", "Python"]);
    Ok(())
}

/// §27.8 rule 11: only a cleanup's first milestone, which locks today's behaviour, wants tests
/// that pass on the base, and only its test and chore cards write any.
#[test]
fn the_tests_of_a_lock_milestone_must_pass_on_the_base_and_no_others() -> Test {
    use orch_contract::BasePolarity::{MustFail, MustPass};
    let mut room = designed(&Script::default(), &design("Notes"))?;
    let bp = room.goal().blueprint.unwrap();
    assert_ne!(bp.playbook, orch_contract::PlaybookKind::Gardening);
    let shown = BlueprintRef {
        goal_id: bp.goal_id,
        version: bp.version,
        hash: bp.hash,
    };
    let changed = crate::phase0::blueprint::set_playbook(
        &mut room.db,
        &room.goal,
        &shown,
        orch_contract::PlaybookKind::Gardening,
        bp.playbook_reason,
        room.clock.now(),
    )
    .map_err(|e| format!("{e:?}"))?;
    assert!(matches!(
        changed,
        crate::phase0::blueprint::UpdateBlueprintOutcome::Updated(_)
    ));
    // The planner has to know both ways: M3's end-to-end card is checked without the builds.
    let goal = room.goal();
    let bp = goal.blueprint.unwrap();
    let asked = prompt::cards(&goal.session, &room.paths.root, &bp, &Default::default());
    for said in [
        "must pass on the code as it is",
        "must still fail on that code",
    ] {
        assert!(asked.contains(said), "{said}");
    }
    let polarity = |room: &Room, kind: CardKind, milestone: &str| {
        let mut spec = CardSpec::new("a", kind, "A", "Do it");
        spec.milestone = Some(milestone.to_owned());
        let state = crate::model::CardState::Ready;
        let card = crate::model::Card::new("C00001", &room.goal, "R1", "L1", spec, state);
        on_base(&room.db, &card).unwrap()
    };
    // A design nobody confirmed decides nothing.
    assert_eq!(polarity(&room, CardKind::Test, "M1"), MustFail);
    room.confirm();
    assert_eq!(polarity(&room, CardKind::Test, "M1"), MustPass);
    assert_eq!(polarity(&room, CardKind::Chore, "M1"), MustPass);
    assert_eq!(polarity(&room, CardKind::Build, "M1"), MustFail);
    assert_eq!(polarity(&room, CardKind::Test, "M2"), MustFail);
    Ok(())
}

impl Room {
    /// Confirm the design over a folder of `languages` that holds `file`, and run screen 2.
    fn prepared_over(languages: &[&str], file: &str) -> Test<Self> {
        let script = Script::default();
        let mut room = designed(&script, &design("Notes"))?;
        room.speaks(languages)?;
        let source = room
            .db
            .query_row("SELECT source_path FROM repos", [], |r| {
                r.get::<_, String>(0)
            })?;
        let file = Path::new(&source).join(file);
        fs::create_dir_all(file.parent().ok_or("parent")?)?;
        fs::write(file, "x\n")?;
        room.confirm();
        run_until_settled(&room, &script);
        Ok(room)
    }
}

#[test]
fn a_repository_the_checks_cannot_read_is_refused_before_anything_is_made() -> Test {
    let room = Room::prepared_over(&["javascript"], "lib/index.js")?;
    assert_eq!(room.phase(), GoalPhase::PrepFailed);
    let session = room.goal().session;
    let why = session
        .prepare
        .and_then(|p| p.failed_detail)
        .ok_or("no reason")?;
    assert_eq!(why.key, MessageKey::PrepareDetailCheckFailed);
    assert_eq!(why.args["check_id"], Scalar::Str("test-runner".into()));
    let actions: Vec<_> = session
        .failure
        .ok_or("no menu")?
        .actions
        .into_iter()
        .filter_map(|a| a.action)
        .collect();
    assert_eq!(
        actions,
        [
            ActionKind::PrepareBackToBlueprint,
            ActionKind::PrepareCancel
        ]
    );
    assert_eq!(read::kv_get(&room.db, "repo:R1:full_test")?, None);

    // Another package's Python is not this repository's.
    let room = Room::prepared_over(&["javascript"], "node_modules/dep/build.py")?;
    assert_eq!(room.phase(), GoalPhase::PrepFailed);

    // The design has pytest, from before the folder was a Rust project.
    let room = Room::prepared_over(&["rust"], "Cargo.toml")?;
    assert_eq!(room.phase(), GoalPhase::PrepFailed);

    for (languages, file) in [
        (&["javascript"][..], "lib/tool.py"),
        // A helper script does not make another language's project.
        (&["shell"], "run.sh"),
        (&["python", "go"], "main.go"),
    ] {
        let room = Room::prepared_over(languages, file)?;
        assert_ne!(room.phase(), GoalPhase::PrepFailed, "{languages:?} {file}");
    }
    Ok(())
}

/// A design in Rust: `design` with the runner of the choice.
fn rust_design() -> String {
    let mut bp: serde_json::Value = serde_json::from_str(&design("Notes")).unwrap();
    bp["runner"] = json!("cargo");
    bp["milestones"][0]["proofs"][0]["argv"] = json!(["cargo", "run", "--quiet"]);
    bp.to_string()
}

#[test]
fn a_new_project_can_be_rust_and_starts_with_a_program_that_compiles() -> Test {
    let script = Script::default();
    let mut room = designed(&script, &rust_design())?;
    let asked = &script.asked()[1];
    assert!(asked.contains("\"pytest\" (Python with pytest)"), "{asked}");
    assert!(
        asked.contains("\"cargo\" (Rust with cargo test)"),
        "{asked}"
    );
    let bp = room.goal().blueprint.ok_or("no design")?;
    let last = bp.summary.sections.last().ok_or("no section")?;
    assert_eq!(
        (last.title.text.as_str(), last.body.text.as_str()),
        ("Rust", "cargo test --workspace")
    );
    let proof = bp.contracts.verification.proofs[0].command.as_ref();
    assert_eq!(proof.ok_or("no command")?.env, []);

    room.confirm();
    run_until_settled(&room, &script);
    assert_eq!(
        room.phase(),
        GoalPhase::Planning,
        "{:?}",
        room.goal().session.prepare
    );
    let full = read::kv_get(&room.db, "repo:R1:full_test")?.ok_or("no test command")?;
    assert_eq!(full["runner"], "cargo");
    assert_eq!(full["argv"], json!(["cargo", "test", "--workspace"]));
    let git = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
    let tree = git.ls_tree(&main_tree(&git).ok_or("no main")?)?;
    for file in ["Cargo.toml", "Cargo.lock", "src/main.rs"] {
        assert!(tree.contains_key(std::ffi::OsStr::new(file)), "{file}");
    }
    Ok(())
}

/// The person's edit of a design is about its words, paths, commands, packages and services. The
/// language goes with the checks and stays.
#[test]
fn an_edit_keeps_the_language_the_packages_and_the_services_of_a_design() -> Test {
    let mut drawn: serde_json::Value = serde_json::from_str(&rust_design())?;
    drawn["packages"] = json!([{"name": "serde", "versions": null}]);
    drawn["outside"] = json!([{
        "name": "Weather", "variable": "WEATHER_URL", "answers": "tests/answers/weather",
    }]);
    drawn["milestones"][0]["proofs"][0]["http"] =
        json!([{"path": "/notes", "status": 200, "contains": "milk"}]);
    let script = Script::default();
    let mut room = designed(&script, &drawn.to_string())?;
    let before = room.goal().blueprint.ok_or("no design")?;
    let (version, toml, markdown) = room.exported(None)?;
    let done = room.replaced(version, &toml, &markdown);
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    let same = room.goal().blueprint.ok_or("no design")?;
    assert_eq!(Stack::designed(&same), Stack::Cargo);
    assert_eq!(same.contracts.environment, before.contracts.environment);
    assert_eq!(same.contracts.verification, before.contracts.verification);

    let done = room.replaced(same.version, &toml.replace("serde", "anyhow"), &markdown);
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    let changed = room.goal().blueprint.ok_or("no design")?;
    let packages = &changed.contracts.environment.packages;
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0].name, "anyhow");
    let origin = changed.field_origins.get("contracts.environment.packages");
    assert_eq!(origin, Some(&orch_contract::FieldOrigin::Human));
    Ok(())
}

/// Its test runner is a package like any other, so the preparation installs it.
#[test]
fn a_new_project_can_be_javascript_and_gets_its_test_runner() -> Test {
    let Some(python) = crate::manager::local::test_python::python() else {
        return Ok(());
    };
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    room.python = python.to_path_buf();
    let bin = tempfile::tempdir()?;
    let npm = crate::manager::envcache::tests::NPM;
    let npm = npm.replace("$HOME_OF_TEST", bin.path().to_str().ok_or("path")?);
    install(&bin.path().join("npm"), &npm);
    install(&bin.path().join("node"), "#!/bin/sh\necho v24.0.0\n");
    let mut answer: serde_json::Value = serde_json::from_str(&design("Notes"))?;
    answer["runner"] = json!("vitest");
    answer["milestones"][0]["proofs"][0]["argv"] = json!(["node", "src/cli.js"]);
    let script = Script::new(&[NO_QUESTIONS, &answer.to_string()]);
    let run = |room: &Room| {
        let mut measure = || None;
        let tools = Tools::new(bin.path().into());
        settle(&mut open(room, &mut measure, &script).with_tools(tools));
    };
    run(&room);
    let asked = &script.asked()[1];
    assert!(asked.contains("\"vitest\" (JavaScript"), "{asked}");
    room.confirm();
    run(&room);

    let prepared = room.goal().session.prepare.ok_or("no progress")?;
    let ready = (PrepareStep::Environment, StepStatus::Ok);
    assert!(prepared.steps.contains(&ready), "{prepared:?}");
    let log = fs::read_to_string(bin.path().join("npm.log"))?;
    let lines: Vec<_> = log.lines().collect();
    assert_eq!(
        lines,
        [
            "run install --package-lock-only --no-audit --no-fund --save-dev vitest",
            "run ci --no-audit --no-fund",
        ]
    );
    // The step after it runs the node of this machine.
    if Tools::from_env().find("node").is_some() {
        assert_eq!(room.phase(), GoalPhase::Planning, "{prepared:?}");
        let git = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
        let tree = git.ls_tree(&main_tree(&git).ok_or("no main")?)?;
        for (file, text) in [
            ("package.json", "{\"install\":\"vitest\"}\n"),
            ("package-lock.json", "{\"packages\":{\"changed\":{}}}\n"),
        ] {
            let entry = &tree[std::ffi::OsStr::new(file)];
            assert_eq!(git.blob_text(&entry.oid, 4096)?.text, text);
        }
    }
    Ok(())
}

#[test]
fn a_design_names_a_runner_of_the_choices_and_its_cards_run_with_it() -> Test {
    let base = |stacks| drafted(stacks, Datasets::default());
    let refused = draft::blueprint(&rust_design(), &base(vec![Stack::Pytest]));
    assert!(refused.is_err());
    let both = base(vec![Stack::Pytest, Stack::Cargo]);
    let bp = draft::blueprint(&rust_design(), &both).map_err(|e| e.0)?;
    assert_eq!(validate_blueprint(&bp), []);
    assert_eq!(Stack::designed(&bp), Stack::Cargo);

    let answer = cards().replace("tests/test_add_test.py", "tests/add_test.rs");
    let specs = draft::cards(&answer, Stack::Cargo, &[])
        .map_err(|e| e.0)?
        .map_err(|e| format!("{e:?}"))?;
    let criterion = &specs[1].done_criteria[0];
    assert_eq!(criterion.runner, "cargo");
    assert_eq!(
        criterion.argv,
        ["cargo", "test", "--workspace", "--test", "add_test"]
    );
    Ok(())
}

#[test]
fn a_design_can_show_a_server_and_name_the_services_it_calls() -> Test {
    let base = drafted(vec![Stack::Pytest], Datasets::default());
    let served = |http: serde_json::Value, outside: serde_json::Value| {
        let mut answer: serde_json::Value = serde_json::from_str(&design("Notes")).unwrap();
        answer["milestones"][0]["proofs"][0]["http"] = http;
        answer["outside"] = outside;
        draft::blueprint(&answer.to_string(), &base).map_err(|e| e.0)
    };
    let asked = json!([{"path": "/notes", "status": 200, "contains": "milk"}]);
    let weather = json!([{
        "name": "Weather", "variable": "WEATHER_URL", "answers": "tests/answers/weather/",
    }]);
    let bp = served(asked, weather)?;
    assert_eq!(validate_blueprint(&bp), []);
    let proof = &bp.contracts.verification.proofs[0];
    assert_eq!(proof.proof_id, "m1-http-1");
    assert_eq!(proof.kind, orch_contract::ProofKind::HttpCheck);
    assert_eq!(proof.route.as_deref(), Some("/notes"));
    assert_eq!(proof.expect.http[0].body_contains.as_deref(), Some("milk"));
    assert_eq!((proof.expect.exit_code, &proof.stdin), (None, &None));
    let mocks = &bp.contracts.environment.external_api_mocks;
    assert_eq!(mocks[0].base_url_env, "WEATHER_URL");
    assert_eq!(mocks[0].fixture_dir, "tests/answers/weather");

    // Neither a request to another host nor a variable that is no address is taken.
    for (http, outside) in [
        (
            json!([{"path": "//example.com/", "status": 200, "contains": null}]),
            json!([]),
        ),
        (
            json!([{"path": "/", "status": 20, "contains": null}]),
            json!([]),
        ),
        (
            json!(null),
            json!([{"name": "x", "variable": "PATH", "answers": "tests"}]),
        ),
        (
            json!(null),
            json!([{"name": "x", "variable": "X_URL", "answers": "../x"}]),
        ),
    ] {
        assert!(
            served(http.clone(), outside.clone()).is_err(),
            "{http} {outside}"
        );
    }
    // Nor is an address a package of the registry.
    let mut answer: serde_json::Value = serde_json::from_str(&design("Notes"))?;
    answer["packages"] = json!([{"name": "a @ https://example.com/a.whl", "versions": null}]);
    assert!(draft::blueprint(&answer.to_string(), &base).is_err());
    // A command that ends by itself stays what it was.
    let plain = served(json!(null), json!([]))?;
    let proof = &plain.contracts.verification.proofs[0];
    assert_eq!(proof.kind, orch_contract::ProofKind::CliTranscript);
    Ok(())
}

// ------------------------------------------------- what waits for the checks of an undo

#[test]
fn the_first_commit_of_a_goal_waits_for_the_checks_of_an_undo() -> Test {
    let script = Script::default();
    let mut room = designed(&script, &design("Notes"))?;
    room.confirm();
    let git = Arc::new(crate::manager::runtime::registered(
        &room.paths,
        &room.db,
        "R1",
    )?);
    let guard = FolderGuard::default();
    let mut planning = Planning::default();
    planning.connect(Box::new(script.clone()));
    for undoing in [true, false] {
        // The preparation runs on a thread of its own once it has started.
        for turn in 0..2_000 {
            let cx = Context {
                git: &git,
                paths: &room.paths,
                repo: "R1",
                python: &room.python,
                tools: &crate::stacks::Tools::from_env(),
                guard: &guard,
                clock: &room.clock,
                watched: false,
                undoing,
                facts: None,
            };
            planning.advance(&mut room.db, &cx)?;
            planning.collect(&mut room.db, &cx)?;
            if turn > 2 && !planning.busy() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(main_tree(&git).is_none(), undoing);
        assert_eq!(room.phase() == GoalPhase::Preparing, undoing);
    }
    Ok(())
}
