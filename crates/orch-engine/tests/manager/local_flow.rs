//! Synthetic worker and judge around real Git, local pytest and JUnit.
use std::fs;
use std::path::Path;

use orch_engine::criteria::{DoneCriterion, Expect};
use orch_engine::manager::ports::{FixDelta, LiveJudge};
use orch_engine::manager::runtime::{Finish, check_local, finish_once, worker_with_environment};
use orch_engine::problem_codes::{
    JUDGE_DIFF_UNREAD, JUDGE_FIX_ON_FIXED_PATHS, JUDGE_FIX_OUTSIDE_OWNS, JUDGE_PASS_WITH_HIGH,
};
use orch_harness::event::Problem;
use serde_json::Value;

use super::*;
use crate::test_program::install;

const CRITIC: &str = "claude.claude_plan.critic.none";

fn attempt(f: &Registered, card: &str) -> String {
    read::list_attempts_for_card(&f.conn, card)
        .unwrap()
        .pop()
        .unwrap()
        .id
}

fn finish(
    f: &Registered,
    python: &Path,
    id: &str,
    judge: &mut dyn LiveJudge,
) -> Result<Turn, Error> {
    finish_once(
        &f.paths,
        "R1",
        id,
        &attempt(f, id),
        python,
        Finish {
            expected_verifier: CRITIC,
            judge,
            measure: &mut available,
        },
    )
}

fn local_worker(f: &Registered, python: &Path, id: &str, action: Action) -> Result<Turn, Error> {
    worker_with_environment(
        &f.paths,
        "R1",
        id,
        WRITER,
        Some(python),
        &mut available,
        |_| {
            Ok(Some(Fake {
                calls: &f.calls,
                action,
            }))
        },
    )
}

pub(super) struct ReviewScript {
    pub(super) calls: usize,
    pub(super) verdict: Option<bool>,
}

impl LiveJudge for ReviewScript {
    fn try_judge(&mut self, job: Review<'_>, summary: &str) -> Result<Verdict, WorkerFailure> {
        self.calls += 1;
        assert_eq!(job.offering.id, CRITIC);
        assert!(!job.diff.is_empty());
        assert!(summary.contains("passed"));
        assert_eq!(job.rubric, RUBRIC);
        if job.card.spec.kind == CardKind::Build {
            assert!(!String::from_utf8_lossy(job.diff).contains("test_calc.py"));
        }
        let value = if self.verdict.ok_or(WorkerFailure::Transient)? {
            VerdictValue::Pass
        } else {
            VerdictValue::Fail
        };
        Ok(Verdict::new(value, Some("other-model".into())))
    }

    fn details(&self) -> (Vec<serde_json::Value>, Vec<String>) {
        if self.verdict == Some(false) {
            let finding = serde_json::json!({"text":"add ignores b","severity":"high"});
            (vec![finding], vec!["test_calc.py::test_add".into()])
        } else {
            (Vec::new(), Vec::new())
        }
    }

    // A run with no verdict stands for a transport failure before the CLI started (no
    // seat), so it spent nothing and has no ledger row.
    fn spend(&self) -> Option<orch_engine::manager::cli::Usage> {
        self.verdict.map(|_| review_usage())
    }
}

fn review_usage() -> orch_engine::manager::cli::Usage {
    orch_engine::manager::cli::Usage {
        served_model: Some("other-model".into()),
        input: 30,
        output: 4,
        cache_read: 0,
        cache_write: 0,
        usd_micros: None,
        past_limit: None,
    }
}

/// Keeps the rubric it was given and never answers.
struct Reads(String);

impl LiveJudge for Reads {
    fn try_judge(&mut self, job: Review<'_>, _summary: &str) -> Result<Verdict, WorkerFailure> {
        job.rubric.clone_into(&mut self.0);
        Err(WorkerFailure::Transient)
    }
}

/// A verifier that answered with a decision the engine refused (one that does not parse).
struct Refused(usize);

impl LiveJudge for Refused {
    fn try_judge(&mut self, _: Review<'_>, _: &str) -> Result<Verdict, WorkerFailure> {
        self.0 += 1;
        Err(WorkerFailure::Transient)
    }

    fn spend(&self) -> Option<orch_engine::manager::cli::Usage> {
        Some(review_usage())
    }
}

/// A verifier whose CLI started and failed without an answer: it spent 0 tokens.
struct Silent(usize);

impl LiveJudge for Silent {
    fn try_judge(&mut self, _: Review<'_>, _: &str) -> Result<Verdict, WorkerFailure> {
        self.0 += 1;
        Err(WorkerFailure::Transient)
    }

    fn spend(&self) -> Option<orch_engine::manager::cli::Usage> {
        Some(orch_engine::manager::cli::Usage::default())
    }
}

/// A verifier whose adapter refused its turn after the CLI reported usage (this input,
/// 20 cached and 30 output tokens), as a Codex run whose rollout lacks turn_context
/// (#142). The real `blind::run_measured` takes it.
struct Measured(u64, Option<orch_engine::manager::cli::Usage>);

impl LiveJudge for Measured {
    fn try_judge(&mut self, job: Review<'_>, summary: &str) -> Result<Verdict, WorkerFailure> {
        use orch_engine::manager::cli::{Failure, Usage, Workspace};
        let workspace = Workspace {
            rule_names: &[],
            root_rule_names: &[],
            refuse_links_into: Vec::new(),
        };
        let spent = Usage {
            input: self.0,
            cache_read: 20,
            output: 30,
            ..Usage::default()
        };
        let refused = Failure::Spent(Box::new(Failure::Infra(WorkerFailure::Drift)), spent);
        let (result, usage) =
            orch_engine::manager::blind::run_measured(job, summary, &workspace, |_| Err(refused));
        self.1 = usage;
        result.map(|(verdict, _)| verdict)
    }

    fn spend(&self) -> Option<orch_engine::manager::cli::Usage> {
        self.1.clone()
    }
}

/// The person pauses the queue while the verifier works.
struct PausedMeanwhile(ReviewScript, orch_store::Connection);

impl LiveJudge for PausedMeanwhile {
    fn try_judge(&mut self, job: Review<'_>, summary: &str) -> Result<Verdict, WorkerFailure> {
        let changed = orch_store::write(&mut self.1, |tx| {
            Ok(orch_engine::control::pause(tx, 5.0).unwrap())
        });
        assert!(changed.unwrap());
        self.0.try_judge(job, summary)
    }

    fn details(&self) -> (Vec<serde_json::Value>, Vec<String>) {
        self.0.details()
    }

    fn spend(&self) -> Option<orch_engine::manager::cli::Usage> {
        self.0.spend()
    }
}

