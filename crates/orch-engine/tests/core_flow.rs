//! The acceptance/build pair of tests/e2e/test_e2e_flow.py, plus the goal's required
//! end-to-end card. Only the Rust test executable acts as a worker or judge.

use std::{env, fs, path::Path, process::Command};

use orch_engine::{
    cards::parse_cards,
    gitops::{Canonical, CollectOpts, Git, GitOptions, Run},
    manager::{Engine, ports::*},
    mergeq::MAIN_REF,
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
    let (path, body) = match env::var("FLOW_CARD").unwrap().as_str() {
        "T1" => (TEST, MUL),
        "B1" => {
            // The implementation worker must already see the exact pinned test.
            assert_eq!(fs::read_to_string(TEST).unwrap(), MUL);
            ("calc.py", AFTER)
        }
        "E2E" => (FLOW, COMBINED),
        other => panic!("unexpected card {other}"),
    };
    match role {
        "worker" => {
            assert!(Path::new(".git").is_dir());
            if path != FLOW {
                assert_eq!(fs::read_to_string("calc.py").unwrap(), BEFORE);
            }
            if path != "calc.py" {
                fs::create_dir_all(Path::new(path).parent().unwrap()).unwrap();
            }
            fs::write(path, body).unwrap();
            println!("reply writer-1");
        }
        "judge" => {
            assert!(!Path::new(".git").exists());
            assert_eq!(fs::read_to_string(path).unwrap(), body);
            println!("reply PASS reviewer-1");
        }
        other => panic!("unexpected role {other}"),
    }
}

fn invoke(dir: &Path, role: &str, slug: &str) -> String {
    let out = Command::new(env::current_exe().unwrap())
        .args(["--exact", "core_flow", "--nocapture"])
        .current_dir(dir)
        .env_clear()
        .env("ORCH_TEST_FLOW_ROLE", role)
        .env("FLOW_CARD", slug)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{role} {slug}: {}",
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

impl Worker for Fake {
    fn run(&mut self, job: Work<'_>) -> WorkResult {
        assert_eq!(job.offering.model, "writer");
        let dir = tempdir().unwrap();
        job.git
            .materialize(job.start_tree, dir.path(), "work", None)
            .unwrap();
        let model = invoke(dir.path(), "worker", &job.card.spec.slug);
        let opts = CollectOpts {
            base_tree: Some(job.start_tree),
            ..CollectOpts::default()
        };
        let tree = job.git.collect_tree(dir.path(), &opts).unwrap();
        WorkResult::Succeeded {
            tree,
            served_model: Some(model),
        }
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
        let reply = invoke(dir.path(), "judge", &job.card.spec.slug);
        let (decision, model) = reply.split_once(' ').unwrap();
        Verdict {
            pass: decision == "PASS",
            served_model: Some(model.into()),
        }
    }
}

// The fixture uses unittest cases so the same tests run without a pytest installation.
fn run_suite(repo: &Canonical, tree: &str, suite: &str, red: bool) {
    let dir = tempdir().unwrap();
    repo.archive_snapshot(tree, dir.path(), None).unwrap();
    let out = Command::new("python3")
        .env_clear()
        .env("PATH", env::var_os("PATH").unwrap())
        .args(["-B", "-S", "-m", "unittest", "discover", "-s", suite])
        .current_dir(dir.path())
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&out.stderr);
    assert!(report.contains("Ran 1 test"), "{report}");
    if red {
        assert!(
            !out.status.success() && report.contains("FAILED (failures=1)"),
            "{report}"
        );
    } else {
        assert!(out.status.success(), "{report}");
    }
}

#[derive(Default)]
struct Checks {
    attempts: Vec<String>,
    merges: Vec<String>,
    late_red: bool,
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

fn run_flow(late: bool) {
    let root = tempdir().unwrap();
    let (git, mut conn, base) = setup(root.path());
    let routes = [offering("one", "writer"), offering("two", "reviewer")];
    let mut checks = Checks::default();
    {
        let ports = Ports {
            worker: &mut Fake,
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

    assert_eq!(checks.late_red, late);
    checks.attempts.sort();
    assert_eq!(checks.attempts, ["B1", "E2E", "T1"]);
    assert_eq!(checks.merges, ["B1", "E2E"]);
    assert_eq!(read::get_goal(&conn, "G1").unwrap().unwrap().state, "done");
    let cards = read::list_cards(&conn, read::CardFilter::default()).unwrap();
    assert_eq!(cards.len(), 3);
    for card in &cards {
        assert_eq!(card.state, "merged", "{}", card.slug);
        let attempts = read::list_attempts_for_card(&conn, &card.id).unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].outcome.as_deref(), Some("succeeded"));
        assert_eq!(attempts[0].offering_id, routes[0].id);
        assert_eq!(attempts[0].served_model.as_deref(), Some("writer-1"));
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
        assert_eq!(verdict.diversity, "cross_vendor");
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
    assert_eq!(git.ls_tree(&build).unwrap().len(), 2);
    for rev in [build.as_str(), MAIN_REF] {
        run_suite(&git, rev, "tests/acceptance", false);
    }
    run_suite(&git, MAIN_REF, "tests/e2e", false);
}
