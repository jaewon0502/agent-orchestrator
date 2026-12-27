//! `goal_followup`, `proof_open` and `todo_dismiss` (DESIGN.md §27.5), and the run mode that
//! `recovery_resume` and `exit_choice` need, through [`Board::answer`].

use std::fs;
use std::path::{Path, PathBuf};

use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionResponse, ActionResult, ActionStatus,
    ApprovalMode, DisplayText, Expect, GoalPhase, MessageKey, MessageRef, Milestone, PlaybookKind,
    ProofArtifact, ProofBundle, ProofKind, RunMode, Scalar, Snapshot, TargetRef, TextOrigin,
    TodoKind, ids::Kind,
};
use orch_engine::human::handler::Board;
use orch_engine::human::wire::WireError;
use orch_engine::manager::codec::spec_to_value;
use orch_engine::model::{CardKind, CardSpec};
use orch_engine::phase0::folder::FolderGuard;
use orch_engine::phase0::proof::store_bundle;
use orch_engine::uxview::{self, EngineFacts, TodoVersions};
use orch_store::{Connection, read, work};
use serde_json::json;

const NOW: f64 = 1_765_400_000.0;

struct Db {
    dir: tempfile::TempDir,
    conn: Connection,
    board: Board,
    facts: EngineFacts,
}

impl Db {
    /// Repository R1 with one goal G1 in `phase`.
    fn new(phase: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        let source = dir.path().join("source");
        fs::create_dir(&source).unwrap();
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', ?1, '/can', 'main', ?2)",
                (source.to_str().unwrap(), NOW - 100.0),
            )?;
            orch_store::v4::insert_goal_v4(
                tx,
                "G1",
                "R1",
                "first goal",
                if phase == "running" { "active" } else { "done" },
                phase,
                None,
                &[],
                &orch_store::v4::GoalV4Update::default(),
                NOW - 90.0,
            )
        })
        .unwrap();
        let state = dir.path().join("state");
        fs::create_dir(&state).unwrap();
        let board = Board::new().with_state_root(state);
        Self {
            dir,
            conn,
            board,
            facts: EngineFacts::new("run-1", NOW),
        }
    }

    fn act(&mut self, id: &str, params: ActionParams, version: Option<i64>) -> ActionResponse {
        self.act_on(id, params, version, None)
    }

    fn act_on(
        &mut self,
        id: &str,
        params: ActionParams,
        version: Option<i64>,
        target: Option<TargetRef>,
    ) -> ActionResponse {
        self.try_act_on(id, params, version, target).unwrap()
    }

    fn try_act_on(
        &mut self,
        id: &str,
        params: ActionParams,
        version: Option<i64>,
        target: Option<TargetRef>,
    ) -> Result<ActionResponse, WireError> {
        let req = ActionRequest {
            request_id: id.into(),
            action: params.action(),
            item_id: None,
            target,
            params,
            expect: Expect {
                snapshot_seq: None,
                item_version: version,
                blueprint: None,
                merge_id: None,
            },
        };
        self.board.answer(&mut self.conn, &self.facts, &req, 0, NOW)
    }

    fn snapshot(&self) -> Snapshot {
        uxview::snapshot(&self.conn, &self.facts, NOW, &mut TodoVersions::new()).unwrap()
    }
}

fn code(r: &ActionResponse) -> &str {
    r.error.as_ref().map_or("", |e| e.code.as_str())
}

fn followup(goal: &str) -> ActionParams {
    ActionParams::GoalFollowup {
        goal_id: goal.into(),
    }
}

fn start(text: &str) -> ActionParams {
    start_in(text, "here")
}