fn judge_runs(f: &Registered) -> Vec<(String, i64)> {
    f.conn
        .prepare("SELECT offering_id, tokens_in FROM ledger WHERE role_tag = 'verify'")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn criterion() -> DoneCriterion {
    DoneCriterion {
        runner: "pytest".into(),
        argv: vec!["pytest".into(), "test_calc.py".into()],
        expect: Expect {
            tests_min: 1,
            failed: 0,
            skipped: 0,
        },
    }
}

pub(super) fn pair() -> Registered {
    pair_with("test_calc.py")
}

/// [`pair`] with this file for its tests.
fn pair_with(file: &str) -> Registered {
    let mut criterion = criterion();
    criterion.argv[1] = file.into();
    let mut test = CardSpec::new(CARD, CardKind::Test, "Addition test", "Specify addition");
    test.owns_paths = vec![file.into()];
    test.done_criteria.push(criterion.clone());
    let mut build = CardSpec::new(SIBLING, CardKind::Build, "Addition", "Implement addition");
    build.size_planned = Size::Standard;
    build.owns_paths = vec!["calc.py".into()];
    build.acceptance = Some(Acceptance {
        card: CARD.into(),
        paths: test.owns_paths.clone(),
        test_ids: vec![format!("{file}::test_add")],
    });
    build.done_criteria.push(criterion);
    let f = Registered::with_cards(test, build);
    let base = one_file(&f.git, "calc.py", b"def add(a, b):\n    return 0\n");
    f.git
        .set_ref(MAIN, &f.git.commit_for_tree(&base, None).unwrap())
        .unwrap();
    f.conn
        .execute("UPDATE r2_places SET preflight_ok=0", [])
        .unwrap();
    f
}

pub(super) const TEST: &str =
    "from calc import add\n\ndef test_add():\n    assert add(2, 3) == 5\n";

#[test]
fn red_pin_build_acceptance_and_exact_candidate_recheck_reach_main() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = pair();
    let mut judge = ReviewScript {
        calls: 0,
        verdict: Some(true),
    };
    let start = f.git.rev_parse(MAIN).unwrap();
    assert_eq!(
        local_worker(
            &f,
            &python,
            CARD,
            Action::Change("test_calc.py", TEST, false)
        )
        .unwrap(),
        Turn::Checking
    );
    assert_eq!(finish(&f, &python, CARD, &mut judge).unwrap(), Turn::Pinned);
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), start);
    assert_eq!(finish(&f, &python, CARD, &mut judge).unwrap(), Turn::Idle);
    let code = "def add(a, b):\n    return a + b\n";
    assert_eq!(
        local_worker(&f, &python, SIBLING, Action::Change("calc.py", code, false)).unwrap(),
        Turn::Checking
    );
    let build = attempt(&f, SIBLING);
    assert_eq!(
        check_local(&f.paths, "R1", SIBLING, &build, &python).unwrap(),
        Turn::Judging
    );
    assert_eq!(
        finish(&f, &python, SIBLING, &mut judge).unwrap(),
        Turn::Merged
    );
    let merged = f.git.rev_parse(MAIN).unwrap();
    assert_ne!(merged, start);
    assert_eq!(f.git.rev_parse(&format!("{merged}^")).unwrap(), start);
    for (name, expected) in [("test_calc.py", TEST), ("calc.py", code)] {
        let blob = f
            .git
            .run(&["show", &format!("main:{name}")], Run::default())
            .unwrap();
        assert_eq!(blob.stdout, expected.as_bytes());
    }
    assert_eq!(
        finish(&f, &python, SIBLING, &mut judge).unwrap(),
        Turn::Idle
    );
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), merged);
    assert_eq!(f.calls.get(), 2);
    assert_eq!(judge.calls, 2);
    assert_eq!(f.records(), 2);
    // Main did not move since the attempt's own PASS, so the merge recheck
    // reuses it instead of running the same inputs again (DN-13).
    let checked_tree: String = f.conn.query_row(
        "SELECT tree FROM check_results WHERE purpose='attempt' AND attempt_id=? AND outcome='pass'",
        [&build], |r| r.get(0)
    ).unwrap();
    assert_eq!(checked_tree, f.git.tree_of(&merged).unwrap());
    // Each check keeps what ran in it, which the briefing names (DESIGN.md §27.10).
    let ran = |card: &str| -> String {
        f.conn
            .query_row(
                "SELECT report ->> '$.ran' FROM check_results WHERE card_id=? AND outcome='pass'",
                [card],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(ran(CARD), r#"["nonexec","red_check"]"#);
    assert_eq!(ran(SIBLING), r#"["nonexec","acceptance"]"#);
    assert_eq!(rechecks(&f), 0);
    assert_eq!(reused(&f), vec![build]);
    assert_eq!(
        read::get_goal(&f.conn, "G1").unwrap().unwrap().state,
        "done"
    );
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
}

/// A second test card and build of the same goal, added once the first pair can merge.
fn second_pair(f: &mut Registered, ids: &[&str]) {
    let mut criterion = criterion();
    criterion.argv[1] = "test_more.py".into();
    criterion.expect.tests_min = i64::try_from(ids.len()).unwrap();
    let mut test = CardSpec::new("C00003", CardKind::Test, "More tests", "Specify more");
    test.size_planned = Size::Standard;
    test.owns_paths = vec!["test_more.py".into()];
    test.done_criteria.push(criterion.clone());
    let mut build = CardSpec::new("C00004", CardKind::Build, "More", "Implement more");
    build.size_planned = Size::Standard;
    build.owns_paths = vec!["more.py".into()];
    build.acceptance = Some(Acceptance {
        card: "C00003".into(),
        paths: test.owns_paths.clone(),
        test_ids: ids.iter().map(|id| format!("test_more.py::{id}")).collect(),
    });
    build.done_criteria.push(criterion);
    orch_store::write(&mut f.conn, |tx| {
        for (id, spec) in [("C00003", &test), ("C00004", &build)] {
            work::insert_cards(
                tx,
                &[work::NewCard {
                    id,
                    goal_id: "G1",
                    repo_id: "R1",
                    lineage_id: "L1",
                    slug: &spec.slug,
                    kind: kind_str(spec.kind),
                    spec: &spec_to_value(spec),
                    depends_on: &spec.depends_on,
                    state: "waiting",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: None,
                    hold_kind: None,
                    created_at: None,
                }],
                Fixed.now(),
            )?;
        }
        Ok(())
    })
    .unwrap();
}

/// The first build of the goal merges, then a test card asks for `tests`. Returns how its
/// check ended.
fn a_test_card_after_a_merged_build(python: &Path, ids: &[&str], tests: &'static str) -> Turn {
    let mut f = pair();
    second_pair(&mut f, ids);
    let mut judge = ReviewScript {
        calls: 0,
        verdict: Some(true),
    };
    let code = "def add(a, b):\n    return a + b\n";
    for (card, file, content, end) in [
        (CARD, "test_calc.py", TEST, Turn::Pinned),
        (SIBLING, "calc.py", code, Turn::Merged),
    ] {
        assert_eq!(
            local_worker(&f, python, card, Action::Change(file, content, false)).unwrap(),
            Turn::Checking
        );
        assert_eq!(finish(&f, python, card, &mut judge).unwrap(), end);
    }
    assert_eq!(
        local_worker(
            &f,
            python,
            "C00003",
            Action::Change("test_more.py", tests, false)
        )
        .unwrap(),
        Turn::Checking
    );
    let id = attempt(&f, "C00003");
    check_local(&f.paths, "R1", "C00003", &id, python).unwrap()
}

#[test]
fn a_test_an_earlier_build_of_the_goal_already_satisfies_does_not_fail_the_red_check() {
    let Some(python) = pytest::python() else {
        return;
    };
    // `test_sum` passes since the first build merged and fails without it. `test_twice` is
    // what the second build has to make pass.
    let mixed = "def test_sum():\n    from calc import add\n    assert add(1, 1) == 2\n\n\
                 def test_twice():\n    from more import twice\n    assert twice(2) == 4\n";
    assert_eq!(
        a_test_card_after_a_merged_build(&python, &["test_sum", "test_twice"], mixed),
        Turn::Judging
    );
    // A test that passes with and without the build asserts nothing.
    let vacuous = "def test_sum():\n    assert True\n\n\
                   def test_twice():\n    from more import twice\n    assert twice(2) == 4\n";
    assert_ne!(
        a_test_card_after_a_merged_build(&python, &["test_sum", "test_twice"], vacuous),
        Turn::Judging
    );
    // With every test passing already, nothing is left for the second build.
    let done = "def test_sum():\n    from calc import add\n    assert add(1, 1) == 2\n";
    assert_ne!(
        a_test_card_after_a_merged_build(&python, &["test_sum"], done),
        Turn::Judging
    );
}

/// A pause lets what already runs finish (§11.2), so the verdict that was paid for stays.
#[test]
fn a_pause_during_a_review_keeps_its_verdict_and_merges_nothing() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let start = f.git.rev_parse(MAIN).unwrap();
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    let script = ReviewScript {
        calls: 0,
        verdict: Some(true),
    };
    let mut judge = PausedMeanwhile(script, orch_store::open(f.paths.db()).unwrap());
    let _ = finish(&f, &python, CARD, &mut judge);
    assert_eq!(judge.0.calls, 1);
    assert!(
        work::latest_verdict_for_card(&f.conn, CARD)
            .unwrap()
            .is_some()
    );
    assert_ne!(
        read::get_card(&f.conn, CARD).unwrap().unwrap().state,
        "judging"
    );
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), start, "nothing merges");
}

#[test]
fn the_judge_of_a_bug_fix_is_told_to_refuse_a_patch_over_the_symptom() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    let mut judge = Reads(String::new());
    assert!(finish(&f, &python, CARD, &mut judge).is_err());
    assert_eq!(judge.0, RUBRIC);
    f.conn
        .execute("UPDATE goals SET playbook = 'bugfix'", [])
        .unwrap();
    assert!(finish(&f, &python, CARD, &mut judge).is_err());
    let added = judge.0.strip_prefix(RUBRIC).unwrap();
    assert!(added.contains("증상"), "{added}");
}

