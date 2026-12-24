//! The acceptance/build pair of tests/e2e/test_e2e_flow.py, plus the goal's required
//! end-to-end card. Only the Rust test executable acts as a worker or judge.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::process::{Command, Stdio};
use std::{env, fs, path::Path};

use orch_contract::VerdictValue;
use orch_engine::{
    cards::parse_cards,
    control,
    gitops::{Canonical, CollectOpts, Git, GitOptions, Run},
    hold_actions::{
        WorkspaceSource, complete_workspace_fix_with_tree, hint_kv_key,
        record_workspace_opened_with_tree, retry_with_hint,
    },
    manager::{
        Engine,
        cli::{Adapter, CliWorker, Failure, Request, Response, Usage, Workspace},
        ports::*,
        undo::{UndoLastOutcome, execute_undo_last_merge_with_check},
    },
    mergeq::MAIN_REF,
    model::CardSpec,
    phase0::folder::FolderGuard,
    policy::snapshot::bundle_hash,
    router::Offering,
};
use orch_store::{Connection, read, work};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

const CARDS: &str = r#"[
    {"slug":"T1","kind":"test","title":"Multiply tests","instructions":"Test multiplication",
     "owns_paths":["tests/acceptance/**"],
     "done_criteria":[{"runner":"pytest","argv":["pytest","tests/acceptance"]}]},
    {"slug":"B1","kind":"build","title":"Multiply","instructions":"Fix multiplication",
     "owns_paths":["calc.py"],
     "acceptance":{"card":"T1","paths":["tests/acceptance/**"],"test_ids":["test_mul"]},
     "done_criteria":[{"runner":"pytest","argv":["pytest","tests/acceptance"]}]},
    {"slug":"E2E","kind":"test","end_to_end":true,"title":"Calculator flow","instructions":"Test add then multiply",
     "owns_paths":["tests/e2e/**"],
     "acceptance":{"paths":["tests/e2e/**"],"test_ids":["test_flow"]},
     "done_criteria":[{"runner":"pytest","argv":["pytest","tests/e2e"]}]}
]"#;

const BEFORE: &str = "def add(a, b): return a + b\ndef mul(a, b): return 0\n";
const AFTER: &str = "def add(a, b): return a + b\ndef mul(a, b): return a * b\n";
const RULE: &str = "Preserve the project rules.\n";
const TEST: &str = "tests/acceptance/test_mul.py";
const FLOW: &str = "tests/e2e/test_flow.py";
const MUL: &str = "from unittest import TestCase
from calc import mul

class Multiply(TestCase):
    def test_mul(self):
        self.assertEqual(mul(2, 3), 6)
";
const COMBINED: &str = "from unittest import TestCase
from calc import add, mul

class Flow(TestCase):
    def test_flow(self):
        self.assertEqual(mul(add(1, 1), 3), 6)
";