fn start_in(text: &str, folder_choice: &str) -> ActionParams {
    ActionParams::Phase0Start {
        text: text.into(),
        attachments: Vec::new(),
        folder_choice: folder_choice.into(),
        approval_mode: None,
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn goal_of(r: &ActionResponse) -> String {
    match &r.result {
        Some(ActionResult::Goal { goal_id }) => goal_id.clone(),
        other => panic!("no goal: {other:?}"),
    }
}

#[test]
fn a_followup_opens_one_draft_that_the_next_start_fills() {
    let mut db = Db::new("landed");
    let first = db.act("f-1", followup("G1"), None);
    assert_eq!(first.status, ActionStatus::Done, "{first:?}");
    let draft = goal_of(&first);
    assert_ne!(draft, "G1");
    let snap = db.snapshot();
    let goal = snap.goals.iter().find(|g| g.goal_id == draft).unwrap();
    assert_eq!(
        (goal.phase, goal.title.text.as_str()),
        (GoalPhase::Intake, "")
    );
    assert_eq!(snap.phase0.len(), 1);
    // A second press opens the same draft, not another goal.
    assert_eq!(goal_of(&db.act("f-2", followup("G1"), None)), draft);

    let started = db.act("s-1", start("add a login page"), None);
    assert_eq!(goal_of(&started), draft);
    let snap = db.snapshot();
    assert_eq!(snap.goals.len(), 2);
    assert_eq!(snap.phase0[0].input_text.text, "add a login page");
    // The draft is filled: another start is a goal of its own.
    assert_ne!(goal_of(&db.act("s-2", start("another"), None)), draft);
}

/// A draft starts in the applied default, so that is what the screen shows for it.
#[test]
fn a_draft_shows_the_approval_mode_it_would_start_in() {
    let mut db = Db::new("landed");
    db.facts.modes.approval_default = ApprovalMode::Auto;

    let draft = goal_of(&db.act("f-1", followup("G1"), None));

    let snap = db.snapshot();
    let goal = snap.goals.iter().find(|g| g.goal_id == draft).unwrap();
    assert_eq!(goal.approval_mode, ApprovalMode::Auto);
    assert_eq!(snap.phase0[0].approval_mode, ApprovalMode::Auto);
}

#[test]
fn a_followup_needs_a_finished_goal() {
    let mut db = Db::new("running");
    assert_eq!(
        db.act("f-1", followup("G1"), None).status,
        ActionStatus::Stale
    );
    assert_eq!(code(&db.act("f-2", followup("G9"), None)), "not_found");
    assert_eq!(code(&db.act("f-3", followup("x"), None)), "bad_request");
    assert_eq!(db.snapshot().goals.len(), 1);
}

fn plain(key: MessageKey) -> MessageRef {
    MessageRef {
        key,
        args: Default::default(),
        text_args: Default::default(),
    }
}

fn artifact(kind: ProofKind, file: &str) -> ProofArtifact {
    ProofArtifact {
        artifact_id: format!("tmp-{file}"),
        proof_id: None,
        kind,
        title: plain(MessageKey::ViewProof),
        path: None,
        status: "pass".into(),
        required: true,
        flaky: false,
        sha: "abc".into(),
        how: plain(MessageKey::ViewProof),
        command: None,
        file: Some(file.into()),
        excerpt: (kind == ProofKind::CliTranscript)
            .then(|| DisplayText::new("out", TextOrigin::Worker)),
        metric: None,
    }
}

fn stored(db: &mut Db, artifacts: Vec<ProofArtifact>) -> Vec<String> {
    store_bundle(
        &mut db.conn,
        &ProofBundle {
            bundle_id: "b1".into(),
            goal_id: "G1".into(),
            milestone: Milestone::M1,
            card_id: None,
            sha: "abc".into(),
            playbook: PlaybookKind::Feature,
            artifacts,
            unexercised_transitions: Vec::new(),
            created_at: NOW,
        },
    )
    .unwrap()
}

#[test]
fn proof_open_names_only_a_picture_inside_the_goals_proofs() {
    let mut db = Db::new("running");
    let state = db.dir.path().join("state");
    let proofs = state.join("proofs/G1");
    fs::create_dir_all(&proofs).unwrap();
    for name in ["map.png", "page.svg", "run.txt"] {
        fs::write(proofs.join(name), "x").unwrap();
    }
    let outside: PathBuf = db.dir.path().join("secret.png");
    fs::write(&outside, "x").unwrap();
    std::os::unix::fs::symlink(&outside, proofs.join("link.png")).unwrap();
    let ids = stored(
        &mut db,
        vec![
            artifact(ProofKind::Screenshot, "proofs/G1/map.png"),
            artifact(ProofKind::Screenshot, "proofs/G1/page.svg"),
            artifact(ProofKind::CliTranscript, "proofs/G1/run.txt"),
            artifact(ProofKind::Screenshot, "proofs/G1/link.png"),
            artifact(ProofKind::Screenshot, "proofs/G1/gone.png"),
        ],
    );
    let open = |db: &mut Db, id: &str| {
        db.act(
            &format!("o-{id}"),
            ActionParams::ProofOpen {
                artifact_id: id.into(),
            },
            None,
        )
    };
    let shown = open(&mut db, &ids[0]);
    assert_eq!(shown.status, ActionStatus::Done);
    let Some(ActionResult::ProofFilePath { path }) = &shown.result else {
        panic!("no path: {shown:?}");
    };
    assert_eq!(Path::new(path), proofs.join("map.png"));
    for (id, want) in [
        (ids[1].as_str(), "bad_request"),
        (ids[2].as_str(), "bad_request"),
        (ids[3].as_str(), "not_found"),
        (ids[4].as_str(), "not_found"),
        ("pa-999", "not_found"),
        ("../x", "bad_request"),
    ] {
        let r = open(&mut db, id);
        assert_eq!((code(&r), r.result.is_none()), (want, true), "{id}");
    }
}

fn dismiss(item: &str) -> ActionParams {
    ActionParams::TodoDismiss {
        item_id: item.into(),
    }
}

#[test]
fn a_dismissed_fyi_row_shows_again_only_once_it_changes() {
    let mut db = Db::new("briefing");
    let row = "landing_pending:G1";
    db.board.publish(&db.conn, &db.facts, NOW).unwrap();
    let mut versions = TodoVersions::new();
    let mut shows = |db: &Db| {
        uxview::snapshot(&db.conn, &db.facts, NOW, &mut versions)
            .unwrap()
            .todo
            .fyi
            .iter()
            .find(|i| i.item_id == row)
            .map(|i| i.version)
    };
    assert_eq!(shows(&db), Some(1));
    assert_eq!(
        db.act("d-0", dismiss(row), Some(7)).status,
        ActionStatus::Stale
    );
    assert_eq!(shows(&db), Some(1));
    assert_eq!(
        db.act("d-1", dismiss(row), Some(1)).status,
        ActionStatus::Done
    );
    assert_eq!(shows(&db), None);
    // Hidden from the feed too, so it cannot be dismissed twice.
    assert_eq!(code(&db.act("d-2", dismiss(row), None)), "not_found");
    db.conn
        .execute("UPDATE goals SET updated_at = updated_at + 1", [])
        .unwrap();
    assert_eq!(shows(&db), Some(2));
}

#[test]
fn a_row_to_decide_cannot_be_dismissed() {
    let mut db = Db::new("running");
    let paused = db.act(
        "p-1",
        ActionParams::Pause {
            scope: "all".into(),
            target: None,
        },
        None,
    );
    assert_eq!(paused.status, ActionStatus::Done);
    assert_eq!(
        code(&db.act("d-1", dismiss("resume_pause:all"), None)),
        "bad_request"
    );
    assert_eq!(db.snapshot().todo.decide_now.len(), 1);
}

#[test]
fn exit_choice_follows_the_run_mode_of_the_facts_without_a_policy() {
    let mut db = Db::new("running");
    let pause = || ActionParams::ExitChoice {
        choice: "pause".into(),
    };
    db.facts.modes.run_mode = RunMode::Unattended;
    assert_eq!(code(&db.act("e-1", pause(), None)), "bad_request");
    db.facts.modes.run_mode = RunMode::Foreground;
    assert_eq!(db.act("e-2", pause(), None).status, ActionStatus::Done);
}

#[test]
fn a_plain_folder_starts_only_after_the_chosen_step_was_done() {
    // `git_init`: the folder's files are the first commit of its new `main`.
    let mut db = Db::new("done");
    let source = db.dir.path().join("source");
    fs::write(source.join("notes.txt"), "keep\n").unwrap();
    for (id, text, choice) in [("p-1", "add search", "here"), ("p-2", "  ", "git_init")] {
        let r = db.act(id, start_in(text, choice), None);
        assert_ne!(r.status, ActionStatus::Done, "{choice}");
        assert!(!source.join(".git").exists());
    }
    let r = db.act("p-3", start_in("add search", "git_init"), None);
    assert_eq!(r.status, ActionStatus::Done, "{r:?}");
    assert_eq!(git(&source, &["ls-files"]), "notes.txt");
    assert_eq!(git(&source, &["rev-list", "--count", "main"]), "1");
    assert_eq!(git(&source, &["status", "--porcelain"]), "");

    // `subdir`: a new empty folder is the project, and the files around it stay as they are.
    let mut db = Db::new("done");
    let source = db.dir.path().join("source");
    fs::write(source.join("notes.txt"), "keep\n").unwrap();
    fs::create_dir(source.join("orch-project")).unwrap();
    let r = db.act("p-4", start_in("add search", "subdir"), None);
    assert_eq!(r.status, ActionStatus::Done, "{r:?}");
    let made = source.join("orch-project-2");
    assert!(made.is_dir() && !source.join(".git").exists());
    let repo = orch_store::work::get_repo(&db.conn, "R1").unwrap().unwrap();
    assert_eq!(Path::new(&repo.source_path), made);
    let from = orch_store::read::kv_get(&db.conn, "repo:R1:started_from").unwrap();
    assert_eq!(from, Some(serde_json::json!(source.to_str().unwrap())));
    let snap = db.snapshot();
    assert_eq!(snap.phase0[0].folder.kind, orch_contract::FolderKind::Empty);
}

#[test]
fn a_start_without_a_target_is_for_the_repository_the_manager_serves() {
    let mut db = Db::new("done");
    let other = db.dir.path().join("other");
    fs::create_dir(&other).unwrap();
    orch_store::write(&mut db.conn, |tx| {
        tx.execute(
            "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
             VALUES ('R2', ?1, '/can2', 'main', ?2)",
            (other.to_str().unwrap(), NOW - 50.0),
        )?;
        Ok(())
    })
    .unwrap();
    db.board = Board::new()
        .with_state_root(db.dir.path().join("state"))
        .with_repo("R2");
    let goal = goal_of(&db.act("r-1", start("add search"), None));
    let row = orch_store::read::get_goal(&db.conn, &goal)
        .unwrap()
        .unwrap();
    assert_eq!(row.repo_id, "R2");
    let elsewhere = TargetRef::new(Kind::Repo, "R1").unwrap();
    let reply = db.act_on("r-2", start("add search"), None, Some(elsewhere));
    assert_eq!(reply.status, ActionStatus::Rejected);
}

/// DESIGN.md §27.1: a text on the wire has at most 2,000 characters. Whole, the texts of a few
/// long goals did not fit into one message, and no screen got a snapshot any more.
#[test]
fn long_goals_do_not_keep_the_snapshot_from_the_screens() {
    let mut db = Db::new("done");
    let long = "가나다라 ".repeat(4_600);
    for n in 0..5 {
        let r = db.act(&format!("l-{n}"), start(&format!("goal {n}\n{long}")), None);
        assert_eq!(r.status, ActionStatus::Done, "{r:?}");
    }
    let snap = db.snapshot();
    assert_eq!(snap.phase0.len(), 5);
    for s in &snap.phase0 {
        assert_eq!(s.input_text.text.chars().count(), 2_000);
        assert!(s.input_text.truncated && s.input_text.text.starts_with("goal "));
        let row = orch_store::read::get_goal(&db.conn, &s.goal_id).unwrap();
        assert!(row.unwrap().prompt.contains(long.trim()), "kept whole");
    }
    assert!(snap.goals.iter().all(|g| g.title.text.len() > 5));
}

/// The person deleted the folder of an earlier project, and starts another one the same way.
#[test]
fn a_new_folder_never_takes_the_place_of_an_earlier_projects_folder() {
    let mut db = Db::new("done");
    let source = db.dir.path().join("source");
    fs::write(source.join("notes.txt"), "keep\n").unwrap();
    let gone = source.join("orch-project");
    db.conn
        .execute(
            "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
             VALUES ('R9', ?1, '/tmp/R9.git', 'main', 9e9)",
            [gone.to_str().unwrap()],
        )
        .unwrap();
    let r = db.act("n-1", start_in("add search", "subdir"), None);
    assert_eq!(r.status, ActionStatus::Done, "{r:?}");
    let repo = orch_store::work::get_repo(&db.conn, "R1").unwrap().unwrap();
    assert_eq!(
        Path::new(&repo.source_path),
        source.join("orch-project-2").as_path()
    );
    assert!(!gone.exists(), "no empty folder stays behind");
}

/// The canonical `main` came from the folder, also when it is gone (§7.1).
#[test]
fn a_project_whose_main_is_gone_does_not_move_into_a_new_folder() {
    let mut db = Db::new("done");
    let source = db.dir.path().join("source");
    fs::write(source.join("notes.txt"), "keep\n").unwrap();
    let took = serde_json::json!({"commits": ["a".repeat(40)], "at": 1.0});
    orch_store::write(&mut db.conn, |tx| {
        orch_store::write::kv_set(tx, "repo:R1:known_main", &took, 1.0)
    })
    .unwrap();
    let r = db.act("g-1", start_in("add search", "subdir"), None);
    assert_ne!(r.status, ActionStatus::Done, "{r:?}");
    assert!(!source.join("orch-project").exists());
}

/// The folder was registered before it had a repository. The goal starts from the branch that
/// the screen shows, not from a `main` that never was there.
#[test]
fn a_start_takes_the_branch_the_folder_has_now() {
    let mut db = Db::new("done");
    let source = db.dir.path().join("source");
    git(&source, &["init", "-q", "-b", "trunk"]);
    let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    let commit = ["commit", "-q", "--allow-empty", "-m", "x"];
    git(&source, &[&who[..], &commit].concat());
    let r = db.act("b-1", start("add search"), None);
    assert_eq!(r.status, ActionStatus::Done, "{r:?}");
    let repo = orch_store::work::get_repo(&db.conn, "R1").unwrap().unwrap();
    assert_eq!(repo.default_branch, "trunk");
    let folder = &db.snapshot().phase0[0].folder;
    assert_eq!(folder.default_branch.as_deref(), Some("trunk"));
    // The next goal is started from another branch. The first one is still planned from trunk.
    git(&source, &["checkout", "-q", "-b", "side"]);
    let r = db.act("b-2", start("add tags"), None);
    assert_eq!(r.status, ActionStatus::Done, "{r:?}");
    let repo = orch_store::work::get_repo(&db.conn, "R1").unwrap().unwrap();
    assert_eq!(repo.default_branch, "trunk");
}

#[test]
fn git_init_leaves_out_what_the_persons_global_excludes_file_lists() {
    // The person's own ignore rules: `core.excludesFile` in ~/.gitconfig and the default
    // ~/.config/git/ignore both list `.env`. `git add -A` by the person would leave it out.
    let mut db = Db::new("done");
    let home = db.dir.path().join("home");
    fs::create_dir_all(home.join(".config/git")).unwrap();
    fs::write(home.join(".config/git/ignore"), ".env\n").unwrap();
    let global = home.join(".gitignore_global");
    fs::write(&global, ".env\n").unwrap();
    let gitconfig = format!("[core]\n\texcludesFile = {}\n", global.display());
    fs::write(home.join(".gitconfig"), gitconfig).unwrap();
    let state = db.dir.path().join("state");
    let guard = FolderGuard::new(state.clone(), db.dir.path().join("config"), Some(home));
    db.board = Board::new().with_folder_guard(guard).with_state_root(state);
    let source = db.dir.path().join("source");
    fs::write(source.join("app.py"), "print()\n").unwrap();
    fs::write(source.join(".env"), "API_KEY=secret\n").unwrap();
    let r = db.act("g-1", start_in("add search", "git_init"), None);
    assert_eq!(r.status, ActionStatus::Done, "{r:?}");
    assert_eq!(git(&source, &["ls-files"]), "app.py");
}

/// Most people have no such file, and a folder that was never in git has no `.gitignore`.
#[test]
fn git_init_leaves_out_the_files_that_hold_secrets_by_their_name() {
    let mut db = Db::new("done");
    let home = db.dir.path().join("home");
    fs::create_dir(&home).unwrap();
    let state = db.dir.path().join("state");
    let guard = FolderGuard::new(state.clone(), db.dir.path().join("config"), Some(home));
    db.board = Board::new().with_folder_guard(guard).with_state_root(state);
    let source = db.dir.path().join("source");
    fs::create_dir_all(source.join("keys")).unwrap();
    let secrets = [
        ".env",
        ".env.local",
        ".envrc",
        ".git-credentials",
        ".npmrc",
        ".pypirc",
        "credentials.json",
        "keys/id_dsa",
        "keys/id_rsa",
        "keys/my [1]*.pem",
        "server.key",
    ];
    for name in secrets.into_iter().chain([".env.example", "app.py"]) {
        fs::write(source.join(name), "API_KEY=\n").unwrap();
    }
    let r = db.act("s-1", start_in("add search", "git_init"), None);
    assert_eq!(r.status, ActionStatus::Done, "{r:?}");
    assert_eq!(git(&source, &["ls-files"]), ".env.example\napp.py");
    // They stay where they are, and the folder counts as clean.
    assert_eq!(git(&source, &["status", "--porcelain"]), "");
    assert!(secrets.iter().all(|name| source.join(name).exists()));
    let noted = format!("goal:{}:left_out", goal_of(&r));
    let noted = orch_store::read::kv_get(&db.conn, &noted).unwrap();
    assert_eq!(noted, Some(serde_json::json!(secrets)));
}

const CARD: &str = "C00001";

/// Goal G1 with one held card, whose worker submitted the `worker` branch. Gives the shared
/// repository.
fn held_card(db: &mut Db) -> PathBuf {
    let source = db.dir.path().join("source");
    let shared = db.dir.path().join("can.git");
    let write = |path: &str, text: &str| {
        let path = source.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    let commit = || {
        git(&source, &["add", "-A", "-f"]);
        let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        git(&source, &[&who[..], &["commit", "-q", "-m", "x"]].concat());
    };
    git(&source, &["init", "-q", "-b", "main"]);
    write("app.txt", "start\n");
    write(".envrc", "start\n");
    write(".vscode/tasks.json", "{}\n");
    commit();
    git(&source, &["checkout", "-q", "-b", "worker"]);
    write("app.txt", "worker\n");
    write("notes.txt", "worker\n");
    write(".vscode/tasks.json", "{\"planted\": 1}\n");
    write("AGENTS.md", "planted\n");
    fs::remove_file(source.join(".envrc")).unwrap();
    std::os::unix::fs::symlink("/etc", source.join("docs")).unwrap();
    commit();
    let to = shared.to_str().unwrap();
    git(db.dir.path(), &["clone", "-q", "--bare", "source", to]);

    let mut spec = CardSpec::new("fix", CardKind::Chore, "Fix", "Fix it");
    spec.owns_paths = vec!["*.txt".into()];
    orch_store::write(&mut db.conn, |tx| {
        tx.execute("UPDATE repos SET canonical_path = ?1", [to])?;
        work::insert_lineage(tx, "L1", "R1", &spec.owns_paths, &[], NOW - 80.0)?;
        work::insert_cards(
            tx,
            &[work::NewCard {
                id: CARD,
                goal_id: "G1",
                repo_id: "R1",
                lineage_id: "L1",
                slug: "fix",
                kind: "chore",
                spec: &spec_to_value(&spec),
                depends_on: &[],
                state: "held",
                acceptance_ref: None,
                acceptance_hashes: &[],
                hold_reason: Some("three strikes"),
                hold_kind: Some("strikes"),
                created_at: None,
            }],
            NOW - 80.0,
        )
    })
    .unwrap();
    worker_attempt(db, &shared, NOW - 60.0);
    shared
}

/// An ended attempt that submitted the `worker` branch, by one of the models.
fn worker_attempt(db: &mut Db, shared: &Path, at: f64) {
    let rev = |name: &str| git(shared, &["rev-parse", name]);
    let (base, start, tree) = (rev("main"), rev("main^{tree}"), rev("worker^{tree}"));
    orch_store::write(&mut db.conn, |tx| {
        let id = work::issue_id(tx, orch_store::write::IdKind::Attempt)?;
        work::insert_attempt(
            tx,
            &work::NewAttempt {
                id: &id,
                card_id: CARD,
                lineage_id: "L1",
                role: "chore",
                offering_id: "fake",
                host_id: "local",
                base_sha: &base,
                start_tree: &start,
                started_at: at,
                pgid: None,
            },
        )?;
        tx.execute(
            "UPDATE attempts SET ended_at = ?1, outcome = 'succeeded', result_tree = ?2 \
             WHERE id = ?3",
            (at + 1.0, &tree, &id),
        )?;
        orch_store::write::kv_set(
            tx,
            &format!("attempt:{id}:builder"),
            &json!({"model_vendor": "one", "model": "amber"}),
            at,
        )
    })
    .unwrap();
}

fn hold_again(db: &Db) {
    let held = "UPDATE cards SET state = 'held', hold_kind = 'strikes' WHERE id = ?1";
    db.conn.execute(held, [CARD]).unwrap();
}

fn open_folder(db: &mut Db, id: &str) -> PathBuf {
    let ActionResult::WorkspacePath { path, .. } = opened(db, id) else {
        unreachable!()
    };
    path.into()
}

/// All that the answer to "open the folder" says.
fn opened(db: &mut Db, id: &str) -> ActionResult {
    let open = ActionParams::HoldOpenWorkspace {
        card_id: CARD.into(),
    };
    let r = db.act(id, open, None);
    match r.result {
        Some(result @ ActionResult::WorkspacePath { .. }) => result,
        _ => panic!("no folder: {r:?}"),
    }
}

/// The person says they are done and confirms it.
fn hand_in(db: &mut Db, id: &str) -> ActionResponse {
    let done = ActionParams::HoldWorkspaceDone {
        card_id: CARD.into(),
        note: Some("By hand".into()),
    };
    let asked = db.act(id, done, None);
    assert_eq!(asked.status, ActionStatus::NeedsConfirm, "{asked:?}");
    let challenge = asked.challenge.unwrap();
    assert!(challenge.human_only);
    let confirm = ActionParams::Confirm {
        challenge_id: challenge.challenge_id,
    };
    db.act(&format!("{id}-ok"), confirm, None)
}

fn hand_back(db: &mut Db, id: &str) -> read::AttemptRow {
    let r = hand_in(db, id);
    assert_eq!(r.status, ActionStatus::Done, "{r:?}");
    let row = read::list_attempts_for_card(&db.conn, CARD).unwrap().pop();
    row.filter(|a| a.offering_id == "human").unwrap()
}

fn hand_in_refused(db: &mut Db, id: &str) -> MessageRef {
    let r = hand_in(db, id);
    assert_eq!(r.status, ActionStatus::Rejected, "{r:?}");
    let error = r.error.unwrap();
    assert_eq!(error.code, "conflict");
    let card = read::get_card(&db.conn, CARD).unwrap().unwrap();
    assert_eq!(card.state, "held");
    error.message
}

fn builder(db: &Db, attempt: &read::AttemptRow) -> Option<serde_json::Value> {
    read::kv_get(&db.conn, &format!("attempt:{}:builder", attempt.id)).unwrap()
}

/// What the next worker is told of the person's change.
fn human_change(db: &Db) -> serde_json::Value {
    let handoff = read::kv_get(&db.conn, &format!("card:{CARD}:handoff")).unwrap();
    handoff.unwrap()["human_change"].clone()
}

#[test]
fn a_person_gets_the_workers_tree_without_the_protected_files_it_planted() {
    let mut db = Db::new("running");
    held_card(&mut db);
    let ActionResult::WorkspacePath {
        path,
        put_back,
        put_back_left_out,
        moved_to,
    } = opened(&mut db, "o-1")
    else {
        unreachable!()
    };
    let paths = [".envrc", ".vscode/tasks.json", "AGENTS.md", "docs"];
    assert_eq!(put_back.unwrap(), paths);
    assert_eq!((put_back_left_out, moved_to), (None, None));
    let folder = PathBuf::from(path);
    let text = |name: &str| fs::read_to_string(folder.join(name)).unwrap();
    assert_eq!(
        (text("app.txt"), text("notes.txt")),
        ("worker\n".into(), "worker\n".into())
    );
    assert_eq!(
        (text(".envrc"), text(".vscode/tasks.json")),
        ("start\n".into(), "{}\n".into())
    );
    for planted in ["AGENTS.md", "docs"] {
        assert!(
            fs::symlink_metadata(folder.join(planted)).is_err(),
            "{planted}"
        );
    }

    // Only the person's own edits decide whether the folder passes the path rules.
    fs::write(folder.join("app.txt"), "person\n").unwrap();
    let fix = hand_back(&mut db, "d-1");
    assert_eq!(
        builder(&db, &fix),
        Some(json!({"model_vendor": "one", "model": "amber"}))
    );
    // `notes.txt` is the worker's alone.
    assert_eq!(
        human_change(&db),
        json!({"files": 1, "added": 1, "deleted": 1, "note": "By hand", "paths": [
            {"path": "app.txt", "added": 1, "deleted": 1},
        ]})
    );
}

#[test]
fn a_note_longer_than_a_hint_may_be_is_refused_before_anything_is_asked() {
    let mut db = Db::new("running");
    held_card(&mut db);
    open_folder(&mut db, "o-1");
    let mut say = |id: &str, chars: usize| {
        let done = ActionParams::HoldWorkspaceDone {
            card_id: CARD.into(),
            note: Some("가".repeat(chars)),
        };
        db.act(id, done, None).status
    };
    let max = ActionParams::WORKSPACE_NOTE_MAX_CHARS;
    assert_eq!(say("d-1", max + 1), ActionStatus::Rejected);
    assert_eq!(say("d-2", max), ActionStatus::NeedsConfirm);
}

/// The key of "done" in the diagnosis of the held card.
fn done_key(db: &Db) -> String {
    let report = uxview::diagnosis::load_diagnosis(&db.conn, CARD, None, None, Vec::new());
    let actions = report.unwrap().unwrap().actions;
    let key = |of| actions.iter().find(|a| a.action == Some(of)).unwrap();
    assert_eq!(key(ActionKind::HoldOpenWorkspace).key, "4");
    key(ActionKind::HoldWorkspaceDone).key.clone()
}

/// "The state changed" would be untrue, and would send the person to look for a change.
#[test]
fn done_has_its_key_and_is_taken_only_while_the_folder_is_open() {
    let mut db = Db::new("running");
    held_card(&mut db);
    let done = || ActionParams::HoldWorkspaceDone {
        card_id: CARD.into(),
        note: None,
    };
    let refused = |db: &mut Db, id: &str| {
        let r = db.act(id, done(), None);
        assert_eq!(r.status, ActionStatus::Rejected, "{r:?}");
        r.error.unwrap().message.key
    };
    assert_eq!(done_key(&db), "4");
    let told = refused(&mut db, "d-1");
    assert_eq!(told, MessageKey::HoldWorkspaceNoChanges);

    let folder = open_folder(&mut db, "o-1");
    assert_eq!(done_key(&db), "6");
    // One that was not taken leaves the folder open.
    hand_in_refused(&mut db, "d-2");
    assert_eq!(done_key(&db), "6");
    fs::write(folder.join("app.txt"), "person\n").unwrap();
    hand_back(&mut db, "d-3");

    hold_again(&db);
    assert_eq!(done_key(&db), "4");
    let told = refused(&mut db, "d-4");
    assert_eq!(told, MessageKey::HoldWorkspaceNoChanges);
}

#[test]
fn a_folder_handed_in_as_it_was_opened_is_not_a_persons_fix() {
    let mut db = Db::new("running");
    held_card(&mut db);
    let folder = open_folder(&mut db, "o-1");
    let why = hand_in_refused(&mut db, "d-1");
    assert_eq!(why.key, MessageKey::HoldWorkspaceNoChanges);
    let attempts = read::list_attempts_for_card(&db.conn, CARD).unwrap();
    assert_eq!(attempts.len(), 1, "nobody made another attempt");

    fs::write(folder.join("app.txt"), "person\n").unwrap();
    let first = hand_back(&mut db, "d-2");
    let change = human_change(&db);
    // Held again for a reason outside the files: the person's own fix may go in as it is.
    hold_again(&db);
    assert_eq!(open_folder(&mut db, "o-2"), folder);
    let second = hand_back(&mut db, "d-3");
    assert_ne!(first.id, second.id);
    assert_eq!(first.result_tree, second.result_tree);
    assert_eq!(human_change(&db), change);

    // The same after the person deleted the folder.
    hold_again(&db);
    fs::remove_dir_all(&folder).unwrap();
    assert_eq!(open_folder(&mut db, "o-3"), folder);
    let third = hand_back(&mut db, "d-4");
    assert_eq!(first.result_tree, third.result_tree);
    assert_eq!(human_change(&db), change);
}

/// Pressing it again gives the same answer, so "the state changed" would send the person nowhere.
#[test]
fn a_fix_the_rules_refuse_names_the_rule_and_the_files() {
    let mut db = Db::new("running");
    held_card(&mut db);
    let folder = open_folder(&mut db, "o-1");
    fs::write(folder.join("app.txt"), "person\n").unwrap();
    fs::write(folder.join("a\u{202e}.md"), "elsewhere\n").unwrap();
    for n in 1..4 {
        fs::write(folder.join(format!("b{n}.md")), "elsewhere\n").unwrap();
    }
    let told = hand_in_refused(&mut db, "d-1");
    assert_eq!(told.key, MessageKey::HoldWorkspaceBrokenRule);
    assert_eq!(told.args["code"], Scalar::Str("outside_owns".into()));
    let paths = &told.text_args["paths"];
    assert_eq!(paths.text(), "a.md, b1.md, b2.md");
    assert!(paths.truncated, "there is one more");

    // A rule about what was written, not where.
    for name in ["a\u{202e}.md", "b1.md", "b2.md", "b3.md"] {
        fs::remove_file(folder.join(name)).unwrap();
    }
    let secret = "token = ghp_abcdefghijklmnopqrstuvwxyz0123456789\n";
    fs::write(folder.join("app.txt"), secret).unwrap();
    let told = hand_in_refused(&mut db, "d-2");
    assert_eq!(told.key, MessageKey::PrepareDetailCheckFailed);
    assert_eq!(told.args["check_id"], Scalar::Str("secret".into()));
}

/// The folder has what the worker did, also where a decision forbids it. Handed in, the
/// person's change is held to the decisions of its base like any other.
#[test]
fn a_fix_keeps_to_the_decisions_of_its_base() {
    let mut db = Db::new("running");
    let shared = held_card(&mut db);
    let source = db.dir.path().join("source");
    git(&source, &["checkout", "-q", "main"]);
    fs::create_dir_all(source.join("docs/decisions")).unwrap();
    let record = "+++\nscope = [\"*.txt\"]\nforbid_paths = [\"app.txt\"]\n+++\n# Leave app.txt\n";
    fs::write(source.join("docs/decisions/0001-app.md"), record).unwrap();
    git(&source, &["add", "docs"]);
    let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    git(&source, &[&who[..], &["commit", "-q", "-m", "x"]].concat());
    git(&source, &["push", "-q", shared.to_str().unwrap(), "main"]);
    worker_attempt(&mut db, &shared, NOW - 50.0);

    let folder = open_folder(&mut db, "o-1");
    let app = folder.join("app.txt");
    assert_eq!(fs::read_to_string(&app).unwrap(), "worker\n");
    fs::write(&app, "person\n").unwrap();
    let told = hand_in_refused(&mut db, "d-1");
    assert_eq!(told.key, MessageKey::HoldWorkspaceBrokenRule);
    assert_eq!(told.args["code"], Scalar::Str("decision_path".into()));
    assert_eq!(told.text_args["paths"].text(), "app.txt");

    fs::write(&app, "start\n").unwrap();
    fs::write(folder.join("notes.txt"), "person\n").unwrap();
    hand_back(&mut db, "d-2");
}

/// The folder a person wrote in is moved only for a new one that is there, and they hear where
/// it went as often as they ask.
#[test]
fn a_folder_goes_back_when_the_new_one_cannot_be_made() {
    let mut db = Db::new("running");
    let shared = held_card(&mut db);
    let folder = open_folder(&mut db, "o-1");
    fs::write(folder.join("app.txt"), "draft\n").unwrap();
    worker_attempt(&mut db, &shared, NOW + 1.0);
    hold_again(&db);

    // A file of the worker's tree cannot be read, and then the new folder cannot be recorded.
    let blob = git(&shared, &["rev-parse", "worker:notes.txt"]);
    let object = shared.join("objects").join(&blob[..2]).join(&blob[2..]);
    let hidden = db.dir.path().join("hidden");
    fs::rename(&object, &hidden).unwrap();
    let aside = folder.with_file_name(format!("{CARD}.1"));
    let draft = |folder: &Path| fs::read_to_string(folder.join("app.txt")).unwrap();
    for id in ["o-2", "o-3"] {
        let open = ActionParams::HoldOpenWorkspace {
            card_id: CARD.into(),
        };
        assert!(db.try_act_on(id, open, None, None).is_err(), "{id}");
        assert!(!aside.exists(), "{id}");
        assert_eq!(draft(&folder), "draft\n", "{id}");
        if hidden.exists() {
            fs::rename(&hidden, &object).unwrap();
            let refuse = "CREATE TRIGGER full BEFORE INSERT ON kv WHEN NEW.key LIKE '%workspace%' \
                          BEGIN SELECT RAISE(ABORT, 'full'); END";
            db.conn.execute_batch(refuse).unwrap();
        }
    }

    db.conn.execute_batch("DROP TRIGGER full").unwrap();
    for id in ["o-4", "o-5"] {
        let ActionResult::WorkspacePath {
            put_back, moved_to, ..
        } = opened(&mut db, id)
        else {
            unreachable!()
        };
        assert_eq!(moved_to.as_deref(), aside.to_str(), "{id}");
        assert_eq!(put_back.map(|p| p.len()), Some(4), "{id}");
    }
    assert_eq!(draft(&aside), "draft\n");
}

#[test]
fn a_fix_names_who_built_the_tree_after_a_refused_hand_in_too() {
    let mut db = Db::new("running");
    held_card(&mut db);
    let folder = open_folder(&mut db, "o-1");
    fs::write(folder.join("app.txt"), "person\n").unwrap();
    fs::write(folder.join("AGENTS.md"), "by mistake\n").unwrap();
    hand_in_refused(&mut db, "d-1");
    fs::remove_dir_all(&folder).unwrap();
    assert_eq!(open_folder(&mut db, "o-2"), folder);
    assert!(!folder.join("AGENTS.md").exists());
    let fix = hand_back(&mut db, "d-2");
    assert_eq!(
        builder(&db, &fix),
        Some(json!({"model_vendor": "one", "model": "amber"}))
    );

    // No worker ever tried: the person built all of it.
    let mut db = Db::new("running");
    held_card(&mut db);
    db.conn.execute("DELETE FROM attempts", []).unwrap();
    let folder = open_folder(&mut db, "o-1");
    fs::write(folder.join("app.txt"), "person\n").unwrap();
    fs::write(folder.join("AGENTS.md"), "by mistake\n").unwrap();
    hand_in_refused(&mut db, "d-1");
    fs::remove_file(folder.join("AGENTS.md")).unwrap();
    let fix = hand_back(&mut db, "d-2");
    assert_eq!(
        builder(&db, &fix),
        Some(json!({"model_vendor": "human", "model": "human"}))
    );
}

#[test]
fn an_open_folder_makes_way_for_the_attempt_of_a_worker_that_ran_since() {
    let mut db = Db::new("running");
    let shared = held_card(&mut db);
    let folder = open_folder(&mut db, "o-1");
    let app = folder.join("app.txt");
    fs::write(&app, "draft\n").unwrap();
    worker_attempt(&mut db, &shared, NOW + 1.0);
    hold_again(&db);
    let ActionResult::WorkspacePath { path, moved_to, .. } = opened(&mut db, "o-2") else {
        unreachable!()
    };
    assert_eq!(PathBuf::from(path), folder);
    assert_eq!(fs::read_to_string(&app).unwrap(), "worker\n");
    let aside = folder.with_file_name(format!("{CARD}.1"));
    assert_eq!(moved_to.as_deref(), aside.to_str());
    assert_eq!(
        fs::read_to_string(aside.join("app.txt")).unwrap(),
        "draft\n"
    );

    // A refused hand-in is no such attempt.
    fs::write(folder.join("AGENTS.md"), "by mistake\n").unwrap();
    hand_in_refused(&mut db, "d-1");
    assert_eq!(open_folder(&mut db, "o-3"), folder);
    assert!(folder.join("AGENTS.md").exists());
}

#[test]
fn a_new_folder_that_cannot_be_made_leaves_the_persons_folder_where_it_is() {
    let mut db = Db::new("running");
    let shared = held_card(&mut db);
    let folder = open_folder(&mut db, "o-1");
    let app = folder.join("app.txt");
    fs::write(&app, "draft\n").unwrap();
    worker_attempt(&mut db, &shared, NOW + 1.0);
    hold_again(&db);
    let last = read::list_attempts_for_card(&db.conn, CARD).unwrap().pop();
    let last = last.unwrap();
    let submit = |db: &Db, tree: &str| {
        let sql = "UPDATE attempts SET result_tree = ?1 WHERE id = ?2";
        db.conn.execute(sql, [tree, &last.id]).unwrap();
    };
    submit(&db, &"0123456789".repeat(4));
    let open = ActionParams::HoldOpenWorkspace {
        card_id: CARD.into(),
    };
    assert!(db.try_act_on("o-2", open, None, None).is_err());
    assert_eq!(fs::read_to_string(&app).unwrap(), "draft\n");
    let beside = || fs::read_dir(folder.parent().unwrap()).unwrap().count();
    assert_eq!(beside(), 1);

    submit(&db, last.result_tree.as_deref().unwrap());
    assert_eq!(open_folder(&mut db, "o-3"), folder);
    assert_eq!(fs::read_to_string(&app).unwrap(), "worker\n");
    // The log says where the person's folder went.
    let events = read::list_events(&db.conn, None, None, 20).unwrap();
    let kept = format!("the earlier folder is kept as human/{CARD}.1");
    assert!(events.iter().any(|e| e.payload["reason"] == kept.as_str()));
    assert!(folder.with_file_name(format!("{CARD}.1")).is_dir());
    assert_eq!(beside(), 2);
}

#[test]
fn a_folder_a_person_wrote_in_is_never_thrown_away() {
    let mut db = Db::new("running");
    let shared = held_card(&mut db);
    let folder = open_folder(&mut db, "o-1");
    let app = folder.join("app.txt");
    fs::write(&app, "draft\n").unwrap();
    assert_eq!(open_folder(&mut db, "o-2"), folder);
    assert_eq!(fs::read_to_string(&app).unwrap(), "draft\n");

    // The fix is judged and refused, and the person wrote on meanwhile.
    let first = hand_back(&mut db, "d-1");
    fs::write(&app, "second draft\n").unwrap();
    hold_again(&db);
    assert_eq!(open_folder(&mut db, "o-3"), folder);
    assert_eq!(fs::read_to_string(&app).unwrap(), "second draft\n");
    let second = hand_back(&mut db, "d-2");
    assert_ne!(first.id, second.id);
    let text = format!("{}:app.txt", second.result_tree.unwrap());
    assert_eq!(git(&shared, &["show", &text]), "second draft");

    // A worker tried after that: its tree opens, and the person's folder stays beside it.
    worker_attempt(&mut db, &shared, NOW + 1.0);
    hold_again(&db);
    assert_eq!(open_folder(&mut db, "o-4"), folder);
    assert_eq!(fs::read_to_string(&app).unwrap(), "worker\n");
    let aside = folder.with_file_name(format!("{CARD}.1")).join("app.txt");
    assert_eq!(fs::read_to_string(aside).unwrap(), "second draft\n");
}

/// A card whose worker waits for the package of request `id` with this state and decider.
fn package_request(db: &mut Db, id: &str, card: &str, state: &str, by: Option<&str>) {
    let spec = CardSpec::new(card, CardKind::Build, "Read a table", "Read it");
    let pending = state == "pending";
    let lineage = &format!("L{}", card.trim_start_matches(['C', '0']));
    orch_store::write(&mut db.conn, |tx| {
        work::insert_lineage(tx, lineage, "R1", &[], &[], NOW - 80.0)?;
        work::insert_cards(
            tx,
            &[work::NewCard {
                id: card,
                goal_id: "G1",
                repo_id: "R1",
                lineage_id: lineage,
                slug: card,
                kind: "build",
                spec: &spec_to_value(&spec),
                depends_on: &[],
                state: if pending { "waiting_env" } else { "ready" },
                acceptance_ref: None,
                acceptance_hashes: &[],
                hold_reason: None,
                hold_kind: None,
                created_at: None,
            }],
            NOW - 80.0,
        )?;
        let attempt = work::issue_id(tx, orch_store::write::IdKind::Attempt)?;
        work::insert_attempt(
            tx,
            &work::NewAttempt {
                id: &attempt,
                card_id: card,
                lineage_id: lineage,
                role: "build",
                offering_id: "fake",
                host_id: "local",
                base_sha: "abc",
                start_tree: "abc",
                started_at: NOW - 70.0,
                pgid: None,
            },
        )?;
        orch_store::v4::insert_package_request(
            tx,
            &orch_store::v4::PackageRequestRow {
                id: id.into(),
                goal_id: "G1".into(),
                card_id: card.into(),
                attempt_id: attempt,
                ecosystem: "pypi".into(),
                name: "pandas".into(),
                version_spec: Some(">=2".into()),
                change: "add".into(),
                reason: "read_csv\u{1b}[31m".into(),
                state: state.into(),
                decided_by: by.map(str::to_owned),
                created_at: NOW - 60.0,
                updated_at: NOW - 50.0,
            },
        )
    })
    .unwrap();
}

fn decide(id: &str, decision: &str) -> ActionParams {
    ActionParams::PackageDecide {
        request_id: id.into(),
        decision: decision.into(),
    }
}

#[test]
fn a_package_request_is_a_row_with_two_keys_that_counts_once() {
    let mut db = Db::new("running");
    package_request(&mut db, "D1", "C00001", "pending", None);
    package_request(&mut db, "D2", "C00002", "pending", None);
    let rows = db.snapshot().todo.decide_now;
    let ids: Vec<_> = rows.iter().map(|r| r.item_id.as_str()).collect();
    assert_eq!(ids, ["package_request:D1", "package_request:D2"]);
    let row = &rows[0];
    assert_eq!(row.kind, TodoKind::PackageRequest);
    assert_eq!(row.title.key, MessageKey::TodoPackageRequestTitle);
    assert_eq!(row.title.text_args["package"].text, "pandas>=2");
    let keys: Vec<_> = row
        .actions
        .iter()
        .map(|a| {
            (
                a.key.as_str(),
                a.action,
                a.params[0].choices[0].value.as_str(),
            )
        })
        .collect();
    let kind = Some(ActionKind::PackageDecide);
    assert_eq!(keys, [("enter", kind, "approve"), ("x", kind, "reject")]);

    assert_eq!(
        code(&db.act("r-1", decide("D1", "later"), None)),
        "bad_request"
    );
    assert_eq!(
        code(&db.act("r-2", decide("D9", "approve"), None)),
        "not_found"
    );
    // The installation starts now, so the change is not done yet.
    let taken = db.act("r-3", decide("D1", "approve"), None);
    assert_eq!(taken.status, ActionStatus::Accepted);
    let late = db.act("r-4", decide("D1", "reject"), None);
    assert_eq!(late.status, ActionStatus::Stale);
    let state = |db: &Db, id: &str| read::get_card(&db.conn, id).unwrap().unwrap().state;
    assert_eq!(state(&db, "C00001"), "waiting_env");
    // A refused card goes on without the package.
    let refused = db.act("r-5", decide("D2", "reject"), None);
    assert_eq!(refused.status, ActionStatus::Done);
    assert_eq!(state(&db, "C00002"), "ready");
    assert!(db.snapshot().todo.decide_now.is_empty());
}

#[test]
fn a_package_the_rule_of_auto_took_is_news_once_the_project_has_it() {
    let mut db = Db::new("running");
    package_request(&mut db, "D1", "C00001", "approved", Some("auto_rule"));
    package_request(&mut db, "D2", "C00002", "approved", Some("human"));
    assert!(db.snapshot().todo.fyi.is_empty());
    orch_store::write(&mut db.conn, |tx| {
        for id in ["D1", "D2"] {
            orch_store::write::kv_set(tx, &format!("package:{id}"), &json!({"commit": "a"}), NOW)?;
        }
        Ok(())
    })
    .unwrap();
    let todo = db.snapshot().todo;
    assert!(todo.decide_now.is_empty());
    let ids: Vec<_> = todo.fyi.iter().map(|r| r.item_id.as_str()).collect();
    assert_eq!(ids, ["package_auto_installed:D1"]);
    assert_eq!(
        todo.fyi[0].title.key,
        MessageKey::TodoPackageAutoInstalledTitle
    );
    db.board.publish(&db.conn, &db.facts, NOW).unwrap();
    let seen = db.act("d-1", dismiss("package_auto_installed:D1"), None);
    assert_eq!(seen.status, ActionStatus::Done);
    assert!(db.snapshot().todo.fyi.is_empty());
}

/// §27.4 `covers`: cards that the same broken tool holds are one row and one decision; a card held
/// for its own failure, or for another breakage, is not among them.
#[test]
fn cards_held_by_the_same_failure_are_tried_again_together_or_not_at_all() {
    const BROKEN: &str = "repeated infrastructure failure: the test runner could not start";
    // The same words about the content of each card.
    const NO_VENDOR: &str = "provider refused the content and no other route is left for this card";
    const REFUSED_OFTEN: &str = "repeated infrastructure failure: provider refused the content";
    const PASSED: &str = "judges passed this change while listing a high finding: 1 high findings";
    let mut db = Db::new("running");
    orch_store::write(&mut db.conn, |tx| {
        for (n, kind, why) in [
            (1, "infra", BROKEN),
            (
                2,
                "infra",
                "repeated infrastructure failure: worker timed out",
            ),
            (3, "infra", BROKEN),
            (4, "blocked", BROKEN),
            (5, "infra", BROKEN),
            (6, "infra", NO_VENDOR),
            (7, "infra", NO_VENDOR),
            (8, "infra", REFUSED_OFTEN),
            (9, "infra", REFUSED_OFTEN),
            (10, "infra", PASSED),
            (11, "infra", PASSED),
        ] {
            let (id, lineage) = (format!("C{n:05}"), format!("L{n}"));
            let mut spec = CardSpec::new(&format!("card-{n}"), CardKind::Chore, "t", "i");
            spec.owns_paths = vec![format!("{n}.txt")];
            work::insert_lineage(tx, &lineage, "R1", &spec.owns_paths, &[], NOW)?;
            let card = work::NewCard {
                id: &id,
                goal_id: "G1",
                repo_id: "R1",
                lineage_id: &lineage,
                slug: &spec.slug,
                kind: "chore",
                spec: &spec_to_value(&spec),
                depends_on: &[],
                state: "held",
                acceptance_ref: None,
                acceptance_hashes: &[],
                hold_reason: Some(why),
                hold_kind: Some(kind),
                created_at: None,
            };
            work::insert_cards(tx, &[card], NOW)?;
        }
        Ok(())
    })
    .unwrap();
    db.board.publish(&db.conn, &db.facts, NOW).unwrap();
    let row = |db: &Db| {
        let rows = db.snapshot().todo.decide_now;
        let mut rows = rows.into_iter().filter(|i| i.covers.is_some());
        let row = rows.next();
        assert!(rows.next().is_none());
        row
    };
    let group = row(&db).expect("one row");
    let ids: Vec<String> = ["C00001", "C00003", "C00005"].map(String::from).into();
    assert_eq!(group.covers.as_ref(), Some(&ids));
    assert_eq!(group.item_id, "unhold:C00001");
    assert_eq!(group.title.key, MessageKey::TodoUnholdGroupTitle);
    assert_eq!(group.title.args["count"], Scalar::Int(3));
    let keys: Vec<_> = group.actions.iter().map(|a| a.key.as_str()).collect();
    assert_eq!(keys, ["enter", "d"]);
    assert!(group.actions[0].human_only);
    // Each of the others is a decision of its own (§11.1).
    let rows = db.snapshot().todo.decide_now;
    let alone = rows.iter().filter(|i| i.covers.is_none());
    let alone: Vec<_> = alone.map(|i| (i.item_id.as_str(), i.title.key)).collect();
    let title = MessageKey::TodoUnholdBlockedTitle;
    let ids_alone = [2, 4, 6, 7, 8, 9, 10, 11].map(|n| format!("unhold:C{n:05}"));
    let want: Vec<_> = ids_alone.iter().map(|id| (id.as_str(), title)).collect();
    assert_eq!(alone, want);

    let state = |db: &Db, id: &str| read::get_card(&db.conn, id).unwrap().unwrap().state;
    let ask = |db: &mut Db, id: &str, ids: &[String], version| {
        let params = ActionParams::HoldRetryGroup {
            card_ids: ids.to_vec(),
        };
        let req = ActionRequest {
            request_id: id.into(),
            action: params.action(),
            item_id: Some("unhold:C00001".into()),
            target: None,
            params,
            expect: Expect {
                snapshot_seq: None,
                item_version: version,
                blueprint: None,
                merge_id: None,
            },
        };
        db.board
            .answer(&mut db.conn, &db.facts, &req, 0, NOW)
            .unwrap()
    };
    assert_eq!(code(&ask(&mut db, "no-version", &ids, None)), "bad_request");
    let part = ask(&mut db, "part", &ids[..2], Some(1));
    assert_eq!(part.status, ActionStatus::Stale);

    // One of them went on by itself between the question and the answer: none is released.
    let asked = ask(&mut db, "first", &ids, Some(1));
    let challenge = asked.challenge.expect("a question");
    assert!(challenge.human_only);
    assert_eq!(challenge.op_label.key, MessageKey::ConfirmUnholdGroup);
    let set = |db: &Db, id: &str, state: &str| {
        let sql = "UPDATE cards SET state = ?2 WHERE id = ?1";
        db.conn.execute(sql, [id, state]).unwrap();
    };
    set(&db, "C00005", "waiting");
    let yes = |db: &mut Db, id: &str, challenge_id: String| {
        db.act(id, ActionParams::Confirm { challenge_id }, None)
    };
    let late = yes(&mut db, "first-yes", challenge.challenge_id);
    assert_eq!(late.status, ActionStatus::Stale);
    assert_eq!(state(&db, "C00001"), "held");

    set(&db, "C00005", "held");
    db.board.publish(&db.conn, &db.facts, NOW).unwrap();
    // The row was one for two cards meanwhile, and is one for three again.
    let asked = ask(&mut db, "second", &ids, Some(3));
    let challenge = asked.challenge.expect("a question");
    let done = yes(&mut db, "second-yes", challenge.challenge_id);
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    for (id, now) in [
        ("C00001", "waiting"),
        ("C00002", "held"),
        ("C00003", "waiting"),
        ("C00004", "held"),
        ("C00005", "waiting"),
    ] {
        assert_eq!(state(&db, id), now, "{id}");
    }
    assert!(row(&db).is_none());
}