#[test]
fn verifier_transport_failure_is_retryable_and_a_real_rejection_strikes_once() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let start = f.git.rev_parse(MAIN).unwrap();
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    let mut judge = ReviewScript {
        calls: 0,
        verdict: None,
    };
    assert!(finish(&f, &python, CARD, &mut judge).is_err());
    assert_eq!(judge.calls, 1);
    assert_eq!(
        read::get_card(&f.conn, CARD).unwrap().unwrap().state,
        "judging"
    );
    assert!(
        work::latest_verdict_for_card(&f.conn, CARD)
            .unwrap()
            .is_none()
    );
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    judge.verdict = Some(false);
    assert_eq!(finish(&f, &python, CARD, &mut judge).unwrap(), Turn::Retry);
    // control/schema.py `rubric_version`: the rubric's name and digest.
    let digest: String = Sha256::digest(RUBRIC.as_bytes())
        .iter()
        .take(6)
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        work::latest_verdict_for_card(&f.conn, CARD)
            .unwrap()
            .unwrap()
            .rubric_version,
        format!("default@{digest}")
    );
    assert_eq!(finish(&f, &python, CARD, &mut judge).unwrap(), Turn::Idle);
    assert_eq!(work::open_strikes(&f.conn, "L1").unwrap().len(), 1);
    // The rejection's findings wait in the handoff for the next attempt (§10).
    let h = read::kv_get(&f.conn, &format!("card:{CARD}:handoff"))
        .unwrap()
        .unwrap();
    assert_eq!(h["last_verdict"]["verdict"], "FAIL");
    assert_eq!(
        h["last_verdict"]["findings"],
        serde_json::json!(["add ignores b"])
    );
    assert_eq!(h["last_outcome"]["outcome"], "verifier_fail");
    // §12: each verifier run whose CLI started has a ledger row; the first run never started.
    assert_eq!(judge_runs(&f), vec![(CRITIC.to_owned(), 30)]);
    // It counts in the verify share of the goal whose card it judged (§27.3).
    let spent = orch_store::v4::ledger_tokens_by_role(&f.conn, "G1").unwrap();
    assert!(spent[&Some("verify".to_owned())] >= 30, "{spent:?}");
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), start);
    assert_eq!(judge.calls, 2);
    assert_eq!(f.calls.get(), 1);
}

#[test]
fn main_full_test_baseline_is_measured_once_and_then_read_from_the_store() {
    let Some(python) = pytest::python() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("pytest_runs");
    let wrapper = dir.path().join("python3");
    install(
        &wrapper,
        &format!(
            "#!/bin/sh\ncase \" $* \" in *' -m pytest -q '*) echo run >> '{}';; esac\nexec '{}' \"$@\"\n",
            log.display(),
            python.display()
        ),
    );
    let runs = || fs::read_to_string(&log).map_or(0, |s| s.lines().count());
    // Only the suite's own runs count. The preflight runs pytest with `-qs`, and a parallel
    // test run repeats it whenever other tests have filled the probe cache meanwhile.
    for (args, counted) in [
        (&["-B", "-m", "pytest", "-qs", "--version"][..], 0),
        (&["-B", "-m", "pytest", "-q", "--version"][..], 1),
    ] {
        let out = std::process::Command::new(&wrapper)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        assert_eq!(runs(), counted, "{args:?}");
    }
    let mut f = pair();
    orch_store::write(&mut f.conn, |tx| {
        kv_set(
            tx,
            "repo:R1:full_test",
            &json!({"runner":"pytest","argv":["pytest","-q"]}),
            Fixed.now(),
        )
    })
    .unwrap();
    let mut judge = ReviewScript {
        calls: 0,
        verdict: Some(true),
    };
    assert_eq!(
        local_worker(
            &f,
            &wrapper,
            CARD,
            Action::Change("test_calc.py", TEST, false)
        )
        .unwrap(),
        Turn::Checking
    );
    assert_eq!(
        finish(&f, &wrapper, CARD, &mut judge).unwrap(),
        Turn::Pinned
    );
    // The first dispatch measured main's full suite and stored it (DN-13).
    let stored: (String, String) = f
        .conn
        .query_row(
            "SELECT tree, outcome FROM check_results WHERE purpose='baseline'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(stored.0, f.git.tree_of(MAIN).unwrap());
    assert_eq!(stored.1, "pass");
    let before = runs();
    let code = "def add(a, b):\n    return a + b\n";
    assert_eq!(
        local_worker(
            &f,
            &wrapper,
            SIBLING,
            Action::Change("calc.py", code, false)
        )
        .unwrap(),
        Turn::Checking
    );
    // The next dispatch on the same main reads it instead of running it.
    assert_eq!(runs(), before);
    let build = attempt(&f, SIBLING);
    assert_eq!(
        check_local(&f.paths, "R1", SIBLING, &build, &wrapper).unwrap(),
        Turn::Judging
    );
    // The check reads main's side from the store too: only the candidate ran.
    assert_eq!(runs(), before + 1);
}

#[test]
fn empty_main_is_a_usable_pytest_baseline_and_a_forged_pin_target_is_rejected() {
    let Some(python) = pytest::python() else {
        return;
    };
    let mut f = pair();
    orch_store::write(&mut f.conn, |tx| {
        kv_set(
            tx,
            "repo:R1:full_test",
            &json!({"runner":"pytest","argv":["pytest","-q"]}),
            Fixed.now(),
        )
    })
    .unwrap();
    assert_eq!(
        local_worker(
            &f,
            &python,
            CARD,
            Action::Change("test_calc.py", TEST, false)
        )
        .unwrap(),
        Turn::Checking
    );
    assert_eq!(
        check_local(&f.paths, "R1", CARD, &attempt(&f, CARD), &python).unwrap(),
        Turn::Judging
    );
    let head = f.git.rev_parse(MAIN).unwrap();
    let tree = f.git.tree_of(&head).unwrap();
    let target = json!({"tree":tree,"head":head,"from_tree":tree,"patch_id":"","attempt_id":attempt(&f,CARD)});
    orch_store::write(&mut f.conn, |tx| {
        kv_set(tx, "card:C00001:judge_target", &target, Fixed.now())
    })
    .unwrap();
    let mut judge = ReviewScript {
        calls: 0,
        verdict: Some(true),
    };
    assert!(finish(&f, &python, CARD, &mut judge).is_err());
    assert_eq!(judge.calls, 0);
    assert!(
        read::get_card(&f.conn, CARD)
            .unwrap()
            .unwrap()
            .acceptance_ref
            .is_none()
    );
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), head);
}

#[test]
fn stale_check_and_wrong_offering_do_not_authorize_review() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let mut judge = ReviewScript {
        calls: 0,
        verdict: Some(true),
    };
    let before = f.git.rev_parse(MAIN).unwrap();
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    let id = attempt(&f, CARD);
    assert_eq!(
        finish_once(
            &f.paths,
            "R1",
            CARD,
            &id,
            &python,
            Finish {
                expected_verifier: WRITER,
                judge: &mut judge,
                measure: &mut available
            }
        )
        .unwrap(),
        Turn::Judging
    );
    // Change the applied policy between commands without changing the
    // worker tree, verifier route or the stored check result.
    apply_policy(&f.conn, "[memory]\nmode='normal'\n", 2);
    assert_eq!(
        finish(&f, &python, CARD, &mut judge).unwrap(),
        Turn::Checking
    );
    assert_eq!(judge.calls, 0);
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), before);
    assert_eq!(finish(&f, &python, CARD, &mut judge).unwrap(), Turn::Merged);
    assert_eq!(judge.calls, 1);
    assert_ne!(f.git.rev_parse(MAIN).unwrap(), before);
}