// Run in a materialized worktree or a read-only judge snapshot, never the source repo.
fn fake_cli(role: &str) {
    let input = io::read_to_string(io::stdin()).unwrap();
    let id = if role == "worker" {
        // The worker knows its task only through the real manager prompt.
        assert!(input.contains(r#""status":"done""#));
        assert!(input.contains("Fix multiplication"));
        input
            .strip_prefix("Task card ")
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
    } else {
        input.as_str()
    };
    let (path, body) = match id {
        "C00001" => (TEST, MUL),
        "C00002" => {
            // The implementation worker must already see the exact pinned test.
            assert_eq!(fs::read_to_string(TEST).unwrap(), MUL);
            ("calc.py", AFTER)
        }
        "C00003" => (FLOW, COMBINED),
        other => panic!("unexpected card {other}"),
    };
    match role {
        "worker" => {
            assert!(Path::new(".git").is_dir());
            assert!(!Path::new("AGENTS.md").exists());
            let calc = fs::read_to_string("calc.py").unwrap();
            if path == FLOW {
                assert!(input.contains("tests/e2e/**"));
                assert_eq!(input.contains("pre-merge versions"), calc == AFTER);
            } else {
                assert_eq!(calc, BEFORE);
                assert!(input.contains("tests/acceptance/**") && input.contains("test_mul"));
            }
            if path != "calc.py" {
                fs::create_dir_all(Path::new(path).parent().unwrap()).unwrap();
            }
            fs::write(path, body).unwrap();
            let report = serde_json::json!({
                "status": "done",
                "claims": {"done": path, "remaining": "", "caution": "", "ruled_out": []}
            });
            println!("reply writer-1 {report}");
        }
        "judge" => {
            assert!(!Path::new(".git").exists());
            assert_eq!(fs::read_to_string("AGENTS.md").unwrap(), RULE);
            assert_eq!(fs::read_to_string(path).unwrap(), body);
            println!("reply PASS reviewer-1");
        }
        other => panic!("unexpected role {other}"),
    }
}

fn invoke(dir: &Path, role: &str, input: &str) -> String {
    let mut child = Command::new(env::current_exe().unwrap())
        .args(["--exact", "core_flow", "--nocapture"])
        .current_dir(dir)
        .env_clear()
        .env("ORCH_TEST_FLOW_ROLE", role)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{role} failed with {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .find_map(|s| s.split_once("reply ").map(|(_, reply)| reply))
        .expect("fake CLI response")
        .to_owned()
}

struct Fake;

impl Adapter for Fake {
    fn workspace(&self, offering: &Offering) -> Result<Workspace, WorkerFailure> {
        assert_eq!(offering.model, "writer");
        Ok(Workspace {
            rule_names: &["AGENTS.md"],
            root_rule_names: &[],
            refuse_links_into: vec![],
        })
    }

    fn invoke(&mut self, request: Request<'_>) -> Result<Response, Failure> {
        let reply = invoke(request.workdir, "worker", request.prompt);
        let (model, message) = reply.split_once(' ').unwrap();
        Ok(Response {
            message: message.into(),
            usage: Usage {
                served_model: Some(model.into()),
                input: 11,
                output: 7,
                cache_read: 3,
                ..Usage::default()
            },
            files_read: Default::default(),
        })
    }
}

impl Judge for Fake {
    fn judge(&mut self, job: Review<'_>) -> Verdict {
        assert_eq!(job.offering.model, "reviewer");
        if job.card.spec.slug == "B1" {
            let patch = std::str::from_utf8(job.diff).unwrap();
            assert!(patch.contains("calc.py") && !patch.contains(TEST));
        }
        let dir = tempdir().unwrap();
        job.git
            .archive_snapshot(job.tree, dir.path(), None)
            .unwrap();
        let reply = invoke(dir.path(), "judge", &job.card.id);
        let (decision, model) = reply.split_once(' ').unwrap();
        let value = if decision == "PASS" {
            VerdictValue::Pass
        } else {
            VerdictValue::Fail
        };
        Verdict::new(value, Some(model.into()))
    }
}

fn suite_report_matches(success: bool, report: &str, red: bool) -> bool {
    if !report.contains("Ran 1 test") {
        return false;
    }
    let last_line = report
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(str::trim);
    if red {
        !success && report.contains("FAILED (failures=1)")
    } else {
        success && last_line == Some("OK")
    }
}

// The fixture uses unittest cases so the same tests run without a pytest installation.
fn run_suite(repo: &Canonical, tree: &str, suite: &str, red: bool) {
    let dir = tempdir().unwrap();
    repo.archive_snapshot(tree, dir.path(), None).unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("AGENTS.md")).unwrap(),
        RULE
    );
    let out = Command::new("python3")
        .env_clear()
        .env("PATH", env::var_os("PATH").unwrap())
        .args(["-B", "-S", "-m", "unittest", "discover", "-s", suite])
        .current_dir(dir.path())
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&out.stderr);
    assert!(
        suite_report_matches(out.status.success(), &report, red),
        "{report}"
    );
}

#[derive(Default)]
struct Checks {
    attempts: Vec<String>,
    merges: Vec<String>,
    late_red: bool,
    /// The first recheck of the end-to-end card on main fails.
    reject_flow: bool,
}

