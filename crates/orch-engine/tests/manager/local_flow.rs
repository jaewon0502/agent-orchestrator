//! Synthetic worker and judge around real Git, local pytest and JUnit.
use std::path::Path;

use orch_engine::criteria::{DoneCriterion, Expect};
use orch_engine::manager::ports::LiveJudge;
use orch_engine::manager::runtime::{Finish, check_local, finish_once, worker_with_environment};

use super::*;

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
        if job.card.spec.kind == CardKind::Build {
            assert!(!String::from_utf8_lossy(job.diff).contains("test_calc.py"));
        }
        Ok(Verdict {
            pass: self.verdict.ok_or(WorkerFailure::Transient)?,
            served_model: Some("other-model".into()),
        })
    }

    fn details(&self) -> (Vec<serde_json::Value>, Vec<String>) {
        if self.verdict == Some(false) {
            let finding = serde_json::json!({"text":"add ignores b","severity":"high"});
            (vec![finding], vec!["test_calc.py::test_add".into()])
        } else {
            (Vec::new(), Vec::new())
        }
    }

    // A run with no verdict stands for a transport failure: the CLI never answered.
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

fn judge_runs(f: &Registered) -> Vec<(String, i64)> {
    f.conn
        .prepare("SELECT offering_id, tokens_in FROM ledger WHERE attempt_id IS NULL")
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
    let mut test = CardSpec::new(CARD, CardKind::Test, "Addition test", "Specify addition");
    test.owns_paths = vec!["test_calc.py".into()];
    test.done_criteria.push(criterion());
    let mut build = CardSpec::new(SIBLING, CardKind::Build, "Addition", "Implement addition");
    build.size_planned = Size::Standard;
    build.owns_paths = vec!["calc.py".into()];
    build.acceptance = Some(Acceptance {
        card: CARD.into(),
        paths: test.owns_paths.clone(),
        test_ids: vec!["test_calc.py::test_add".into()],
    });
    build.done_criteria.push(criterion());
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
    let checked_tree: String = f.conn.query_row(
        "SELECT tree FROM check_results WHERE purpose='recheck' AND attempt_id=? AND outcome='pass'",
        [build], |r| r.get(0)
    ).unwrap();
    assert_eq!(checked_tree, f.git.tree_of(&merged).unwrap());
    assert_eq!(
        read::get_goal(&f.conn, "G1").unwrap().unwrap().state,
        "done"
    );
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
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
    // §12: each verifier run that answered has a ledger row with no attempt.
    assert_eq!(judge_runs(&f), vec![(CRITIC.to_owned(), 30)]);
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), start);
    assert_eq!(judge.calls, 2);
    assert_eq!(f.calls.get(), 1);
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