#[test]
fn a_flaky_pass_still_authorizes_its_own_review() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let mut judge = ReviewScript {
        calls: 0,
        verdict: Some(true),
    };
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    let id = attempt(&f, CARD);
    assert_eq!(
        finish_once(
            &f.paths,
            "R1",
            CARD,
            &id,
            &python,
            Finish {
                expected_verifier: WRITER,
                judge: &mut judge,
                measure: &mut available
            }
        )
        .unwrap(),
        Turn::Judging
    );
    // The check passed after a test flipped on a rerun (r2places FLAKY).
    let changed = f
        .conn
        .execute(
            "UPDATE check_results SET outcome='flaky' WHERE purpose='attempt' AND attempt_id=?",
            [&id],
        )
        .unwrap();
    assert_eq!(changed, 1);
    assert_eq!(finish(&f, &python, CARD, &mut judge).unwrap(), Turn::Merged);
    assert_eq!(judge.calls, 1);
    // A flaky pass is never reused: the merge ran its own recheck.
    assert_eq!(rechecks(&f), 1);
    assert!(reused(&f).is_empty());
}

#[test]
fn an_earlier_recheck_pass_is_reused_only_from_the_same_from_tree() {
    let Some(python) = pytest::python() else {
        return;
    };
    for same_from in [true, false] {
        let f = Registered::new();
        let mut judge = ReviewScript {
            calls: 0,
            verdict: Some(true),
        };
        assert_eq!(f.dispatch().unwrap(), Turn::Checking);
        let id = attempt(&f, CARD);
        assert_eq!(
            finish_once(
                &f.paths,
                "R1",
                CARD,
                &id,
                &python,
                Finish {
                    expected_verifier: WRITER,
                    judge: &mut judge,
                    measure: &mut available
                }
            )
            .unwrap(),
            Turn::Judging
        );
        // The attempt's own pass is flaky, so only an earlier recheck of
        // this tree and key could stand in for the merge recheck.
        let from = if same_from { "from_tree" } else { "'0'" };
        let copied = f
            .conn
            .execute(
                &format!(
                    "INSERT INTO check_results (repo_id, purpose, from_tree, tree, config_key,
                     outcome, report, card_id, attempt_id, checked_at)
                     SELECT repo_id, 'recheck', {from}, tree, config_key, 'pass', report,
                     card_id, attempt_id, checked_at FROM check_results
                     WHERE purpose='attempt' AND attempt_id=?"
                ),
                [&id],
            )
            .unwrap();
        assert_eq!(copied, 1);
        f.conn
            .execute(
                "UPDATE check_results SET outcome='flaky' WHERE purpose='attempt' AND attempt_id=?",
                [&id],
            )
            .unwrap();
        assert_eq!(finish(&f, &python, CARD, &mut judge).unwrap(), Turn::Merged);
        if same_from {
            assert_eq!(rechecks(&f), 1);
            assert_eq!(reused(&f), vec![id]);
        } else {
            assert_eq!(rechecks(&f), 2);
            assert!(reused(&f).is_empty());
        }
    }
}

fn rechecks(f: &Registered) -> i64 {
    f.conn
        .query_row(
            "SELECT count(*) FROM check_results WHERE purpose='recheck'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

fn reused(f: &Registered) -> Vec<String> {
    let mut q = f
        .conn
        .prepare("SELECT payload FROM events WHERE kind='recheck_reused' ORDER BY n")
        .unwrap();
    q.query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|p| {
            let p: serde_json::Value = serde_json::from_str(&p.unwrap()).unwrap();
            p["from_attempt"].as_str().unwrap().to_owned()
        })
        .collect()
}

/// A verifier that gives its answers in turn and keeps the diffs it was shown.
#[derive(Default)]
struct Answers {
    next: std::collections::VecDeque<(VerdictValue, &'static [&'static str])>,
    diffs: Vec<String>,
    fixes: Vec<Option<FixDelta>>,
}

impl Answers {
    fn new(next: &[(VerdictValue, &'static [&'static str])]) -> Self {
        Self {
            next: next.iter().copied().collect(),
            ..Self::default()
        }
    }
}

fn note() -> Value {
    serde_json::json!({"text":"name the writer","severity":"medium","path":"notes.txt:1"})
}

impl LiveJudge for Answers {
    fn try_judge(&mut self, job: Review<'_>, _: &str) -> Result<Verdict, WorkerFailure> {
        self.diffs
            .push(String::from_utf8(job.diff.to_vec()).unwrap());
        self.fixes.push(job.fix.cloned());
        let (value, codes) = self.next.pop_front().expect("unexpected judgment");
        Ok(Verdict {
            problems: codes
                .iter()
                .map(|c| Problem::new(*c, "notes.txt"))
                .collect(),
            ..Verdict::new(value, Some("other-model".into()))
        })
    }

    fn details(&self) -> (Vec<Value>, Vec<String>) {
        (vec![note()], Vec::new())
    }
}

const CONDITIONAL: (VerdictValue, &[&str]) = (VerdictValue::PassConditional, &[]);

fn state(f: &Registered) -> String {
    read::get_card(&f.conn, CARD).unwrap().unwrap().state
}

#[test]
fn a_conditional_pass_gets_one_fix_that_is_judged_on_what_it_changed() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let mut judge = Answers::new(&[CONDITIONAL, (VerdictValue::Pass, &[])]);
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    assert_eq!(finish(&f, &python, CARD, &mut judge).unwrap(), Turn::Retry);
    let verdict = work::latest_verdict_for_card(&f.conn, CARD)
        .unwrap()
        .unwrap();
    assert_eq!(verdict.verdict, "PASS_CONDITIONAL");
    assert_eq!(verdict.findings, [note()]);
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());

    let fix = Action::Fix("notes.txt", "draft\n", "draft by Kim\n");
    assert_eq!(f.run(WRITER, fix, &mut available).unwrap(), Turn::Checking);
    assert_eq!(finish(&f, &python, CARD, &mut judge).unwrap(), Turn::Merged);
    assert!(judge.fixes[0].is_none());
    let delta = judge.fixes[1].as_ref().unwrap();
    assert_eq!(delta.changed, ["notes.txt"]);
    assert_eq!(delta.list.len(), 1);
    assert_eq!(delta.list[0]["id"], 1);
    assert_eq!(delta.list[0]["path"], "notes.txt:1");
    let diff = std::str::from_utf8(&delta.diff).unwrap();
    assert!(diff.contains("\n-draft\n+draft by Kim\n"), "{diff}");
    // The verdict itself is about the whole change.
    let verdict = work::latest_verdict_for_card(&f.conn, CARD)
        .unwrap()
        .unwrap();
    assert!(!judge.diffs[1].contains("\n-draft\n"));
    assert_eq!(
        verdict.content_id.as_deref(),
        Some(orch_engine::gitops::content_id(judge.diffs[1].as_bytes()).as_str())
    );
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
}

/// An outage does not use the one fix up: the next worker starts from the judged tree too, and
/// has the numbered findings.
#[test]
fn a_fix_an_outage_ended_is_made_again_from_the_same_list() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let mut judge = Answers::new(&[CONDITIONAL, (VerdictValue::Pass, &[])]);
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    assert_eq!(finish(&f, &python, CARD, &mut judge).unwrap(), Turn::Retry);
    let handoff = || {
        read::kv_get(&f.conn, &format!("card:{CARD}:handoff"))
            .unwrap()
            .unwrap()
    };
    let told = handoff();
    assert_eq!(
        f.run(WRITER, Action::Retry, &mut available).unwrap(),
        Turn::Retry
    );
    assert_eq!(handoff()["attempt"], 2);
    for name in ["fix_list", "last_verdict"] {
        assert_eq!(handoff()[name], told[name], "{name}");
    }
    let mut conn = Connection::open(f.paths.db()).unwrap();
    orch_store::write(&mut conn, |tx| {
        work::save_card_retry(tx, CARD, &work::CardRetry::default(), Fixed.now())
    })
    .unwrap();

    let fix = Action::Fix("notes.txt", "draft\n", "draft by Kim\n");
    assert_eq!(f.run(WRITER, fix, &mut available).unwrap(), Turn::Checking);
    assert_eq!(finish(&f, &python, CARD, &mut judge).unwrap(), Turn::Merged);
    assert_eq!(judge.fixes[1].as_ref().unwrap().list.len(), 1);
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
}