impl Checker for Checks {
    fn check(&mut self, job: Check<'_>) -> CheckResult {
        let slug = &job.card.spec.slug;
        if job.recheck {
            self.merges.push(slug.clone());
        } else {
            self.attempts.push(slug.clone());
        }
        let suite = &job.card.spec.done_criteria[0].argv[1];
        if slug == "B1" {
            let pin = job.pin.expect("build carries a pin");
            assert_eq!(pin.card_id, "C00001");
            assert_eq!(
                job.git
                    .overlay(job.base_tree, &pin.commit, &pin.paths)
                    .unwrap(),
                job.from_tree
            );
        }
        let red_tree = job.red_base_tree.map(|base| {
            assert_eq!(slug, "E2E");
            assert!(!job.recheck);
            self.late_red = true;
            job.git
                .overlay(base, job.tree, &job.card.spec.owns_paths)
                .unwrap()
        });
        run_suite(
            job.git,
            red_tree.as_deref().unwrap_or(job.tree),
            suite,
            job.card.spec.kind == orch_engine::model::CardKind::Test && !job.recheck,
        );
        if job.recheck && slug == "E2E" && std::mem::take(&mut self.reject_flow) {
            return CheckResult::Fail("the flow does not fit main".into());
        }
        CheckResult::Pass
    }
}

impl Clock for Fake {
    fn now(&self) -> f64 {
        1_700_000_000.0
    }
}

fn offering(vendor: &str, model: &str) -> Offering {
    Offering {
        id: Offering::make_id("fake", "test", model, Some("high")),
        harness: "fake".into(),
        route: "test".into(),
        model_alias: model.into(),
        model: model.into(),
        effort: Some("high".into()),
        model_vendor: vendor.into(),
        limit_owner: vendor.into(),
    }
}

fn setup(root: &Path) -> (Canonical, Connection, String) {
    let git = Git::new(&root.join("global"), GitOptions::default()).unwrap();
    let repo = Canonical::new(git, &root.join("canonical.git"));
    repo.run(
        &["init", "--bare", "--initial-branch=main", "--template="],
        Run::default(),
    )
    .unwrap();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("calc.py"), BEFORE).unwrap();
    fs::write(source.join("AGENTS.md"), RULE).unwrap();
    let tree = repo.collect_tree(&source, &CollectOpts::default()).unwrap();
    let base = repo.commit_for_tree(&tree, None).unwrap();
    repo.set_ref(MAIN_REF, &base).unwrap();
    let mut conn = orch_store::open(root.join("state.db")).unwrap();
    orch_store::migrate(&mut conn).unwrap();
    orch_store::write(&mut conn, |tx| {
        work::insert_repo(
            tx,
            &work::RepoRow {
                id: "R1".into(),
                source_path: source.display().to_string(),
                canonical_path: repo.path.display().to_string(),
                default_branch: "main".into(),
                remote_url: None,
                public: None,
            },
            Fake.now(),
        )?;
        work::insert_goal(
            tx,
            &work::NewGoal {
                id: "G1",
                repo_id: "R1",
                prompt: "Fix multiplication",
                state: "needs_cards",
                milestone: None,
                allowed_effects: &["SE0".into(), "SE1".into()],
                created_at: None,
            },
            Fake.now(),
        )
    })
    .unwrap();
    (repo, conn, base)
}

#[test]
fn core_flow() {
    if let Ok(role) = env::var("ORCH_TEST_FLOW_ROLE") {
        return fake_cli(&role);
    }
    run_flow(false);
}

#[test]
fn end_to_end_after_build() {
    run_flow(true);
}

/// Add the cards `new` and let the engine work until it has nothing to do.
fn run_until_idle(git: &Canonical, conn: &mut Connection, checks: &mut Checks, new: &[CardSpec]) {
    let routes = [offering("one", "writer"), offering("two", "reviewer")];
    let worktrees = tempdir().unwrap();
    let mut worker = CliWorker {
        adapter: Fake,
        worktrees: worktrees.path().to_owned(),
    };
    let ports = Ports {
        worker: &mut worker,
        checker: checks,
        judge: &mut Fake,
        clock: &Fake,
    };
    let mut engine = Engine::new(conn, "R1", git, &routes[..1], ports).with_verifiers(&routes[1..]);
    if !new.is_empty() {
        assert!(engine.add_cards("G1", new).unwrap().ok());
    }
    for n in 0..32 {
        if !engine.tick().unwrap() {
            break;
        }
        assert!(n < 31, "engine did not become idle");
    }
}