#[test]
fn a_fix_that_does_not_settle_the_findings_counts_once() {
    let Some(python) = pytest::python() else {
        return;
    };
    let settled = Action::Fix("notes.txt", "draft\n", "draft by Kim\n");
    let nothing = Action::Fix("notes.txt", "draft\n", "draft\n");
    let elsewhere = Action::Change("other.txt", "by Kim\n", false);
    for (fix, turn, judged) in [
        (settled, Turn::Checking, 2),
        (nothing, Turn::Retry, 1),
        (elsewhere, Turn::Checking, 1),
    ] {
        let f = Registered::new();
        let mut judge = Answers::new(&[CONDITIONAL, CONDITIONAL]);
        assert_eq!(f.dispatch().unwrap(), Turn::Checking);
        assert_eq!(finish(&f, &python, CARD, &mut judge).unwrap(), Turn::Retry);
        assert_eq!(f.run(WRITER, fix, &mut available).unwrap(), turn);
        if turn == Turn::Checking {
            assert_eq!(finish(&f, &python, CARD, &mut judge).unwrap(), Turn::Retry);
        }
        assert_eq!(judge.diffs.len(), judged);
        assert_eq!(work::open_strikes(&f.conn, "L1").unwrap().len(), 1);
        assert_eq!(state(&f), "ready");
    }
}

#[test]
fn a_conditional_pass_on_files_no_worker_may_change_holds_the_card() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let mut judge = Answers::new(&[(VerdictValue::PassConditional, &[JUDGE_FIX_ON_FIXED_PATHS])]);
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    assert_eq!(finish(&f, &python, CARD, &mut judge).unwrap(), Turn::Held);
    let hold = read::card_hold(&f.conn, CARD).unwrap().unwrap();
    assert_eq!(hold.kind.as_deref(), Some("card_problem"));
    assert_eq!(hold.facts.unwrap()["code"], JUDGE_FIX_ON_FIXED_PATHS);
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
}

#[test]
fn a_refused_answer_keeps_its_findings_and_the_second_one_holds_the_card() {
    let Some(python) = pytest::python() else {
        return;
    };
    for (code, kind) in [
        (&[JUDGE_DIFF_UNREAD], "infra"),
        (&[JUDGE_PASS_WITH_HIGH], "infra"),
        (&[JUDGE_FIX_OUTSIDE_OWNS], "card_problem"),
    ] {
        let mut f = Registered::new();
        let base = one_file(&f.git, "notes.txt", b"one\ntwo\nthree\n");
        f.git
            .set_ref(MAIN, &f.git.commit_for_tree(&base, None).unwrap())
            .unwrap();
        let change = Action::Change("notes.txt", "one\ntwo\nTHREE\n", false);
        assert_eq!(
            f.run(WRITER, change, &mut available).unwrap(),
            Turn::Checking
        );
        let mut judge = Answers::new(&[(VerdictValue::Error, code), (VerdictValue::Error, code)]);
        let _ = finish(&f, &python, CARD, &mut judge);
        assert_eq!(state(&f), "judging");
        let verdict = work::latest_verdict_for_card(&f.conn, CARD)
            .unwrap()
            .unwrap();
        assert_eq!(
            (verdict.verdict.as_str(), verdict.findings),
            ("ERROR", vec![note()])
        );

        // Another judge gets the change, not the one that just answered.
        let _ = finish(&f, &python, CARD, &mut judge);
        assert_eq!(judge.diffs.len(), 1);
        let retry = work::get_card_retry(&f.conn, CARD).unwrap().unwrap();
        assert!(retry.judge_excluded.contains_key(CRITIC));
        orch_store::write(&mut f.conn, |tx| {
            work::save_card_retry(tx, CARD, &work::CardRetry::default(), Fixed.now())
        })
        .unwrap();
        let _ = finish(&f, &python, CARD, &mut judge);
        let shown = judge.diffs[1].contains("\n two\n");
        assert!(judge.diffs[0].contains("\n two\n"));
        assert_eq!(shown, code[0] != JUDGE_DIFF_UNREAD, "{}", judge.diffs[1]);
        assert_eq!(state(&f), "held");
        let hold = read::card_hold(&f.conn, CARD).unwrap().unwrap();
        assert_eq!(hold.kind.as_deref(), Some(kind));
        assert_eq!(hold.facts.unwrap()["code"], code[0]);
        assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    }
}

/// A snapshot without the default rubric is not one `orch policy apply` writes: the policy
/// parser refuses it, so it gives no routes, before a worker starts or once one has finished.
/// No worker or judge is paid for, the card stays where it is and nothing counts.
#[test]
fn a_snapshot_without_the_default_rubric_gives_no_routes() {
    let unavailable = |turn: Result<Turn, Error>| {
        assert!(
            matches!(
                turn,
                Err(Error::Invalid("applied worker routes unavailable"))
            ),
            "{turn:?}"
        );
    };
    let f = Registered::new();
    let state = |f: &Registered| read::get_card(&f.conn, CARD).unwrap().unwrap().state;
    let before = state(&f);
    apply_files(&f.conn, "", 2, false);
    unavailable(f.dispatch());
    f.untouched();
    assert_eq!(state(&f), before);
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());

    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    apply_files(&f.conn, "", 2, false);
    let mut judge = Answers::default();
    unavailable(finish(&f, &python, CARD, &mut judge));
    assert!(judge.diffs.is_empty());
    assert_eq!(f.calls.get(), 1);
    assert_eq!(state(&f), "checking");
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    assert!(
        work::latest_verdict_for_card(&f.conn, CARD)
            .unwrap()
            .is_none()
    );
}

struct StopAtReview<'a>(&'a StatePaths);

impl LiveJudge for StopAtReview<'_> {
    fn try_judge(&mut self, _: Review<'_>, _: &str) -> Result<Verdict, WorkerFailure> {
        assert!(control::write_stop_file(&self.0.stop_request(), epoch_now()).unwrap());
        Ok(pass())
    }
}

#[test]
fn stop_during_review_drops_the_verdict_before_queue_or_merge() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let before = f.git.rev_parse(MAIN).unwrap();
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    assert_eq!(
        finish(&f, &python, CARD, &mut StopAtReview(&f.paths)).unwrap(),
        Turn::Judging
    );
    assert!(f.paths.stop_request().is_file());
    assert!(
        work::latest_verdict_for_card(&f.conn, CARD)
            .unwrap()
            .is_none()
    );
    assert!(work::list_queued_merges(&f.conn, "R1").unwrap().is_empty());
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), before);
}

#[test]
fn a_context_change_needs_a_second_named_turn_on_the_rebuilt_candidate() {
    let Some(python) = pytest::python() else {
        return;
    };
    let mut spec = chore(CARD);
    spec.context_files = vec!["shared.txt".to_owned()];
    let f = Registered::with_card(spec);
    let initial = one_file(&f.git, "shared.txt", b"original\n");
    let before = f.git.commit_for_tree(&initial, None).unwrap();
    f.git.set_ref(MAIN, &before).unwrap();
    let other = one_file(&f.git, "shared.txt", b"parallel\n");
    let newer = f.git.commit_for_tree(&other, Some(&before)).unwrap();
    let mut judge = Judges {
        results: [pass(), pass()].into(),
        concurrent_main: Some(newer.clone()),
        ..Judges::default()
    };
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    assert_eq!(
        finish(&f, &python, CARD, &mut judge).unwrap(),
        Turn::Judging
    );
    assert_eq!(judge.results.len(), 1);
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), newer);
    assert_eq!(finish(&f, &python, CARD, &mut judge).unwrap(), Turn::Merged);
    assert!(judge.results.is_empty());
    assert_eq!(f.git.rev_parse("refs/heads/main^").unwrap(), newer);
    assert_eq!(f.calls.get(), 1);
}

#[test]
fn a_refused_verifier_answer_still_has_its_ledger_row() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    let mut judge = Refused(0);
    assert!(finish(&f, &python, CARD, &mut judge).is_err());
    assert_eq!(judge.0, 1);
    assert_eq!(
        read::get_card(&f.conn, CARD).unwrap().unwrap().state,
        "judging"
    );
    assert!(
        work::latest_verdict_for_card(&f.conn, CARD)
            .unwrap()
            .is_none()
    );
    // No verdict, but the tokens the answer cost are in the ledger (§12).
    assert_eq!(judge_runs(&f), vec![(CRITIC.to_owned(), 30)]);
}

#[test]
fn a_verifier_turn_refused_after_it_reported_usage_has_one_row_per_run() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    let mut judge = Measured(100, None);
    for runs in 1..=2 {
        // A refusal (here any one, since this fixture has no admission to tell a
        // drift from a transient error): no verdict, still judging.
        assert!(finish(&f, &python, CARD, &mut judge).is_err());
        assert_eq!(
            read::get_card(&f.conn, CARD).unwrap().unwrap().state,
            "judging"
        );
        assert!(
            work::latest_verdict_for_card(&f.conn, CARD)
                .unwrap()
                .is_none()
        );
        // judging.py `_record_judge_run`: each started run has one row with the usage
        // its CLI reported; a retry adds its own and never writes the first again.
        assert_eq!(judge_runs(&f), vec![(CRITIC.to_owned(), 100); runs]);
    }
}

#[test]
fn a_refused_verifier_turn_keeps_the_largest_count_a_ledger_row_holds() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    // Team B's #146 review: a row stores each count as an i64, and finish_once skips a
    // spend it cannot store. The largest count still has its row; codex.rs measures no
    // count past it, so a started Codex run never reaches finish_once with one.
    let mut judge = Measured(i64::MAX.unsigned_abs(), None);
    assert!(finish(&f, &python, CARD, &mut judge).is_err());
    assert!(
        work::latest_verdict_for_card(&f.conn, CARD)
            .unwrap()
            .is_none()
    );
    assert_eq!(judge_runs(&f), vec![(CRITIC.to_owned(), i64::MAX)]);
}

#[test]
fn a_started_verifier_run_has_one_ledger_row_and_an_unstarted_one_none() {
    let Some(python) = pytest::python() else {
        return;
    };
    // Each judge run's row: offering, input tokens, other tokens, and whether it has a duration.
    let rows = |f: &Registered| -> Vec<(String, i64, i64, bool)> {
        f.conn
            .prepare(
                "SELECT offering_id, tokens_in, tokens_out + cache_read_tokens + cache_write_tokens,
                 duration_s IS NOT NULL FROM ledger WHERE role_tag = 'verify' ORDER BY id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let silent = (CRITIC.to_owned(), 0, 0, true);
    let f = Registered::new();
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    let mut unstarted = ReviewScript {
        calls: 0,
        verdict: None,
    };
    assert!(finish(&f, &python, CARD, &mut unstarted).is_err());
    assert!(rows(&f).is_empty());
    // judging.py `_record_judge_run`: a CLI that started and never answered still has one
    // 0-token row, with its duration, for each run.
    let mut judge = Silent(0);
    assert!(finish(&f, &python, CARD, &mut judge).is_err());
    assert_eq!(rows(&f), vec![silent.clone()]);
    assert!(finish(&f, &python, CARD, &mut judge).is_err());
    assert_eq!(judge.0, 2);
    assert_eq!(rows(&f), vec![silent.clone(); 2]);
    // An answer adds its own row only, and the earlier runs are not written again.
    let mut answered = ReviewScript {
        calls: 0,
        verdict: Some(false),
    };
    assert_eq!(
        finish(&f, &python, CARD, &mut answered).unwrap(),
        Turn::Retry
    );
    assert_eq!(
        rows(&f),
        vec![silent.clone(), silent, (CRITIC.to_owned(), 30, 4, true)]
    );
}

/// The handoff the next worker of the build card reads.
fn build_handoff(f: &Registered) -> Value {
    read::kv_get(&f.conn, &format!("card:{SIBLING}:handoff"))
        .unwrap()
        .unwrap()
}

/// The test card pinned, on a main that has the given extra files.
fn pinned(python: &Path, more: &[(&str, &str)], full: bool) -> Registered {
    let mut f = pair();
    add_to_main(&f, more);
    if full {
        orch_store::write(&mut f.conn, |tx| {
            kv_set(
                tx,
                "repo:R1:full_test",
                &json!({"runner":"pytest","argv":["pytest","-q"]}),
                Fixed.now(),
            )
        })
        .unwrap();
    }
    let test = Action::Change("test_calc.py", TEST, false);
    assert_eq!(
        local_worker(&f, python, CARD, test).unwrap(),
        Turn::Checking
    );
    let mut judge = ReviewScript {
        calls: 0,
        verdict: Some(true),
    };
    assert_eq!(finish(&f, python, CARD, &mut judge).unwrap(), Turn::Pinned);
    f
}

pub(super) fn add_to_main(f: &Registered, files: &[(&str, &str)]) {
    for (name, body) in files {
        let main = f.git.rev_parse(MAIN).unwrap();
        let over = one_file(&f.git, name, body.as_bytes());
        let tree = f
            .git
            .overlay(&f.git.tree_of(&main).unwrap(), &over, &[*name])
            .unwrap();
        let next = f.git.commit_for_tree(&tree, Some(&main)).unwrap();
        f.git.set_ref(MAIN, &next).unwrap();
    }
}

/// Right for the acceptance test, wrong for two zeros.
const BREAKS_ZERO: &str = "def add(a, b):\n    return a + b if a else 999\n";
const ZERO: &str = "from calc import add\n\ndef test_zero():\n    assert add(0, 0) == 0\n";

#[test]
fn the_next_worker_is_told_which_required_test_failed() {
    let Some(python) = pytest::python() else {
        return;
    };
    // The change would break test_zero too, but the full suite never runs: nothing says so.
    let f = pinned(&python, &[("test_zero.py", ZERO)], true);
    let wrong = "def add(a, b):\n    return 999\n";
    let code = Action::Change("calc.py", wrong, false);
    assert_eq!(
        local_worker(&f, &python, SIBLING, code).unwrap(),
        Turn::Checking
    );
    let build = attempt(&f, SIBLING);
    check_local(&f.paths, "R1", SIBLING, &build, &python).unwrap();
    let check = &build_handoff(&f)["checks"][0];
    assert_eq!(
        check["failed"],
        json!(["test_calc.py::test_add"]),
        "{check}"
    );
    // So is the person who looks at the card.
    let facts = orch_engine::uxview::EngineFacts::new("run", 1.0);
    let mut versions = orch_engine::uxview::TodoVersions::new();
    let now = Fixed.now();
    let shown = orch_engine::uxview::explained(&f.conn, &facts, now, &mut versions).unwrap();
    let card = shown.cards.iter().find(|c| c.card_id == SIBLING).unwrap();
    let said = card.activity.clone().unwrap().stage.unwrap();
    assert_eq!(
        said.key,
        orch_contract::MessageKey::DiagnosisTestFailedAcceptance
    );
    assert_eq!(said.text_args["failed_test"].text, "test_calc.py::test_add");
    let told = Action::Told(&["from=handoff", "\"failed\": ["]);
    local_worker(&f, &python, SIBLING, told).unwrap();
}

#[test]
fn a_recheck_names_the_base_test_that_the_merge_would_break() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = pinned(&python, &[], true);
    let code = Action::Change("calc.py", BREAKS_ZERO, false);
    assert_eq!(
        local_worker(&f, &python, SIBLING, code).unwrap(),
        Turn::Checking
    );
    let build = attempt(&f, SIBLING);
    assert_eq!(
        check_local(&f.paths, "R1", SIBLING, &build, &python).unwrap(),
        Turn::Judging
    );
    // Main moves before the merge: it now has a test that passes there and not with the change.
    add_to_main(&f, &[("test_zero.py", ZERO)]);
    let mut judge = ReviewScript {
        calls: 0,
        verdict: Some(true),
    };
    finish(&f, &python, SIBLING, &mut judge).unwrap();
    let check = &build_handoff(&f)["checks"][0];
    assert_eq!(check["at"], "recheck before merge", "{check}");
    assert_eq!(
        check["failed"],
        json!(["test_zero.py::test_zero"]),
        "{check}"
    );
}

#[test]
fn an_attempt_check_names_the_base_test_that_the_change_broke() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = pinned(&python, &[("test_zero.py", ZERO)], true);
    let code = Action::Change("calc.py", BREAKS_ZERO, false);
    assert_eq!(
        local_worker(&f, &python, SIBLING, code).unwrap(),
        Turn::Checking
    );
    let build = attempt(&f, SIBLING);
    check_local(&f.paths, "R1", SIBLING, &build, &python).unwrap();
    let check = &build_handoff(&f)["checks"][0];
    assert_eq!(check["stage"], "full_test", "{check}");
    assert_eq!(
        check["failed"],
        json!(["test_zero.py::test_zero"]),
        "{check}"
    );
}