/// A worker can reach the canonical repository. Nobody checked a commit it puts on main there,
/// so nothing is merged on top of it (§7.1).
#[test]
fn nothing_is_merged_on_a_main_that_somebody_else_moved() {
    let root = tempdir().unwrap();
    let (git, mut conn, base) = setup(root.path());
    orch_store::write(&mut conn, |tx| {
        let known = serde_json::json!({"commits": [base], "at": 1.0});
        orch_store::write::kv_set(tx, "repo:R1:known_main", &known, 1.0)
    })
    .unwrap();
    let source = root.path().join("source");
    fs::write(source.join("theirs.py"), "x = 1\n").unwrap();
    let tree = git.collect_tree(&source, &CollectOpts::default()).unwrap();
    let theirs = git.commit_for_tree(&tree, Some(&base)).unwrap();
    git.set_ref(MAIN_REF, &theirs).unwrap();

    let mut checks = Checks::default();
    let cards = parse_cards(CARDS).unwrap();
    run_until_idle(&git, &mut conn, &mut checks, &cards);
    let goal = |conn: &Connection| read::get_goal(conn, "G1").unwrap().unwrap().state;
    let changes = |conn: &Connection| {
        control::repository_stop(conn)
            .unwrap()
            .map(|stop| stop["changes"].clone())
    };
    assert_eq!(git.ref_value(MAIN_REF).unwrap(), Some(theirs));
    assert_eq!(changes(&conn), Some(serde_json::json!(["main: moved"])));
    assert_ne!(goal(&conn), "done");

    // Put back, the stop still waits for the person. The queue goes on once they resume, and
    // each merge knows the main the one before it left.
    git.set_ref(MAIN_REF, &base).unwrap();
    run_until_idle(&git, &mut conn, &mut checks, &[]);
    assert_eq!(changes(&conn), Some(serde_json::json!([])));
    assert_ne!(goal(&conn), "done");
    orch_store::write(&mut conn, |tx| {
        control::resume(tx, "repo", Some("R1"), 2.0).unwrap();
        Ok(())
    })
    .unwrap();
    run_until_idle(&git, &mut conn, &mut checks, &[]);
    assert_eq!(changes(&conn), None);
    assert_eq!(goal(&conn), "done");
}

/// A person undid the end-to-end card and asked for it again: a worker writes its tests anew,
/// and those are pinned and merged. The pin of the undone ones neither merges by itself nor
/// refuses the new ones.
#[test]
fn an_undone_end_to_end_card_is_written_again() {
    let root = tempdir().unwrap();
    let (git, mut conn, _) = setup(root.path());
    let mut checks = Checks::default();
    let mut run =
        |conn: &mut Connection, new: &[CardSpec]| run_until_idle(&git, conn, &mut checks, new);
    let mut cards = parse_cards(CARDS).unwrap();
    cards[2].depends_on.push("B1".into());
    run(&mut conn, &cards);
    let state = |conn: &Connection| {
        let card = read::get_card(conn, "C00003").unwrap().unwrap();
        let goal = read::get_goal(conn, "G1").unwrap().unwrap();
        (card.state, goal.state)
    };
    assert_eq!(state(&conn), ("merged".into(), "done".into()));
    let first = git.ref_value("refs/orch/acceptance/C00003").unwrap();

    let undone = execute_undo_last_merge_with_check(
        &mut conn,
        &git.path,
        None,
        &FolderGuard::default(),
        "G1",
        "M2",
        Fake.now(),
        |_, _| Ok(true),
    )
    .unwrap();
    assert!(
        matches!(undone, UndoLastOutcome::Undone { .. }),
        "{undone:?}"
    );
    assert_eq!(state(&conn), ("held".into(), "done".into()));

    retry_with_hint(&mut conn, "C00003", "Test the flow again", Fake.now()).unwrap();
    run(&mut conn, &[]);
    assert_eq!(state(&conn), ("merged".into(), "done".into()));
    let attempts = read::list_attempts_for_card(&conn, "C00003").unwrap();
    assert_eq!(attempts.len(), 2);
    assert_ne!(git.ref_value("refs/orch/acceptance/C00003").unwrap(), first);
    run_suite(&git, MAIN_REF, "tests/e2e", false);
    assert_eq!(checks.attempts, ["T1", "B1", "E2E", "E2E"]);
    assert_eq!(checks.merges, ["B1", "E2E", "E2E"]);
}

/// The end-to-end tests fail on the merged main, and the person's hint reaches a worker who
/// writes them anew. The failed ones are not merged again.
#[test]
fn an_end_to_end_card_that_failed_on_main_takes_a_hint_to_a_worker() {
    let root = tempdir().unwrap();
    let (git, mut conn, _) = setup(root.path());
    let routes = [offering("one", "writer"), offering("two", "reviewer")];
    let worktrees = tempdir().unwrap();
    let mut worker = CliWorker {
        adapter: Fake,
        worktrees: worktrees.path().to_owned(),
    };
    let mut checks = Checks {
        reject_flow: true,
        ..Checks::default()
    };
    let mut run = |conn: &mut Connection, new: &[CardSpec]| {
        let ports = Ports {
            worker: &mut worker,
            checker: &mut checks,
            judge: &mut Fake,
            clock: &Fake,
        };
        let mut engine =
            Engine::new(conn, "R1", &git, &routes[..1], ports).with_verifiers(&routes[1..]);
        if !new.is_empty() {
            assert!(engine.add_cards("G1", new).unwrap().ok());
        }
        for n in 0..32 {
            if !engine.tick().unwrap() {
                break;
            }
            assert!(n < 31, "engine did not become idle");
        }
    };
    let mut cards = parse_cards(CARDS).unwrap();
    cards[2].depends_on.push("B1".into());
    run(&mut conn, &cards);
    let card = |conn: &Connection| read::get_card(conn, "C00003").unwrap().unwrap();
    assert_eq!(card(&conn).hold_kind.as_deref(), Some("card_problem"));

    retry_with_hint(
        &mut conn,
        "C00003",
        "The flow starts with a sum",
        Fake.now(),
    )
    .unwrap();
    run(&mut conn, &[]);
    assert_eq!(card(&conn).state, "merged");
    let attempts = read::list_attempts_for_card(&conn, "C00003").unwrap();
    assert_eq!(attempts.len(), 2);
    let hint = read::kv_get(&conn, &hint_kv_key("C00003"))
        .unwrap()
        .unwrap();
    assert_eq!(hint["attempt"], attempts[1].id);
    assert_eq!(checks.attempts, ["T1", "B1", "E2E", "E2E"]);
    assert_eq!(checks.merges, ["B1", "E2E", "E2E"]);
}

/// The person writes the end-to-end tests of a held card. They are pinned and merged after
/// their review, also when the card was held with other tests pinned: here for the
/// environment, and then after its merge was undone.
#[test]
fn a_persons_end_to_end_tests_are_pinned_whatever_the_card_was_held_for() {
    let root = tempdir().unwrap();
    let (git, mut conn, _) = setup(root.path());
    let routes = [offering("one", "writer"), offering("two", "reviewer")];
    let worktrees = tempdir().unwrap();
    let mut worker = CliWorker {
        adapter: Fake,
        worktrees: worktrees.path().to_owned(),
    };
    let mut checks = Checks {
        reject_flow: true,
        ..Checks::default()
    };
    let mut run = |conn: &mut Connection, new: &[CardSpec]| {
        let ports = Ports {
            worker: &mut worker,
            checker: &mut checks,
            judge: &mut Fake,
            clock: &Fake,
        };
        let mut engine =
            Engine::new(conn, "R1", &git, &routes[..1], ports).with_verifiers(&routes[1..]);
        if !new.is_empty() {
            assert!(engine.add_cards("G1", new).unwrap().ok());
        }
        for n in 0..32 {
            if !engine.tick().unwrap() {
                break;
            }
            assert!(n < 31, "engine did not become idle");
        }
    };
    let card = |conn: &Connection| read::get_card(conn, "C00003").unwrap().unwrap();
    let hand_in = |conn: &mut Connection, note: &str| {
        let main = git.ref_value(MAIN_REF).unwrap().unwrap();
        let folder = tempdir().unwrap();
        git.archive_snapshot(&main, folder.path(), None).unwrap();
        fs::create_dir_all(folder.path().join("tests/e2e")).unwrap();
        fs::write(folder.path().join(FLOW), COMBINED).unwrap();
        fs::write(folder.path().join("tests/e2e/note.txt"), note).unwrap();
        let tree = git
            .collect_tree(folder.path(), &CollectOpts::default())
            .unwrap();
        let start = git.tree_of(&main).unwrap();
        let source = WorkspaceSource {
            base_sha: Some(&main),
            start_tree: Some(&start),
            ..WorkspaceSource::default()
        };
        let path = folder.path().to_str().unwrap();
        record_workspace_opened_with_tree(conn, "C00003", path, &source, Fake.now()).unwrap();
        complete_workspace_fix_with_tree(conn, "C00003", &tree, &[], None, &[], Fake.now())
            .unwrap();
    };
    let merged_note = || {
        let folder = tempdir().unwrap();
        git.archive_snapshot(MAIN_REF, folder.path(), None).unwrap();
        fs::read_to_string(folder.path().join("tests/e2e/note.txt")).ok()
    };

    let mut cards = parse_cards(CARDS).unwrap();
    cards[2].depends_on.push("B1".into());
    run(&mut conn, &cards);
    assert_eq!(card(&conn).state, "held");
    assert!(card(&conn).acceptance_ref.is_some());
    conn.execute(
        "UPDATE cards SET hold_kind = 'infra' WHERE id = 'C00003'",
        [],
    )
    .unwrap();
    hand_in(&mut conn, "one");
    run(&mut conn, &[]);
    assert_eq!(card(&conn).state, "merged", "{:?}", card(&conn).hold_reason);
    assert_eq!(merged_note().as_deref(), Some("one"));

    let undone = execute_undo_last_merge_with_check(
        &mut conn,
        &git.path,
        None,
        &FolderGuard::default(),
        "G1",
        "M3",
        Fake.now(),
        |_, _| Ok(true),
    )
    .unwrap();
    assert!(
        matches!(undone, UndoLastOutcome::Undone { .. }),
        "{undone:?}"
    );
    assert_eq!(card(&conn).hold_kind.as_deref(), Some("human_undo"));
    hand_in(&mut conn, "two");
    run(&mut conn, &[]);
    assert_eq!(card(&conn).state, "merged", "{:?}", card(&conn).hold_reason);
    assert_eq!(merged_note().as_deref(), Some("two"));
}