#[test]
fn a_failed_check_keeps_twenty_names_and_the_number_of_the_others() {
    let Some(python) = pytest::python() else {
        return;
    };
    let many: String = (0..23)
        .map(|n| format!("def test_{n}():\n    assert add(0, 0) == 0\n\n"))
        .collect();
    let many = format!("from calc import add\n\n{many}");
    let f = pinned(&python, &[("test_many.py", &many)], true);
    let code = Action::Change("calc.py", BREAKS_ZERO, false);
    local_worker(&f, &python, SIBLING, code).unwrap();
    let build = attempt(&f, SIBLING);
    check_local(&f.paths, "R1", SIBLING, &build, &python).unwrap();
    let (named, left_out): (i64, i64) = f
        .conn
        .query_row(
            "SELECT json_array_length(report, '$.failed_tests'),
                json_extract(report, '$.failed_tests_left_out')
                FROM check_results WHERE attempt_id = ? AND outcome = 'fail'",
            [&build],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((named, left_out), (20, 3));
}

/// What the handoff says of tests that a file which did not load kept from running.
fn not_run_for_a_load_error(check: &Value) {
    assert_eq!(
        check["not_run"],
        json!(["test_calc.py::test_add"]),
        "{check}"
    );
    assert_eq!(
        check["not_run_why"], "A test file could not be loaded, so not every test ran.",
        "{check}"
    );
    assert!(
        check["failed"].is_null() && check["not_red"].is_null(),
        "{check}"
    );
}

#[test]
fn tests_that_a_broken_import_kept_from_running_are_not_called_failed() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = pinned(&python, &[], false);
    let renamed = "def plus(a, b):\n    return a + b\n";
    let code = Action::Change("calc.py", renamed, false);
    assert_eq!(
        local_worker(&f, &python, SIBLING, code).unwrap(),
        Turn::Checking
    );
    let build = attempt(&f, SIBLING);
    check_local(&f.paths, "R1", SIBLING, &build, &python).unwrap();
    not_run_for_a_load_error(&build_handoff(&f)["checks"][0]);
}

/// The handoff check of a test card whose file, naming its own id, holds `source`.
fn red_checked(source: &'static str) -> Option<Value> {
    let python = pytest::python()?;
    let f = pair();
    // A test card names its own ids, as the planner writes them.
    let own = json!({"card":CARD,"paths":["test_calc.py"],"test_ids":["test_calc.py::test_add"]});
    f.conn
        .execute(
            "UPDATE cards SET spec = json_set(spec, '$.acceptance', json(?1)) WHERE id = ?2",
            (own.to_string(), CARD),
        )
        .unwrap();
    let test = Action::Change("test_calc.py", source, false);
    assert_eq!(
        local_worker(&f, &python, CARD, test).unwrap(),
        Turn::Checking
    );
    let id = attempt(&f, CARD);
    check_local(&f.paths, "R1", CARD, &id, &python).unwrap();
    let handoff = read::kv_get(&f.conn, &format!("card:{CARD}:handoff"))
        .unwrap()
        .unwrap();
    assert_eq!(handoff["checks"][0]["stage"], "red_check", "{handoff}");
    // How many tests were refused because they pass without the work, for the briefing.
    let counted: i64 = f
        .conn
        .query_row(
            "SELECT json_array_length(payload, '$.false_tests') FROM events
                WHERE kind = 'check_failed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(counted, i64::from(source.contains("assert True")));
    Some(handoff["checks"][0].clone())
}

#[test]
fn a_red_check_on_a_file_that_does_not_load_says_that_its_tests_did_not_run() {
    let missing = "from not_written_yet import x\n\ndef test_add():\n    assert x\n";
    if let Some(check) = red_checked(missing) {
        not_run_for_a_load_error(&check);
    }
}

#[test]
fn a_red_check_names_a_test_that_passed_before_the_work() {
    if let Some(check) = red_checked("def test_add():\n    assert True\n") {
        assert_eq!(
            check["not_red"],
            json!(["test_calc.py::test_add"]),
            "{check}"
        );
        assert!(
            check["not_run"].is_null() && check["not_run_why"].is_null(),
            "{check}"
        );
    }
}

/// A verifier that fails every change with these counterexamples, and keeps the check summaries
/// it was shown.
struct Disproves {
    tests: Vec<String>,
    summaries: Vec<String>,
}

impl LiveJudge for Disproves {
    fn try_judge(&mut self, _: Review<'_>, summary: &str) -> Result<Verdict, WorkerFailure> {
        self.summaries.push(summary.to_owned());
        Ok(Verdict::new(VerdictValue::Fail, Some("other-model".into())))
    }

    fn details(&self) -> (Vec<Value>, Vec<String>) {
        (vec![note()], self.tests.clone())
    }
}

const WITH_NEG: &str = "def add(a, b):\n    return 0\n\n\ndef neg(a, less=False):\n    return -a\n";
/// Adds up, but breaks what main does and adds a function that is wrong.
const BREAKS_NEG: &str = "def add(a, b):\n    return a + b\n\n\n\
     def neg(a, less=False):\n    return a if less < 1 else -a\n\n\ndef sub(a, b):\n    return a\n";

fn counterexample(promise: &str, name: &str, body: &str) -> String {
    format!("{promise}\nimport calc\n\n\ndef {name}():\n    {body}\n")
}

#[test]
fn the_manager_runs_the_counterexamples_of_a_fail_and_tells_the_next_worker_what_they_show() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = pinned(&python, &[("calc.py", WITH_NEG)], false);
    let main = f.git.rev_parse(MAIN).unwrap();
    let seen = tempfile::tempdir().unwrap();
    let asked = "# promise: Implement addition";
    let flips = format!(
        "import os; p = {:?}; n = os.path.exists(p); open(p, 'w').close(); assert n",
        seen.path().join("ran")
    );
    let mut judge = Disproves {
        tests: vec![
            counterexample(asked, "test_neg", "assert calc.neg(2) < 0")
                + "\n\ndef test_nine():\n    assert calc.neg(9) < 0\n",
            counterexample(asked, "test_sub", "assert calc.sub(3, 2) == 1"),
            counterexample("", "test_own_idea", "assert calc.neg(2) == -2"),
            counterexample(asked, "test_both", "assert calc.add(2, 3) == 6"),
            counterexample(asked, "test_flips", &flips),
        ],
        summaries: Vec::new(),
    };
    let build = Action::Change("calc.py", BREAKS_NEG, false);
    assert_eq!(
        local_worker(&f, &python, SIBLING, build).unwrap(),
        Turn::Checking
    );
    assert_eq!(
        finish(&f, &python, SIBLING, &mut judge).unwrap(),
        Turn::Retry
    );
    let handoff = build_handoff(&f);
    let told = &handoff["last_verdict"]["counterexamples"];
    let told: Vec<_> = (0..5).map(|i| told[i].as_str().unwrap()).collect();
    for (line, (name, says)) in told.iter().zip([
        ("test_neg", "passes on main. It proves a defect"),
        (
            "test_sub",
            "It proves a defect if what it expects is what the words it quotes ask for",
        ),
        ("test_own_idea", "ask for what it tests. It proves nothing"),
        (
            "test_both",
            "the change may not do what the words it quotes ask for",
        ),
        ("test_flips", "and not in others. It proves nothing"),
    ]) {
        assert!(line.contains(name) && line.contains(says), "{line}");
    }
    // How it failed, cleaned like every text of a test.
    assert!(told[0].contains("assert 2 \u{2039} 0"), "{}", told[0]);
    let saved = work::latest_verdict_for_card(&f.conn, SIBLING).unwrap();
    let saved = &saved.unwrap().repro_tests[0];
    assert!(saved.contains("calc.neg(2) \u{2039} 0"), "{saved}");
    // The handoff kept for a premise review says the same.
    let kept = format!("attempt:{}:handoff", attempt(&f, SIBLING));
    let kept = read::kv_get(&f.conn, &kept).unwrap().unwrap();
    assert_eq!(kept["last_verdict"], handoff["last_verdict"]);
    assert_eq!(work::open_strikes(&f.conn, "L1").unwrap().len(), 1);
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), main);

    // The stand-in worker knows one effort, which failures in a row raise.
    let once_more = "DELETE FROM lineage_strikes; UPDATE lineages SET strikes = 0;";
    f.conn.execute_batch(once_more).unwrap();
    // Another change with two of the three defects: its judge is told what each test says of it.
    let mended = Action::Change(
        "calc.py",
        "def add(a, b):\n    return b + a\n\n\n\
         def neg(a, less=False):\n    return a if a == 9 else -a\n\n\n\
         def sub(a, b):\n    return a\n",
        false,
    );
    assert_eq!(
        local_worker(&f, &python, SIBLING, mended).unwrap(),
        Turn::Checking
    );
    assert_eq!(
        finish(&f, &python, SIBLING, &mut judge).unwrap(),
        Turn::Retry
    );
    // The person rewrites the card: it no longer asks for what the tests quote.
    f.conn.execute_batch(once_more).unwrap();
    let rewritten =
        "UPDATE cards SET spec = json_set(spec, '$.instructions', 'Sum up') WHERE id = ?";
    assert_eq!(f.conn.execute(rewritten, [SIBLING]).unwrap(), 1);
    let build = Action::Change("calc.py", "def add(a, b):\n    return a + b\n", false);
    assert_eq!(
        local_worker(&f, &python, SIBLING, build).unwrap(),
        Turn::Checking
    );
    assert_eq!(
        finish(&f, &python, SIBLING, &mut judge).unwrap(),
        Turn::Retry
    );
    let [first, second, third] = &judge.summaries[..] else {
        panic!("three reviews: {:?}", judge.summaries);
    };
    assert!(!third.contains("Counterexample"), "{third}");
    assert!(!first.contains("Counterexample"), "{first}");
    for says in [
        ": test_neg passes on this change",
        ": test_nine still fails in 3 of 3 runs on this change.",
        "test_sub still fails in 3 of 3 runs on this change. Main did not have the code it \
         tests, so the test itself may be wrong",
    ] {
        assert!(second.contains(says), "{second}");
    }
    assert!(!told[3].contains("nothing"), "{}", told[3]);
    // Only what proved a defect is asked again.
    assert!(!second.contains("test_both"), "{second}");
}

/// One file, and even one test with parameters, can prove a defect in two ways, and only one case
/// of a test may do so. Each is told, and the next change is asked about those cases alone.
#[test]
fn a_counterexample_is_asked_again_by_the_cases_that_proved_a_defect() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = pinned(&python, &[("calc.py", WITH_NEG)], false);
    let file = "# promise: Implement addition\nimport calc, pytest\n\n\n\
                @pytest.mark.parametrize('n', [2, 9])\ndef test_neg(n):\n    \
                if n == 2 and hasattr(calc, 'mul'):\n        pytest.skip('not here')\n    \
                assert calc.neg(n) < 0\n\n\n\
                def test_sub():\n    assert calc.sub(3, 2) == 1\n\n\n\
                @pytest.mark.parametrize('name', ['neg', 'sub'])\ndef test_math(name):\n    \
                assert getattr(calc, name)(3, 3) in (-3, 0)\n";
    let mut judge = Disproves {
        tests: vec![file.into()],
        summaries: Vec::new(),
    };
    let change = "def add(a, b):\n    return a + b\n\n\n\
                  def neg(a, less=False):\n    return a if a < 4 else -a\n\n\n\
                  def sub(a, b):\n    return a\n";
    let next = "def add(a, b):\n    return b + a\n\n\n\
                def neg(a, less=False):\n    return a if a == 2 else -a\n\n\n\
                def sub(a, b):\n    return a\n\n\ndef mul(a, b):\n    return a * b\n";
    let mut told = Vec::new();
    for change in [change, next] {
        assert_eq!(
            local_worker(
                &f,
                &python,
                SIBLING,
                Action::Change("calc.py", change, false)
            )
            .unwrap(),
            Turn::Checking
        );
        assert_eq!(
            finish(&f, &python, SIBLING, &mut judge).unwrap(),
            Turn::Retry
        );
        told.push(build_handoff(&f)["last_verdict"]["counterexamples"].to_string());
        let once_more = "DELETE FROM lineage_strikes; UPDATE lineages SET strikes = 0;";
        f.conn.execute_batch(once_more).unwrap();
    }
    let (told, asked) = (&told[0], &judge.summaries[1]);
    for (text, says) in [
        (
            told,
            " test_math, test_neg: fails in 3 of 3 runs on this change and passes on main.",
        ),
        (
            told,
            " test_math, test_sub: fails in 3 of 3 runs on this change, and main does not have",
        ),
        (asked, ": test_neg gave no result on this change."),
        (
            asked,
            ": test_math, test_sub still fails in 3 of 3 runs on this change. Main did not have",
        ),
    ] {
        assert!(text.contains(says), "{says}: {told}\n{asked}");
    }
    // One of the two cases of `test_math` does pass now.
    assert!(!asked.contains("passes on this change"), "{asked}");
}

/// A test card can leave the names of its tests to its build. A counterexample runs in their
/// folder all the same, where it finds their fixtures.
#[test]
fn a_counterexample_of_a_test_card_runs_beside_the_tests_that_its_build_names() {
    let Some(python) = pytest::python() else {
        return;
    };
    const FILE: &str = "tests/test_calc.py";
    let f = pair_with(FILE);
    let fixture = "import pytest\n\n@pytest.fixture\ndef two():\n    return 2\n";
    let files = tempfile::tempdir().unwrap();
    fs::create_dir(files.path().join("tests")).unwrap();
    fs::write(files.path().join("tests/conftest.py"), fixture).unwrap();
    fs::write(files.path().join("calc.py"), WITH_NEG).unwrap();
    let tree = f.git.collect_tree(files.path(), &Default::default());
    let main = f.git.commit_for_tree(&tree.unwrap(), None).unwrap();
    f.git.set_ref(MAIN, &main).unwrap();
    let mut judge = Disproves {
        tests: vec![
            "# promise: Specify addition\nimport calc\n\n\ndef test_two(two):\n    \
             assert calc.add(two, 2) == 4\n"
                .into(),
        ],
        summaries: Vec::new(),
    };
    assert_eq!(
        local_worker(&f, &python, CARD, Action::Change(FILE, TEST, false)).unwrap(),
        Turn::Checking
    );
    assert_eq!(finish(&f, &python, CARD, &mut judge).unwrap(), Turn::Retry);
    let left = read::kv_get(&f.conn, &format!("card:{CARD}:handoff")).unwrap();
    let left = left.unwrap();
    let told = left["last_verdict"]["counterexamples"][0].as_str().unwrap();
    assert!(told.contains("test_two: fails in 3 of 3 runs"), "{told}");
}

/// The verdict is saved before its counterexamples run, so what ends them changes nothing of it.
/// The next worker is told which of them have not run.
#[test]
fn a_stop_during_the_counterexamples_keeps_the_fail_and_its_strike() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = pinned(&python, &[("calc.py", WITH_NEG)], false);
    let stop = f.paths.stop_request();
    let stops = format!("open({stop:?}, 'w').close(); import time; time.sleep(60)");
    let mut judge = Disproves {
        tests: vec![
            counterexample(
                "# promise: Implement addition",
                "test_neg",
                "assert calc.neg(2) < 0",
            ),
            counterexample("", "test_stops", &stops),
            counterexample("", "test_after", "assert False"),
        ],
        summaries: Vec::new(),
    };
    let build = Action::Change("calc.py", BREAKS_NEG, false);
    assert_eq!(
        local_worker(&f, &python, SIBLING, build).unwrap(),
        Turn::Checking
    );
    assert_eq!(
        finish(&f, &python, SIBLING, &mut judge).unwrap(),
        Turn::Retry
    );
    assert!(stop.exists());
    let left = build_handoff(&f);
    assert_eq!(left["last_verdict"]["verdict"], "FAIL");
    let told = left["last_verdict"]["counterexamples"].as_array().unwrap();
    assert_eq!(told.len(), 2, "{told:?}");
    for (line, says) in told
        .iter()
        .zip(["It proves a defect", "has not run to its end"])
    {
        assert!(line.as_str().unwrap().contains(says), "{line}");
    }
    assert_eq!(work::open_strikes(&f.conn, "L1").unwrap().len(), 1);
}