fn run_flow(late: bool) {
    let root = tempdir().unwrap();
    let (git, mut conn, base) = setup(root.path());
    let routes = [offering("one", "writer"), offering("two", "reviewer")];
    // The late flow applies a policy whose default rubric holds `x\n`: the judge reads it and
    // each verdict records its version, what `ControlConfig::rubric_version` gives it. The
    // other flow applies none, and its verdicts record `default`.
    let rubric = if late {
        let files = BTreeMap::from([("rubrics/default.md".to_string(), "x\n".to_string())]);
        orch_store::write(&mut conn, |tx| {
            orch_store::policy::insert_policy_snapshot(tx, &bundle_hash(&files), &files, 1.0)
        })
        .unwrap();
        let digest: String = Sha256::digest(b"x\n")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("default@{}", &digest[..12])
    } else {
        "default".to_string()
    };
    let worktrees = tempdir().unwrap();
    let mut worker = CliWorker {
        adapter: Fake,
        worktrees: worktrees.path().to_owned(),
    };
    let mut checks = Checks::default();
    {
        let ports = Ports {
            worker: &mut worker,
            checker: &mut checks,
            judge: &mut Fake,
            clock: &Fake,
        };
        let mut engine =
            Engine::new(&mut conn, "R1", &git, &routes[..1], ports).with_verifiers(&routes[1..]);
        let mut cards = parse_cards(CARDS).unwrap();
        // The missing end-to-end card rejects the whole batch without using ids.
        let refused = engine.add_cards("G1", &cards[..2]).unwrap();
        assert!(!refused.ok());
        assert!(
            read::list_cards(engine.connection(), read::CardFilter::default())
                .unwrap()
                .is_empty()
        );
        if late {
            cards[2].depends_on.push("B1".into());
        }
        let plan = engine.add_cards("G1", &cards).unwrap();
        assert!(plan.ok(), "{:?}", plan.errors);
        for n in 0..32 {
            if !engine.tick().unwrap() {
                break;
            }
            assert!(n < 31, "engine did not become idle");
        }
    }

    assert_eq!(fs::read_dir(worktrees.path()).unwrap().count(), 0);
    assert_eq!(checks.late_red, late);
    let order = if late {
        ["T1", "B1", "E2E"]
    } else {
        ["T1", "E2E", "B1"]
    };
    assert_eq!(checks.attempts, order);
    assert_eq!(checks.merges, ["B1", "E2E"]);
    assert_eq!(read::get_goal(&conn, "G1").unwrap().unwrap().state, "done");
    assert_eq!(
        orch_store::v4::get_goal_v4_meta(&conn, "G1")
            .unwrap()
            .unwrap()
            .phase,
        "done"
    );
    let cards = read::list_cards(&conn, read::CardFilter::default()).unwrap();
    assert_eq!(cards.len(), 3);
    for card in &cards {
        assert_eq!(card.state, "merged", "{}", card.slug);
        let attempts = read::list_attempts_for_card(&conn, &card.id).unwrap();
        assert_eq!(attempts.len(), 1);
        let attempt = &attempts[0];
        assert_eq!(attempt.outcome.as_deref(), Some("succeeded"));
        assert_eq!(attempt.offering_id, routes[0].id);
        assert_eq!(attempt.served_model.as_deref(), Some("writer-1"));
        assert_eq!(
            (
                attempt.tokens_in,
                attempt.tokens_out,
                attempt.cache_read_tokens
            ),
            (11, 7, 3)
        );
        let mark = work::attempt_end_mark(&conn, &attempt.id).unwrap().unwrap();
        assert_eq!(mark["worker_status"], "done");
        let expected = match card.slug.as_str() {
            "T1" => TEST,
            "B1" => "calc.py",
            "E2E" => FLOW,
            _ => unreachable!(),
        };
        assert_eq!(mark["claims"]["done"], expected);
        assert_eq!(
            work::card_merged_at(&conn, &card.id).unwrap().is_some(),
            card.slug != "T1"
        );
        let verdict = work::latest_verdict_for_card(&conn, &card.id)
            .unwrap()
            .unwrap();
        assert_eq!(verdict.verdict, "PASS");
        assert_eq!(verdict.verifier_offering, routes[1].id);
        assert_eq!(verdict.served_model.as_deref(), Some("reviewer-1"));
        // The alias may point at another model later.
        let asked = read::kv_get(&conn, &format!("verdict:{}:verifier", verdict.id)).unwrap();
        assert_eq!(
            asked,
            Some(serde_json::json!({
                "model_vendor": routes[1].model_vendor, "model": routes[1].model,
            }))
        );
        assert_eq!(verdict.diversity, "cross_vendor");
        assert_eq!(verdict.rubric_version, rubric);
    }
    for (card, path, body) in [(&cards[0], TEST, MUL), (&cards[2], FLOW, COMBINED)] {
        let pin = format!("refs/orch/acceptance/{}", card.id);
        assert_eq!(card.acceptance_ref.as_ref(), Some(&pin));
        assert!(git.ref_value(&pin).unwrap().is_some());
        assert_eq!(
            card.acceptance_hashes,
            [(
                path.into(),
                Sha256::digest(body)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            )]
        );
    }

    // Exactly two commits. T1 rides with B1 and E2E lands last.
    assert_eq!(git.rev_parse("refs/heads/main~2").unwrap(), base);
    let build = git.rev_parse("refs/heads/main~1").unwrap();
    assert_eq!(git.ls_tree(&build).unwrap().len(), 3);
    // Each commit names the verdict its change was judged with, the end-to-end card's too.
    for (rev, card) in [(build.as_str(), &cards[1]), (MAIN_REF, &cards[2])] {
        let verdict = work::latest_verdict_for_card(&conn, &card.id)
            .unwrap()
            .unwrap();
        let log = git
            .run(&["log", "-1", "--format=%B", rev], Run::default())
            .unwrap();
        let message = String::from_utf8(log.stdout).unwrap();
        assert!(
            message.contains(&format!("Orch-Verdict: {}\n", verdict.id)),
            "{message}"
        );
    }
    for rev in [build.as_str(), MAIN_REF] {
        run_suite(&git, rev, "tests/acceptance", false);
    }
    run_suite(&git, MAIN_REF, "tests/e2e", false);
}

#[test]
fn suite_report_rejects_skipped_unittest_output() {
    let ok = ".\n----------------------------------------------------------------------\nRan 1 test in 0.001s\n\nOK\n";
    let skipped = "s\n----------------------------------------------------------------------\nRan 1 test in 0.001s\n\nOK (skipped=1)\n";
    let failed = "F\n----------------------------------------------------------------------\nRan 1 test in 0.001s\n\nFAILED (failures=1)\n";

    assert!(suite_report_matches(true, ok, false));
    assert!(!suite_report_matches(true, skipped, false));
    assert!(!suite_report_matches(false, ok, false));
    assert!(suite_report_matches(false, failed, true));
    assert!(!suite_report_matches(true, failed, true));
}
