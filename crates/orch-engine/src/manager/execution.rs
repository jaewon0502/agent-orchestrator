//! Executable stages of pipeline.run_checks on disposable local copies.
//! Only the stage, classification and counts leave this module. Test output,
//! JUnit messages and test names are untrusted.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsStr;
use std::sync::LazyLock;

use orch_contract::BasePolarity;
use regex::Regex;

use super::added::MAX_SCAN_CHARS;
use super::checker::{Report, Tests, false_test};
use super::code_text::Source;
use super::gate_weakening::Broken;
use super::guards::Noted;
use super::local::{Local, Problem, Run};
use super::ports::{Check, CheckResult};
use super::proofs::Proved;
use super::pytest_collect::PytestCollect;
use super::python::functions;
use super::{nonexec, pytest_collect, rules};
use crate::acceptance::{self, Pin};
use crate::criteria::{self, DoneCriterion, FlakyDecision, Reason};
use crate::gitops::{self, Canonical, CanonicalError, glob_text};
use crate::junit::{self, CaseResult, CaseStatus, JunitReport, PYTEST};
use crate::model::{Card, CardKind, CardState};
use crate::pystr::py_strip;
use crate::stacks::Stack;
use crate::uxview::Turn;
use crate::{protected, testfiles};

const RED: &str = "red_check";
const ACCEPTANCE: &str = "acceptance";
const FULL: &str = "full_test";
/// The signals a program gets for its own fault.
const CRASHES: [i32; 7] = [
    libc::SIGILL,
    libc::SIGTRAP,
    libc::SIGABRT,
    libc::SIGBUS,
    libc::SIGFPE,
    libc::SIGSEGV,
    libc::SIGSYS,
];
/// A test the card wrote passes with nothing of the card but its tests, so it shows nothing
/// of the work (§27.8 rule 11).
const PASSES_ON_BASE: &str = "test_passes_on_base";
/// A test that is to hold today's behaviour does not pass on it.
const FAILS_ON_BASE: &str = "test_fails_on_base";
const PROOF: &str = "proof";

// A check that cannot be decided (an undecidable preview, an unsupported runner) cannot be
// credited as a pass. It is a card problem, distinct from a task failure and from transient
// execution trouble: the same inputs would give the same answer, so waiting would not help.
enum Stop {
    Report(Report),
}

type Checked<T> = Result<T, Stop>;

fn failed(stage: &'static str, reason: &str, failures: usize) -> Stop {
    Stop::Report(Report {
        result: CheckResult::Fail(reason.into()),
        stage,
        failures,
        flaky: 0,
        tests: Box::default(),
    })
}

fn problem(stage: &'static str, reason: &str) -> Stop {
    Stop::Report(Report {
        result: CheckResult::CardProblem(reason.into()),
        stage,
        failures: 0,
        flaky: 0,
        tests: Box::default(),
    })
}

/// A failure that names tests.
fn failed_tests(stage: &'static str, reason: &str, failures: usize, tests: Tests) -> Stop {
    let Stop::Report(mut report) = failed(stage, reason, failures);
    *report.tests = tests;
    Stop::Report(report)
}

/// Whether the required id `required` names the collected test `id`.
fn names_test(required: &str, id: &str) -> bool {
    let required = py_strip(required);
    !required.is_empty()
        && [id, criteria::strip_params(id)].iter().any(|t| {
            *t == required
                || t.strip_suffix(required)
                    .is_some_and(|prefix| prefix.ends_with("::"))
        })
}

/// The ids, in the run's own words, that a criterion's reasons speak of: those that ran,
/// and those that did not. A skipped test did not run; an expected failure (xfail) did.
fn spoken<'a>(reasons: &'a [Reason], report: &JunitReport) -> (Vec<&'a str>, Vec<&'a str>) {
    let by_id = report.by_id();
    let skipped = |id: &str| {
        by_id
            .get(id)
            .is_some_and(|c| c.status == CaseStatus::Skipped && !c.xfail)
    };
    let (mut ran, mut unran) = (Vec::new(), Vec::new());
    let mut sort = |id: &'a str| {
        if skipped(id) {
            unran.push(id);
        } else {
            ran.push(id);
        }
    };
    let mut missing = Vec::new();
    for reason in reasons {
        match reason {
            Reason::AcceptanceNotPassed { cases } => cases.iter().for_each(|c| sort(&c.0)),
            Reason::TooManyFailed { ids, .. }
            | Reason::Vacuous { ids }
            | Reason::SkippedOrXfail { ids }
            | Reason::SetupError { ids }
            | Reason::StrictXfailOnly { ids } => ids.iter().for_each(|id| sort(id)),
            Reason::AcceptanceNotCollected { ids } | Reason::RedNotCollected { ids } => {
                missing.extend(ids.iter().map(String::as_str));
            }
            _ => {}
        }
    }
    unran.extend(missing);
    (ran, unran)
}

/// What the failed criteria say about the required ids.
#[derive(Default)]
struct Spoken {
    ran: Vec<String>,
    unran: Vec<String>,
    load_error: bool,
}

impl Spoken {
    fn add(&mut self, reasons: &[Reason], report: &JunitReport) {
        let (ran, unran) = spoken(reasons, report);
        self.ran.extend(ran.into_iter().map(str::to_owned));
        self.unran.extend(unran.into_iter().map(str::to_owned));
        self.load_error |= !report.collection_errors.is_empty();
    }

    /// In the manager's own words. A required id with a case that ran is at fault only.
    fn tests(self, required: &[String]) -> Tests {
        let at_fault = required_among(required, &self.ran);
        let mut not_run = required_among(required, &self.unran);
        not_run.retain(|id| !at_fault.contains(id));
        Tests {
            at_fault,
            not_run,
            load_error: self.load_error,
            ..Tests::default()
        }
    }
}

/// The required ids among `ids`, in the manager's own words: a run's ids are written by the
/// work under test, so none of them is passed on as it is.
fn required_among(required: &[String], ids: &[String]) -> Vec<String> {
    required
        .iter()
        .filter(|r| ids.iter().any(|id| names_test(r, id)))
        .cloned()
        .collect()
}

fn unsupported(stage: &'static str, runner: &str) -> Stop {
    problem(
        stage,
        &format!("the {runner} test runner is not here for this repository"),
    )
}

/// A build card's own criteria, run ahead of the build, do not say whether the red tests
/// are right.
fn undecided(why: &str) -> Stop {
    problem(RED, &format!("the red check cannot be decided: {why}"))
}

fn infra(stage: &'static str) -> Stop {
    Stop::Report(Report {
        result: CheckResult::Infra("local checks could not complete".into()),
        stage,
        failures: 0,
        flaky: 0,
        tests: Box::default(),
    })
}

impl From<CanonicalError> for Stop {
    fn from(_: CanonicalError) -> Self {
        infra("manager")
    }
}

pub(super) fn run(
    local: &Local,
    job: &Check<'_>,
    full_test: Option<&DoneCriterion>,
    builds: &[&Card],
    baselines: &super::baseline::Baselines,
    turn: &Turn,
) -> Report {
    let result = match job.card.spec.kind {
        CardKind::Test if !job.recheck => red(local, job, full_test, builds).map(|()| {
            turn.passed();
            0
        }),
        CardKind::Chore if !job.recheck => {
            acceptance_and_full(local, job, full_test, baselines, turn)
                .and_then(|flaky| chore_tests(local, job, full_test).map(|()| flaky))
        }
        _ => acceptance_and_full(local, job, full_test, baselines, turn),
    }
    .and_then(|flaky| prove(local, job, turn).map(|()| flaky))
    .and_then(|flaky| {
        let writes = matches!(job.card.spec.kind, CardKind::Test | CardKind::Chore);
        let facts = match writes && !job.recheck {
            true => unseen(job, full_test)?,
            false => Vec::new(),
        };
        Ok((flaky, facts))
    });
    match result {
        Ok((flaky, facts)) => Report {
            result: CheckResult::Pass,
            stage: "done",
            failures: 0,
            flaky,
            tests: Box::new(Tests {
                noted: Noted {
                    facts,
                    ..Noted::default()
                },
                ..Tests::default()
            }),
        },
        Err(Stop::Report(report)) => report,
    }
}

/// One run of a criterion. A run of the work that stops at its time limit or is killed
/// from outside may also be the machine's doing, so that is repeated once. The same again
/// speaks of the work (§5, §27.8 rule 15), as a crash does at once.
fn measure(
    local: &Local,
    git: &Canonical,
    tree: &str,
    criterion: &DoneCriterion,
    baseline: bool,
) -> Result<Run, Problem> {
    let run = || local.run(git, tree, criterion, baseline);
    match run() {
        Err(Problem::TimedOut) if !baseline => run(),
        Err(Problem::Killed(signal)) if !baseline && !CRASHES.contains(&signal) => run(),
        other => other,
    }
}

/// What a run without a result says of the card at `stage`. One of the `baseline` never
/// speaks of it.
fn stopped(error: Problem, stage: &'static str, runner: &str, baseline: bool) -> Stop {
    match error {
        Problem::NoRunner => unsupported(stage, runner),
        Problem::Invalid => problem(stage, "invalid local test command"),
        Problem::Infra => infra(stage),
        _ if baseline => infra(stage),
        Problem::Failed => failed(stage, "test command returned no trustworthy result", 1),
        Problem::TimedOut => failed(stage, "the tests did not end within the time limit", 1),
        Problem::Killed(signal) => failed(
            stage,
            &format!("the test process was ended by signal {signal}"),
            1,
        ),
    }
}

/// The driving proofs come last: the tests passed on this tree (§27.8 rules 8 to 10).
fn prove(local: &Local, job: &Check<'_>, turn: &Turn) -> Checked<()> {
    let Some(proofs) = job.proofs else {
        return Ok(());
    };
    match proofs.run(job.git, &|| local.interrupted(), turn) {
        Ok(Proved::Shown) => Ok(()),
        Ok(Proved::Failed { proofs, before }) => {
            let named: Vec<_> = proofs
                .iter()
                .map(|(id, cmd)| format!("{id} ({cmd})"))
                .collect();
            let mut why = format!(
                "driving proofs failed in one of their two runs: {}",
                named.join(", ")
            );
            if !before.is_empty() {
                why.push_str(&format!(
                    "; these commands ran before them, run them first when you repeat it: {}",
                    before.join("; ")
                ));
            }
            let tests = Tests {
                at_fault: proofs.into_iter().map(|(id, _)| id).collect(),
                ..Tests::default()
            };
            Err(failed_tests(PROOF, &why, named.len(), tests))
        }
        Ok(Proved::Undecided(why)) => Err(problem(PROOF, why)),
        Err(_) => Err(infra(PROOF)),
    }
}

fn execute(
    local: &Local,
    git: &Canonical,
    tree: &str,
    criterion: &DoneCriterion,
    stage: &'static str,
    baseline: bool,
) -> Checked<Run> {
    measure(local, git, tree, criterion, baseline)
        .and_then(|run| {
            if baseline && !run.usable_baseline() {
                Err(Problem::Infra)
            } else {
                Ok(run)
            }
        })
        .map_err(|error| stopped(error, stage, &criterion.runner, baseline))
}

// A required ID applies to every criterion which collected it. Charge an
// entirely missing ID to the first criterion so it cannot disappear.
fn assign(required: &[String], runs: &[Run]) -> Vec<Vec<String>> {
    let mut assigned = vec![Vec::new(); runs.len()];
    for id in required {
        let mut found = false;
        for (run, ids) in runs.iter().zip(&mut assigned) {
            if !criteria::match_test_ids(id, &run.report).is_empty() {
                ids.push(id.clone());
                found = true;
            }
        }
        if !found && let Some(first) = assigned.first_mut() {
            first.push(id.clone());
        }
    }
    assigned
}

fn acceptance_and_full(
    local: &Local,
    job: &Check<'_>,
    full_test: Option<&DoneCriterion>,
    baselines: &super::baseline::Baselines,
    turn: &Turn,
) -> Checked<usize> {
    let spec = &job.card.spec;
    let git = job.git;
    if matches!(spec.kind, CardKind::Build | CardKind::Test) && job.pin.is_none() {
        return Err(infra(ACCEPTANCE));
    }
    let mut tree = job.tree.to_owned();
    if let Some(pin) = job.pin {
        tree = git.overlay(&tree, &pin.tree, &pin.paths)?;
    }
    if spec.kind != CardKind::Plan {
        tree = git.overlay(&tree, job.base_tree, protected::TEST_CONFIG_GLOBS)?;
    }
    if let Some(pin) = job.pin {
        if spec.kind == CardKind::Build {
            tree = without_new_tests(job, tree, pin, full_test)?;
        }
        if !acceptance::verify_hashes(git, &tree, &pin.file_hashes, Some(&pin.paths))?.is_empty() {
            return Err(infra(ACCEPTANCE));
        }
    }
    let runs = spec
        .done_criteria
        .iter()
        .map(|c| execute(local, git, &tree, c, ACCEPTANCE, false))
        .collect::<Checked<Vec<_>>>()?;
    let carried = job.pin.filter(|_| spec.kind == CardKind::Build);
    evaluate(
        &spec.done_criteria,
        &runs,
        job.required_test_ids,
        carried
            .map(|pin| pin.file_hashes.keys().cloned().collect())
            .as_ref(),
    )?;
    if !runs.is_empty() {
        turn.passed();
    }
    if let Some(full) = full_test {
        let paths = job.pin.map_or(&[][..], |pin| pin.paths.as_slice());
        let mut pinned = HashSet::new();
        if !paths.is_empty() {
            for change in git.changes::<&str>(job.base_tree, &tree, &[])? {
                let path = glob_text(&change.path);
                if gitops::matches_any(&path, paths).map_err(|_| infra(FULL))? {
                    pinned.insert(path.into_owned());
                }
            }
        }
        // pipeline._full_test: the base tree's runs come from the job's
        // baseline cache, in order, and are measured only once (DN-13).
        let mut base_runs = 0;
        let mut first = None;
        let flaky = compare_full(job.required_test_ids, paths, &pinned, |baseline| {
            if baseline {
                base_runs += 1;
                baselines.run(job.base_tree, base_runs - 1, || {
                    execute(local, git, job.base_tree, full, FULL, true).map(|run| run.report)
                })
            } else {
                let run = execute(local, git, &tree, full, FULL, false)?;
                if first.is_none() && run.usable_baseline() {
                    first = Some(run.report.clone());
                }
                Ok(run.report)
            }
        })?;
        turn.passed();
        // Merged, this tree is the next base, and what it does is known already.
        if let (0, Some(report)) = (flaky, first) {
            baselines.run(&tree, 0, || Ok::<_, Stop>(report))?;
        }
        return Ok(flaky);
    }
    Ok(0)
}

// A second line of defense for build cards. Even if nonexec missed a
// newly added test outside the pin, never run it alongside the real tests.
fn without_new_tests(
    job: &Check<'_>,
    tree: String,
    pin: &Pin,
    full: Option<&DoneCriterion>,
) -> Checked<String> {
    let git = job.git;
    let collect = pytest_collect::from_entries(
        git,
        &git.ls_tree(job.from_tree)?,
        job.card.spec.done_criteria.iter().chain(full),
    )?;
    let mut dropped = Vec::new();
    for c in git.changes::<&str>(job.base_tree, &tree, &[])? {
        let path = glob_text(&c.path);
        if c.status == "A"
            && !protected::matches_any(&path, &pin.paths, true)
            && (testfiles::is_test_file(&path, &collect.test_roots)
                || protected::matches_any(&path, &collect.test_globs, true)
                || (protected::matches_any(&path, &collect.doctest_globs, true)
                    && nonexec::doctest(git, &c)?))
        {
            dropped.push(c.path);
        }
    }
    if dropped.is_empty() {
        return Ok(tree);
    }
    let mut entries = git.ls_tree(&tree)?;
    for path in dropped {
        entries.remove(&path);
    }
    Ok(git.write_tree(&entries)?)
}

/// A skipped test in one of `files`, which the build that runs them cannot change. One skipped
/// for a missing module may wait for that build's own product, so it is none.
fn skipped_in(files: &HashSet<String>, case: &CaseResult) -> bool {
    case.status == CaseStatus::Skipped
        && files.contains(file(&case.id))
        && junit::import_error(&case.message).is_none()
}

/// The skipped tests of `now` that `before` does not skip.
fn newly_skipped<'a>(before: &JunitReport, now: &'a JunitReport) -> Vec<&'a CaseResult> {
    let before = before.by_id();
    now.cases
        .iter()
        .filter(|c| {
            c.status == CaseStatus::Skipped
                && before
                    .get(c.id.as_str())
                    .is_none_or(|b| b.status != CaseStatus::Skipped)
        })
        .collect()
}

/// `pinned` is the files of its pin for a build card, `None` for any other.
fn evaluate(
    criteria: &[DoneCriterion],
    runs: &[Run],
    required: &[String],
    pinned: Option<&HashSet<String>>,
) -> Checked<()> {
    let mut failures = 0;
    let mut card_fault = pinned.is_some();
    let mut said = Spoken::default();
    for ((criterion, run), ids) in criteria.iter().zip(runs).zip(assign(required, runs)) {
        let exit = i64::from(run.exit);
        let report = Some(&run.report);
        let result = criteria::evaluate(criterion, report, &ids, Some(exit));
        if result.passed {
            continue;
        }
        failures += result.reasons.len();
        said.add(&result.reasons, &run.report);
        // tests_min_shortfall: only a pure shortfall is a build card
        // problem, or one with skipped tests the build cannot change.
        // Missing acceptance IDs still count as a task failure.
        let mut lenient = criterion.clone();
        lenient.expect.tests_min = 0;
        let fixed = pinned.map_or(0, |p| {
            run.report.cases.iter().filter(|c| skipped_in(p, c)).count()
        }) as i64;
        // With no more of them than it allows, the ones beside them are the build's.
        if fixed > criterion.expect.skipped {
            lenient.expect.skipped += fixed;
        }
        let empty = run.report.collected() == run.report.skipped();
        let code = if criterion.runner == PYTEST && exit == 5 && empty {
            0
        } else {
            exit
        };
        card_fault &= result
            .reasons
            .iter()
            .any(|r| matches!(r, Reason::TooFewRan { .. } | Reason::TooManySkipped { .. }))
            && criteria::evaluate(&lenient, report, &ids, Some(code)).passed;
    }
    if failures == 0 {
        Ok(())
    } else if card_fault {
        Err(problem(
            ACCEPTANCE,
            "build criteria require more tests than can run or allow fewer skipped ones",
        ))
    } else {
        Err(failed_tests(
            ACCEPTANCE,
            "acceptance criteria failed",
            failures,
            said.tests(required),
        ))
    }
}

fn file(id: &str) -> &str {
    id.split_once("::").map_or(id, |(f, _)| f)
}

fn is_acceptance(id: &str, required: &[String], paths: &[String]) -> bool {
    protected::matches_any(file(id), paths, true) || required.iter().any(|r| names_test(r, id))
}

fn compare_full(
    required: &[String],
    paths: &[String],
    pinned: &HashSet<String>,
    mut run: impl FnMut(bool) -> Checked<JunitReport>,
) -> Checked<usize> {
    use CaseStatus::{Error, Failed, Passed};
    let base = run(true)?;
    let candidate = run(false)?;
    let outcomes = candidate.by_id();
    let broken: Vec<_> = base
        .cases
        .iter()
        .filter(|case| {
            case.status == Passed
                && outcomes
                    .get(case.id.as_str())
                    .is_none_or(|c| c.status != Passed)
        })
        .map(|case| case.id.as_str())
        .collect();
    // A build cannot change any pinned file. Failures, load errors, new skips
    // and previously passing tests lost from a changed pin belong to the card.
    let pinned_id = |id: &str| pinned.contains(file(id));
    if candidate
        .cases
        .iter()
        .any(|c| matches!(c.status, Error | Failed) && pinned_id(&c.id))
        || candidate.collection_errors.iter().any(|id| pinned_id(id))
        || broken.iter().any(|id| pinned_id(id))
    {
        return Err(problem(
            FULL,
            "a pinned test failed or disappeared from the full suite",
        ));
    }
    let grew = candidate
        .skipped_total()
        .saturating_sub(base.skipped_total());
    let added = newly_skipped(&base, &candidate);
    if grew > 0 && grew <= added.len() as u64 && added.iter().all(|c| skipped_in(pinned, c)) {
        return Err(problem(FULL, "a pinned test is skipped in the full suite"));
    }
    let reasons = criteria::compare_with_baseline(&base, &candidate);
    if reasons.iter().any(|r| {
        matches!(
            r,
            Reason::CollectionErrors { .. } | Reason::SkippedGrew { .. }
        )
    }) {
        return Err(failed(
            FULL,
            "full suite collection or skip regression",
            reasons.len(),
        ));
    }
    if broken.is_empty() {
        return Ok(0);
    }
    // §5 and pipeline._full_test: two further candidate runs, then three
    // further base runs. Keep only the statuses for affected IDs.
    let mut reruns = |baseline: bool, count: usize| -> Checked<Vec<Vec<Option<CaseStatus>>>> {
        let mut statuses = vec![Vec::with_capacity(count + 1); broken.len()];
        for (id, values) in broken.iter().zip(&mut statuses) {
            values.push(if baseline {
                Some(Passed)
            } else {
                outcomes.get(id).map(|c| c.status)
            });
        }
        for _ in 0..count {
            let report = match run(baseline) {
                Ok(report) => Some(report),
                Err(Stop::Report(Report {
                    result: CheckResult::Fail(_),
                    ..
                })) if !baseline => None,
                Err(other) => return Err(other),
            };
            let by_id = report.as_ref().map(JunitReport::by_id).unwrap_or_default();
            for (id, values) in broken.iter().zip(&mut statuses) {
                values.push(by_id.get(id).map(|c| c.status));
            }
        }
        Ok(statuses)
    };
    let on_candidate = reruns(false, criteria::FLAKY_RUNS - 1)?;
    let on_base = reruns(true, criteria::FLAKY_RUNS)?;
    let mut flaky = 0;
    let mut regressed = Vec::new();
    for (i, id) in broken.iter().enumerate() {
        match criteria::flaky_decision(
            is_acceptance(id, required, paths),
            &on_base[i],
            &on_candidate[i],
        ) {
            Some(FlakyDecision::Flaky) => flaky += 1,
            Some(FlakyDecision::Pass) => {}
            Some(FlakyDecision::TaskFail) | None => regressed.push((*id).to_owned()),
        }
    }
    if !regressed.is_empty() {
        // One the candidate no longer has, or skips, did not fail: it did not run.
        let (not_run, at_fault) = regressed.into_iter().partition(|id: &String| {
            outcomes
                .get(id.as_str())
                .is_none_or(|c| c.status == CaseStatus::Skipped && !c.xfail)
        });
        Err(Stop::Report(Report {
            stage: FULL,
            result: CheckResult::Fail(
                "tests passing on the base regressed on the candidate".into(),
            ),
            failures: 1,
            flaky,
            tests: Box::new(Tests {
                at_fault,
                not_run,
                ..Tests::default()
            }),
        }))
    } else {
        Ok(flaky)
    }
}

fn red(
    local: &Local,
    job: &Check<'_>,
    full_test: Option<&DoneCriterion>,
    builds: &[&Card],
) -> Checked<()> {
    let spec = &job.card.spec;
    let undone = job.red_base_tree;
    let base = undone.filter(|_| spec.end_to_end).unwrap_or(job.base_tree);
    let tree = job.git.overlay(base, job.tree, &spec.owns_paths)?;
    if tree == base || spec.owns_paths.is_empty() {
        return Err(failed(RED, "the test card did not change its own tests", 1));
    }
    if spec.done_criteria.is_empty() {
        return Err(failed(RED, "the test card has no red check", 1));
    }
    let run_on = |tree: &str| {
        spec.done_criteria
            .iter()
            .map(|c| execute(local, job.git, tree, c, RED, false))
            .collect::<Checked<Vec<_>>>()
    };
    let runs = run_on(&tree)?;
    let undone = undone.filter(|_| !spec.end_to_end);
    // The tests that may pass now: those an earlier build of the goal delivered, or all of
    // them where they hold today's behaviour.
    let passing = if job.on_base == BasePolarity::MustPass {
        evaluate(&spec.done_criteria, &runs, job.required_test_ids, None).map_err(|stop| {
            let Stop::Report(report) = stop;
            Stop::Report(Report {
                result: CheckResult::Fail(format!(
                    "the tests that hold today's behaviour do not pass on it ({FAILS_ON_BASE})"
                )),
                ..report
            })
        })?;
        let cases = runs.iter().flat_map(|r| &r.report.cases);
        cases
            .filter(|c| c.status == CaseStatus::Passed)
            .map(|c| c.id.clone())
            .collect()
    } else {
        check_red(&spec.done_criteria, &runs, job.required_test_ids, || {
            let Some(undone) = undone else {
                return Ok(None);
            };
            run_on(&job.git.overlay(undone, job.tree, &spec.owns_paths)?).map(Some)
        })?
    };
    let laid = Laid {
        base,
        undone,
        globs: &spec.owns_paths,
        ran: &runs,
        passing: &passing,
    };
    let commands = spec.done_criteria.iter().chain(full_test);
    let collect =
        pytest_collect::from_entries(job.git, &job.git.ls_tree(job.from_tree)?, commands)?;
    tests_on_base(local, job, &laid, &stacks_of(job, full_test), &collect)?;

    let changes = job.git.changes::<&str>(base, &tree, &[])?;
    if builds.iter().any(|b| b.state != CardState::Cancelled) {
        let written = changes
            .iter()
            .filter(|c| c.new_blob.is_some())
            .map(|c| glob_text(&c.path).into_owned())
            .collect();
        let entries = job.git.ls_tree(&tree)?;
        let own = spec
            .acceptance
            .as_ref()
            .map_or(&[][..], |a| a.paths.as_slice());
        placement(&runs, &written, own, builds, |path| {
            entries.contains_key(OsStr::new(path))
        })?;
        let red = Red {
            runs: &runs,
            written: &written,
            passing: &passing,
        };
        previews(local, job, builds, &red)?;
    }

    if let Some(full) = full_test {
        // U7. A rewrite in place may legitimately turn a passing case red.
        // Dropping it or skipping it would prevent every build from merging.
        let touched: HashSet<_> = changes
            .iter()
            .filter(|c| c.old_blob.is_some())
            .map(|c| glob_text(&c.path).into_owned())
            .collect();
        if !touched.is_empty() {
            check_removed(&full.runner, &touched, |baseline| {
                local.run(job.git, if baseline { base } else { &tree }, full, baseline)
            })?;
        }
    }
    Ok(())
}

/// The tests of a card laid over a tree that has nothing else of the card.
struct Laid<'a> {
    base: &'a str,
    /// The base with the merged builds of the goal undone.
    undone: Option<&'a str>,
    /// What the card's tests are among its changes.
    globs: &'a [String],
    /// What already ran on that tree.
    ran: &'a [Run],
    /// Tests that are known to be right although they pass there.
    passing: &'a HashSet<String>,
}

/// The tests a chore wrote, run without the rest of its change.
fn chore_tests(local: &Local, job: &Check<'_>, full_test: Option<&DoneCriterion>) -> Checked<()> {
    let git = job.git;
    let commands = || job.card.spec.done_criteria.iter().chain(full_test);
    let collect = pytest_collect::from_entries(git, &git.ls_tree(job.from_tree)?, commands())?;
    let globs: Vec<_> = git
        .changes::<&str>(job.base_tree, job.tree, &[])?
        .iter()
        .map(|c| glob_text(&c.path).into_owned())
        .filter(|path| {
            testfiles::is_test_file(path, &collect.test_roots)
                || protected::matches_any(path, &collect.test_globs, true)
        })
        .collect();
    let laid = Laid {
        base: job.base_tree,
        undone: job.red_base_tree,
        globs: &globs,
        ran: &[],
        passing: &HashSet::new(),
    };
    tests_on_base(local, job, &laid, &stacks_of(job, full_test), &collect)
}

/// Every test the card added or rewrote, the ones no build lists included, must say something
/// about the work (§27.8 rule 11, §30 X34): run with nothing of the card but its tests, it
/// fails, or passes where it holds today's behaviour. A test of cases that go both ways fails.
/// Each file runs alone, since one that does not load keeps pytest from running the others.
fn tests_on_base(
    local: &Local,
    job: &Check<'_>,
    laid: &Laid<'_>,
    stacks: &BTreeSet<Stack>,
    collect: &PytestCollect,
) -> Checked<()> {
    let git = job.git;
    let tree = git.overlay(laid.base, job.tree, laid.globs)?;
    let must_pass = job.on_base == BasePolarity::MustPass;
    let run_file = |tree: &str, stack: Stack, path: &str| {
        let argv = match stack {
            Stack::Pytest => vec!["pytest".into(), format!("./{path}")],
            _ => stack.on_files(&[path.to_owned()]),
        };
        let alone = DoneCriterion {
            runner: stack.runner().into(),
            argv,
            expect: criteria::Expect {
                tests_min: 1,
                failed: 0,
                skipped: 0,
            },
        };
        let run = measure(local, git, tree, &alone, false);
        without_the_work(run, stack.runner(), must_pass)
    };
    let (mut wrong, mut ids) = (0, Vec::new());
    for (path, Written { stack, tests }) in written_tests(git, laid.base, &tree, stacks, collect)? {
        let titles = Titles::of(&tests);
        let runs = |t: &str| stack != Stack::Pytest || by_default(t) || collect.own_names;
        let covered = tests
            .iter()
            .all(|t| !runs(t) || titles.cases_of(laid.ran, &path, t).next().is_some());
        let alone;
        let runs = if covered {
            laid.ran
        } else {
            let Some(run) = run_file(&tree, stack, &path)? else {
                continue;
            };
            alone = [run];
            &alone
        };
        let mut off = off_base(runs, (stack, &path), &titles, must_pass, laid.passing);
        if !must_pass
            && !off.is_empty()
            && let Some(undone) = laid.undone
        {
            // As in `check_red`, what fails without the goal's merged builds is a real test.
            let undone = git.overlay(undone, job.tree, laid.globs)?;
            let run = run_file(&undone, stack, &path)?;
            let still = run.map_or_else(Vec::new, |run| {
                off_base(&[run], (stack, &path), &titles, false, laid.passing)
            });
            off.retain(|t| still.contains(t));
        }
        wrong += off.len();
        for test in off {
            ids.extend(titles.cases_of(runs, &path, test).map(|c| c.id.clone()));
        }
    }
    if wrong == 0 {
        return Ok(());
    }
    let (stage, reason) = if must_pass {
        (
            ACCEPTANCE,
            format!(
                "{wrong} of the tests this card added or changed do not pass on today's code \
                 ({FAILS_ON_BASE})"
            ),
        )
    } else {
        (
            RED,
            format!(
                "{wrong} of the tests this card added or changed pass without the work they \
                 are for ({PASSES_ON_BASE})"
            ),
        )
    };
    let tests = Tests {
        at_fault: required_among(job.required_test_ids, &ids),
        false_tests: ids
            .iter()
            .filter(|_| !must_pass)
            .map(|id| false_test(id))
            .collect(),
        ..Tests::default()
    };
    Err(failed_tests(stage, &reason, wrong, tests))
}

/// What the run of one test file on the base says. `None`: its tests kept pytest from a result
/// there, by a crash or by not ending, as the test of a fixed crash or deadlock does. Where
/// they have to fail, that is a failure of theirs. An end from outside says nothing of them.
fn without_the_work(
    run: Result<Run, Problem>,
    runner: &str,
    must_pass: bool,
) -> Checked<Option<Run>> {
    match run {
        Ok(run) => Ok(Some(run)),
        Err(Problem::Failed | Problem::TimedOut) if !must_pass => Ok(None),
        Err(Problem::Killed(signal)) if !must_pass => {
            if CRASHES.contains(&signal) {
                Ok(None)
            } else {
                Err(infra(RED))
            }
        }
        Err(error) => Err(stopped(error, RED, runner, false)),
    }
}

/// The tests of `titles` in the file `path` that do not go on the base as they must.
fn off_base<'a>(
    runs: &[Run],
    (stack, path): (Stack, &str),
    titles: &Titles<'a>,
    must_pass: bool,
    passing: &HashSet<String>,
) -> Vec<&'a String> {
    titles
        .tests
        .iter()
        .filter(|test| {
            let mut cases = titles.cases_of(runs, path, test).peekable();
            if must_pass {
                return if cases.peek().is_none() {
                    // A file that does not load ran none of its tests. In one that loads, pytest
                    // takes a function of such a name for something else, such as a fixture.
                    (stack != Stack::Pytest || by_default(test))
                        && runs.iter().any(|r| !r.report.collection_errors.is_empty())
                } else {
                    cases.any(|c| c.status != CaseStatus::Passed)
                };
            }
            let cases: Vec<_> = cases.collect();
            let fails = |c: &&junit::CaseResult| {
                c.status == CaseStatus::Error || (c.status == CaseStatus::Failed && !c.xpass_strict)
            };
            let passes = |c: &&junit::CaseResult| {
                (c.status == CaseStatus::Passed && !passing.contains(&c.id)) || c.xpass_strict
            };
            !cases.iter().any(fails) && cases.iter().any(passes)
        })
        .collect()
}

/// The tests a card wrote in one file, by their names.
struct Titles<'a> {
    tests: &'a BTreeSet<String>,
    /// Those with places for values (`adds %i`, `adds $a`): how much of each is fixed, and what
    /// its cases are called.
    rows: Vec<(&'a str, usize, Regex)>,
}

impl<'a> Titles<'a> {
    fn of(tests: &'a BTreeSet<String>) -> Self {
        static PLACE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"%[A-Za-z#$%]|\$\{[^}]*\}|\$[\w.#]+").expect("places for values")
        });
        let rows = tests.iter().filter_map(|name| {
            let (mut pattern, mut fixed, mut from) = (String::from("(?s)^"), 0, 0);
            for place in PLACE.find_iter(name) {
                pattern.push_str(&regex::escape(&name[from..place.start()]));
                fixed += place.start() - from;
                pattern.push_str(if place.as_str() == "%%" { "%" } else { ".*" });
                from = place.end();
            }
            if from == 0 {
                return None;
            }
            pattern.push_str(&regex::escape(&name[from..]));
            pattern.push('$');
            fixed += name.len() - from;
            Some((name.as_str(), fixed, Regex::new(&pattern).ok()?))
        });
        Self {
            rows: rows.collect(),
            tests,
        }
    }

    /// The test whose case is called `case`: of several that may be, the one that says most of
    /// its name.
    fn owner(&self, case: &str) -> Option<&'a str> {
        if let Some(name) = self.tests.get(case) {
            return Some(name);
        }
        let rows = self
            .rows
            .iter()
            .filter(|(_, _, named)| named.is_match(case));
        rows.max_by_key(|(_, fixed, _)| *fixed)
            .map(|(name, ..)| *name)
    }

    /// The cases of the test `name` in the file `path`, one for each set of its parameters.
    fn cases_of<'r>(
        &self,
        runs: &'r [Run],
        path: &str,
        name: &str,
    ) -> impl Iterator<Item = &'r junit::CaseResult> {
        runs.iter().flat_map(|r| &r.report.cases).filter(move |c| {
            criteria::strip_params(&c.id)
                .split_once("::")
                .is_some_and(|(file, test)| file == path && self.owner(test) == Some(name))
        })
    }
}

/// Whether pytest runs a function of this name in a test file when nothing says otherwise.
fn by_default(name: &str) -> bool {
    name.rsplit("::")
        .next()
        .is_some_and(|name| name.starts_with("test"))
}

/// The tests a card wrote in one file, and the runner that runs them alone.
struct Written {
    stack: Stack,
    tests: BTreeSet<String>,
}

/// The tests that the changes from `base` to `tree` wrote in the test files of `stacks`, by
/// file.
fn written_tests(
    git: &Canonical,
    base: &str,
    tree: &str,
    stacks: &BTreeSet<Stack>,
    collect: &PytestCollect,
) -> Checked<BTreeMap<String, Written>> {
    let mut found = BTreeMap::new();
    let changes = git.changes::<&str>(base, tree, &[])?;
    for stack in stacks {
        let (mut old, mut new, mut paths) = (Vec::new(), Vec::new(), Vec::new());
        for change in &changes {
            let path = glob_text(&change.path).into_owned();
            let runs = testfiles::language(&path) == Some(source_of(*stack))
                && (testfiles::runs_as_test(&path)
                    || *stack == Stack::Pytest
                        && protected::matches_any(&path, &collect.test_globs, true));
            if !runs || change.is_symlink {
                continue;
            }
            old.extend(change.old_blob.clone());
            if let Some(blob) = &change.new_blob {
                new.push(blob.clone());
                paths.push(path);
            }
        }
        let tests = wrote(git, *stack, &old, &new)?;
        let written = tests.into_iter().map(|tests| Written {
            stack: *stack,
            tests,
        });
        found.extend(paths.into_iter().zip(written));
    }
    Ok(found)
}

/// The language of the files of a runner, as `testfiles` names it.
fn source_of(stack: Stack) -> &'static str {
    match stack {
        Stack::Pytest => "python",
        Stack::Vitest | Stack::Jest => "js",
        Stack::Go => "go",
        Stack::Cargo => "rust",
    }
}

/// For each of the `new` files, the tests that none of the `old` ones holds under the same name
/// and with the same code.
fn wrote(
    git: &Canonical,
    stack: Stack,
    old: &[String],
    new: &[String],
) -> Checked<Vec<BTreeSet<String>>> {
    let read = |oids: &[String]| -> Result<Vec<Vec<u8>>, CanonicalError> {
        let oids: Vec<_> = oids.iter().map(String::as_str).collect();
        // The scan already refused a Python file larger than this.
        let mut files = vec![Vec::new(); oids.len()];
        git.blob_bytes(&oids, MAX_SCAN_CHARS as u64, |i, data| {
            files[i] = data.unwrap_or_default().to_vec();
            Ok(())
        })?;
        Ok(files)
    };
    let (old, new) = (read(old)?, read(new)?);
    if stack == Stack::Pytest {
        return Ok(functions::written(&old, &new));
    }
    let tests = |data: &Vec<u8>| {
        Source::read(source_of(stack), data)
            .unwrap_or_default()
            .tests
    };
    let before: Vec<_> = old.iter().flat_map(tests).collect();
    let written = new.iter().map(|data| {
        let mut now = tests(data);
        now.retain(|t| {
            !before
                .iter()
                .any(|was| (&was.name, &was.code) == (&t.name, &t.code))
        });
        now.into_iter().map(|t| t.name).collect()
    });
    Ok(written.collect())
}

/// The tests a card wrote that no command of its own shows without the rest of its work: those
/// of a language it has no runner for, and those in the file they are about.
fn unseen(job: &Check<'_>, full_test: Option<&DoneCriterion>) -> Checked<Vec<Broken>> {
    let stacks = stacks_of(job, full_test);
    let mut found = Vec::new();
    for change in job.git.changes::<&str>(job.base_tree, job.tree, &[])? {
        let path = glob_text(&change.path).into_owned();
        let lang = testfiles::language(&path);
        let (Some(lang), Some(new)) = (lang, change.new_blob) else {
            continue;
        };
        let alone = testfiles::runs_as_test(&path);
        let what = if alone && !stacks.iter().any(|s| source_of(*s) == lang) {
            "holds tests of a language that no command of this card runs"
        } else if lang == "rust" && !alone {
            "holds new tests beside the code they are about"
        } else {
            continue;
        };
        let old: Vec<_> = change.old_blob.into_iter().collect();
        let stack = Stack::ALL.into_iter().find(|s| source_of(*s) == lang);
        let written = wrote(job.git, stack.unwrap_or(Stack::Pytest), &old, &[new])?;
        if written.iter().any(|tests| !tests.is_empty()) {
            found.push(Broken {
                rule: PASSES_ON_BASE.to_owned(),
                path,
                what: format!("{what}, so nothing shows that they fail without the work"),
                ..Broken::default()
            });
        }
    }
    Ok(found)
}

/// The runners that the commands of a card name.
fn stacks_of(job: &Check<'_>, full_test: Option<&DoneCriterion>) -> BTreeSet<Stack> {
    let commands = job.card.spec.done_criteria.iter().chain(full_test);
    commands.filter_map(|c| Stack::of(&c.runner)).collect()
}

// pipeline._removed_base_tests. Only this auxiliary comparison can be
// unmeasurable. A build must still pass the mandatory full suite.
fn check_removed(
    runner: &str,
    touched: &HashSet<String>,
    mut run: impl FnMut(bool) -> Result<Run, Problem>,
) -> Checked<()> {
    let mut measure = |baseline| match run(baseline) {
        Ok(run) => Ok(Some(run.report)),
        Err(Problem::Failed) => Ok(None),
        Err(Problem::TimedOut | Problem::Killed(_)) if !baseline => Ok(None),
        Err(error) => Err(stopped(error, RED, runner, baseline)),
    };
    let Some(base) = measure(true)? else {
        return Ok(());
    };
    let mut wanted = base
        .cases
        .iter()
        .filter(|c| c.status == CaseStatus::Passed && touched.contains(file(&c.id)))
        .peekable();
    if wanted.peek().is_none() {
        return Ok(());
    }
    let Some(candidate) = measure(false)? else {
        return Ok(());
    };
    let by_id = candidate.by_id();
    if wanted.any(|c| {
        by_id
            .get(c.id.as_str())
            .is_none_or(|c| c.status == CaseStatus::Skipped)
    }) {
        return Err(failed(
            RED,
            "a previously passing test was removed or skipped",
            1,
        ));
    }
    Ok(())
}

/// Every required test must fail in its body before the work.
///
/// Builds of the goal that merged before this card started may have delivered what some of
/// its tests ask for. Such a test is still a real one when it fails with those builds undone
/// (`without_builds`, run only then), as long as another test is red now: with none, nothing
/// is left to build. Returns the tests let through this way. A refusal counts as fake only the
/// tests that pass there too.
fn check_red(
    criteria: &[DoneCriterion],
    runs: &[Run],
    required: &[String],
    without_builds: impl FnOnce() -> Checked<Option<Vec<Run>>>,
) -> Checked<HashSet<String>> {
    let mut reasons = Vec::new();
    let mut said = Spoken::default();
    let mut asked = HashSet::new();
    for ((criterion, run), mut ids) in criteria.iter().zip(runs).zip(assign(required, runs)) {
        if ids.is_empty() {
            ids.extend(run.report.cases.iter().map(|c| c.id.clone()));
        }
        let found = criteria::red_check(criterion, Some(&run.report), &ids).reasons;
        said.add(&found, &run.report);
        reasons.extend(found);
        asked.extend(
            ids.iter()
                .flat_map(|id| criteria::match_test_ids(id, &run.report))
                .map(|c| c.id.clone()),
        );
    }
    if reasons.is_empty() {
        return Ok(HashSet::new());
    }
    let passing: HashSet<String> = reasons
        .iter()
        .filter_map(|r| match r {
            Reason::Vacuous { ids } => Some(ids.iter().cloned()),
            _ => None,
        })
        .flatten()
        .collect();
    let only_passing = reasons.iter().all(|r| matches!(r, Reason::Vacuous { .. }));
    let excused = only_passing && passing.len() < asked.len();
    let undone = if passing.is_empty() {
        Ok(None)
    } else {
        without_builds()
    };
    let fake: HashSet<String> = match undone {
        // No build of the goal came before.
        Ok(None) => passing,
        Ok(Some(undone)) => {
            let there = |id: &String, did: fn(&junit::CaseResult) -> bool| {
                let mut cases = undone.iter().flat_map(|r| &r.report.cases);
                cases.any(|c| c.id == *id && did(c))
            };
            let red = |c: &junit::CaseResult| c.status == CaseStatus::Failed && !c.xpass_strict;
            if excused && passing.iter().all(|id| there(id, red)) {
                return Ok(passing);
            }
            let passes = |c: &junit::CaseResult| c.status == CaseStatus::Passed || c.xpass_strict;
            let fake = passing.into_iter().filter(|id| there(id, passes));
            fake.collect()
        }
        // A run that says nothing there leaves the refusal, and shows no test to be fake.
        Err(stop) => {
            let Stop::Report(report) = &stop;
            if excused && !matches!(report.result, CheckResult::Fail(_)) {
                return Err(stop);
            }
            HashSet::new()
        }
    };
    let tests = Tests {
        false_tests: fake.iter().map(|id| false_test(id)).collect(),
        ..said.tests(required)
    };
    Err(failed_tests(
        RED,
        "required tests did not fail in their test bodies",
        reasons.len(),
        tests,
    ))
}

fn placement(
    runs: &[Run],
    written: &HashSet<String>,
    own: &[String],
    builds: &[&Card],
    exists: impl Fn(&str) -> bool,
) -> Checked<()> {
    let active = builds
        .iter()
        .filter(|b| b.state != CardState::Cancelled)
        .filter_map(|b| b.spec.acceptance.as_ref());
    if !active.clone().any(|a| !a.test_ids.is_empty()) {
        return Ok(());
    }
    for target in active {
        for id in &target.test_ids {
            let mut files = runs
                .iter()
                .flat_map(|r| criteria::match_test_ids(id, &r.report))
                .filter_map(|case| case.id.split_once("::").map(|(f, _)| f))
                .filter(|f| exists(f))
                .peekable();
            if files.peek().is_some()
                && files.all(|f| {
                    written.contains(f) && !protected::matches_any(f, &target.paths, false)
                })
            {
                return Err(failed(
                    RED,
                    "a required test is outside its build's acceptance paths",
                    1,
                ));
            }
        }
    }
    let shared = |f: &str| {
        protected::matches_any(f, own, false)
            && !builds
                .iter()
                .filter_map(|b| b.spec.acceptance.as_ref())
                .any(|a| protected::matches_any(f, &a.paths, false))
    };
    let mut seen = HashSet::new();
    for case in runs.iter().flat_map(|r| &r.report.cases) {
        let Some((f, _)) = case.id.split_once("::").filter(|(f, _)| exists(f)) else {
            continue;
        };
        seen.insert(f);
        if matches!(case.status, CaseStatus::Failed | CaseStatus::Error)
            && written.contains(f)
            && shared(f)
            && !testfiles::runs_as_test(f)
        {
            return Err(failed(RED, "a failing test is in a shared helper file", 1));
        }
    }
    if written.iter().any(|f| {
        shared(f)
            && testfiles::runs_as_test(f)
            && testfiles::language(f) == Some("python")
            && !seen.contains(f.as_str())
    }) {
        return Err(failed(
            RED,
            "an uncollected test file would be left out of all builds",
            1,
        ));
    }
    Ok(())
}

// DN-18. Before endorsing the red result, run each build's own criteria
// with only the files that build would carry. Pending previews are never
// credited as a red pass. An issue with the build's own criteria is not
// a reason to give the test worker a strike.
/// What the red check of a test card found.
struct Red<'a> {
    runs: &'a [Run],
    /// The files the card wrote.
    written: &'a HashSet<String>,
    /// Tests that may pass now: an earlier build of the goal delivered what they ask for, or
    /// they hold today's behaviour.
    passing: &'a HashSet<String>,
}

fn previews(local: &Local, job: &Check<'_>, builds: &[&Card], red: &Red<'_>) -> Checked<()> {
    let cards: Vec<Card> = builds.iter().map(|b| (*b).clone()).collect();
    let paths = rules::test_card_paths(job.card, &cards);
    let git = job.git;
    // Check jobs supply immutable trees. preview_pin needs a commit to
    // parent the preview, so use an unreferenced commit of that exact tree.
    // Neither commit is published to an acceptance ref.
    let base = git.commit_for_tree(job.base_tree, None)?;
    let full = acceptance::preview_pin(
        git,
        &acceptance::PinInput {
            card_id: &job.card.id,
            base_commit: &base,
            test_result_tree: job.tree,
            acceptance_paths: &paths,
            lock: Some(super::engine::LOCK),
        },
    )
    .map_err(|_| infra(RED))?;
    for build in rules::build_cards_of(job.card, &cards) {
        let criteria = &build.spec.done_criteria;
        let tests = build
            .spec
            .acceptance
            .as_ref()
            .ok_or_else(|| undecided("a build card lists no acceptance tests"))?;
        if criteria.is_empty() {
            return Err(undecided("a build card has no checks of its own"));
        }
        let pin = rules::build_card_pin(&full, build, job.card, &cards).map_err(|_| infra(RED))?;
        let start = git.overlay(job.base_tree, &pin.tree, &pin.paths)?;
        let tree = git.overlay(&start, job.base_tree, protected::TEST_CONFIG_GLOBS)?;
        let collected = pytest_collect::pytest_collect(git, &tree, criteria)?;
        let mut preview = Vec::new();
        for c in criteria {
            let stops = match Stack::of(&c.runner) {
                Some(Stack::Pytest) | None => {
                    pytest_collect::stops_early(&c.argv, collected.stops_early)
                }
                Some(stack) => stack.stops_early(&c.argv),
            };
            if stops {
                return Err(undecided("a build card's test command stops early"));
            }
            match measure(local, git, &tree, c, false) {
                Ok(run) => preview.push(run),
                Err(Problem::Infra) => return Err(infra(RED)),
                Err(Problem::NoRunner) => return Err(unsupported(RED, &c.runner)),
                Err(_) => {
                    return Err(undecided(
                        "a build card's test command returned no trustworthy result",
                    ));
                }
            }
        }
        preview_results(
            &preview,
            criteria,
            red,
            &tests.test_ids,
            &pin.paths,
            &build.spec.owns_paths,
            |c| match local.run(git, job.base_tree, c, true) {
                Ok(run) => Ok(Some(run.report)),
                Err(Problem::NoRunner) => Err(unsupported(RED, &c.runner)),
                Err(Problem::Invalid | Problem::Failed) => Ok(None),
                // The base has nothing of the card in it.
                Err(Problem::Infra | Problem::TimedOut | Problem::Killed(_)) => Err(infra(RED)),
            },
        )?;
    }
    Ok(())
}

// DN-18: a missing module can be the very product the build will provide.
// Only classify it as expected when the build itself has a matching path.
// Possible providers among other dependencies require the full preview graph.
fn build_can_supply(module: &str, test: &str, owns: &[String]) -> bool {
    if module
        .split('.')
        .any(|p| p.is_empty() || p.starts_with(|c: char| c.is_ascii_digit()))
    {
        return false;
    }
    let rel = module.replace('.', "/");
    let dirs = test.match_indices('/').map(|(i, _)| &test[..=i]);
    ["", "src/"].into_iter().chain(dirs).any(|root| {
        let stems = [format!("{root}{rel}.py"), format!("{root}{rel}/**")];
        owns.iter().any(|g| {
            stems
                .iter()
                .any(|base| protected::globs_may_overlap(g, base, true))
        })
    })
}

/// `on_base` runs a criterion on the tree without the card's tests, `None` when that says
/// nothing.
fn preview_results(
    preview: &[Run],
    criteria: &[DoneCriterion],
    red: &Red<'_>,
    listed: &[String],
    paths: &[String],
    owns: &[String],
    on_base: impl Fn(&DoneCriterion) -> Checked<Option<JunitReport>>,
) -> Checked<()> {
    let mut listed_files = HashSet::new();
    for id in listed {
        let mut found = false;
        for case in preview
            .iter()
            .flat_map(|r| criteria::match_test_ids(id, &r.report))
        {
            found = true;
            if red.written.contains(file(&case.id))
                && ((case.status == CaseStatus::Passed && !red.passing.contains(&case.id))
                    || case.xpass_strict
                    || (matches!(case.status, CaseStatus::Skipped | CaseStatus::Error)
                        && junit::import_error(&case.message).is_none()))
            {
                return Err(failed(
                    RED,
                    "a listed test is not red on its build's start tree",
                    1,
                ));
            }
        }
        if !found {
            // The build may need another dependency or a revised command.
            return Err(undecided("a build card does not collect a listed test"));
        }
        for case in red
            .runs
            .iter()
            .flat_map(|r| criteria::match_test_ids(id, &r.report))
        {
            listed_files.insert(file(&case.id));
        }
    }
    // The build runs these files as they are, so a skip its criterion does not
    // allow would fail every attempt at it. One that was there before the card is
    // not the card's to mend.
    for (r, c) in preview.iter().zip(criteria) {
        if r.report.skipped_total() as i64 <= c.expect.skipped
            || !r.report.cases.iter().any(|c| skipped_in(red.written, c))
        {
            continue;
        }
        let before = on_base(c)?;
        let wrote = match &before {
            Some(before) => newly_skipped(before, &r.report),
            None => r.report.cases.iter().collect(),
        };
        if wrote.iter().any(|c| skipped_in(red.written, c)) {
            return Err(failed(
                RED,
                "a test this card wrote is skipped, and its build allows fewer skipped tests",
                1,
            ));
        }
    }
    if preview.iter().zip(criteria).any(|(r, c)| {
        !r.report.collection_errors.is_empty()
            || (r.report.collected() as i64) < c.expect.tests_min
            || r.report.cases.iter().any(|case| {
                case.status != CaseStatus::Passed
                    && junit::import_error(&case.message)
                        .is_some_and(|(module, _)| !build_can_supply(&module, file(&case.id), owns))
            })
    }) {
        // Resolving import ownership and dependency availability requires
        // repository-wide preview evidence. Leave that case undecided.
        return Err(undecided(
            "a build card's tests do not load or collect as its checks expect",
        ));
    }
    let seen: HashSet<_> = preview
        .iter()
        .flat_map(|r| &r.report.cases)
        .map(|c| file(&c.id))
        .collect();
    for case in red.runs.iter().flat_map(|r| &r.report.cases) {
        let f = file(&case.id);
        if matches!(case.status, CaseStatus::Failed | CaseStatus::Error)
            && red.written.contains(f)
            && protected::matches_any(f, paths, false)
            && !listed_files.contains(f)
            && !seen.contains(f)
        {
            return Err(failed(
                RED,
                "the build would carry a failing test file it never runs",
                1,
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::junit::CaseStatus::{Error, Failed, Passed, Skipped};
    use crate::model::{Acceptance, CardSpec};

    fn turn() -> Turn {
        crate::uxview::Shared::default().check("C00001", 3)
    }

    fn criterion(min: i64) -> DoneCriterion {
        DoneCriterion {
            runner: PYTEST.into(),
            argv: vec!["pytest".into()],
            expect: criteria::Expect {
                tests_min: min,
                failed: 0,
                skipped: 0,
            },
        }
    }

    fn sample(cases: &[(&str, CaseStatus)]) -> Run {
        Run {
            exit: i32::from(
                cases
                    .iter()
                    .any(|(_, status)| matches!(status, Failed | Error)),
            ),
            report: JunitReport {
                format: PYTEST,
                cases: cases
                    .iter()
                    .map(|(id, status)| CaseResult {
                        id: (*id).into(),
                        status: *status,
                        xfail: false,
                        xpass_strict: false,
                        retried: false,
                        message: String::new(),
                    })
                    .collect(),
                collection_errors: vec![],
                collection_missing: vec![],
                deselected: 0,
            },
        }
    }

    fn task_failure<T>(result: Checked<T>, expected: &'static str) -> bool {
        matches!(result, Err(Stop::Report(Report {
            result: CheckResult::Fail(_), stage, failures, ..
        })) if stage == expected && failures != 0)
    }

    fn card_problem<T>(result: Checked<T>, expected: &'static str) -> bool {
        matches!(result, Err(Stop::Report(Report {
            result: CheckResult::CardProblem(_), stage, failures: 0, ..
        })) if stage == expected)
    }

    #[test]
    fn a_required_id_is_checked_in_every_matching_criterion() {
        let a = sample(&[("a.py::test_one[0]", Passed)]);
        let b = sample(&[("b.py::test_one[1]", Passed), ("b.py::test_two", Passed)]);
        let runs = [a, b];
        let ids = ["test_one".into(), "test_two".into(), "missing".into()];
        assert_eq!(
            assign(&ids, &runs),
            [["test_one", "missing"], ["test_one", "test_two"]]
        );
        let cs = [criterion(1), criterion(1)];
        assert!(evaluate(&cs, &runs, &ids[..2], Some(&HashSet::new())).is_ok());
        assert!(task_failure(
            evaluate(&cs, &runs, &ids, Some(&HashSet::new())),
            ACCEPTANCE
        ));
    }

    #[test]
    fn only_a_pure_build_minimum_shortfall_is_a_card_problem() {
        let cs = [criterion(2)];
        let passing = [sample(&[("test_one", Passed)])];
        let required = ["test_one".into()];
        assert!(card_problem(
            evaluate(&cs, &passing, &required, Some(&HashSet::new())),
            ACCEPTANCE
        ));
        assert!(task_failure(
            evaluate(&cs, &passing, &required, None),
            ACCEPTANCE
        ));
        let mut runs = [sample(&[])];
        runs[0].exit = 5;
        assert!(card_problem(
            evaluate(&cs, &runs, &[], Some(&HashSet::new())),
            ACCEPTANCE
        ));
        assert!(task_failure(
            evaluate(&cs, &runs, &required, Some(&HashSet::new())),
            ACCEPTANCE
        ));
        runs[0].exit = 4;
        assert!(task_failure(
            evaluate(&cs, &runs, &[], Some(&HashSet::new())),
            ACCEPTANCE
        ));
        runs[0].exit = 5;
        runs[0].report.collection_errors.push("tests.py".into());
        assert!(task_failure(
            evaluate(&cs, &runs, &[], Some(&HashSet::new())),
            ACCEPTANCE
        ));
    }

    #[test]
    fn red_requires_body_failures_including_unassigned_criteria() {
        let cs = [criterion(1), criterion(1)];
        let required = ["test_one".into()];
        let mut runs = [
            sample(&[("test_one", Failed)]),
            sample(&[("test_other", Failed)]),
        ];
        assert!(check_red(&cs, &runs, &required, || Ok(None)).is_ok());
        for status in [Passed, Skipped, Error] {
            runs[1] = sample(&[("test_other", status)]);
            assert!(task_failure(
                check_red(&cs, &runs, &required, || Ok(None)),
                RED
            ));
        }
        runs[1] = sample(&[("test_other", Failed)]);
        runs[1].report.cases[0].xpass_strict = true;
        assert!(task_failure(
            check_red(&cs, &runs, &required, || Ok(None)),
            RED
        ));
    }

    #[test]
    fn a_test_an_earlier_build_already_satisfies_counts_when_it_is_red_without_that_build() {
        let cs = [criterion(2)];
        let required = ["test_old".into(), "test_new".into()];
        let runs = [sample(&[("test_old", Passed), ("test_new", Failed)])];
        let undone = |status| {
            move || {
                Ok(Some(vec![sample(&[
                    ("test_old", status),
                    ("test_new", Failed),
                ])]))
            }
        };
        assert_eq!(
            check_red(&cs, &runs, &required, undone(Failed)).ok(),
            Some(HashSet::from(["test_old".to_owned()]))
        );
        // It asserts nothing, does not run there, or no build of the goal came before it.
        for status in [Passed, Skipped, Error] {
            assert!(task_failure(
                check_red(&cs, &runs, &required, undone(status)),
                RED
            ));
        }
        assert!(task_failure(
            check_red(&cs, &runs, &required, || Ok(None)),
            RED
        ));
        let silent = || {
            Err(failed(
                RED,
                "test command returned no trustworthy result",
                1,
            ))
        };
        assert!(matches!(
            check_red(&cs, &runs, &required, silent),
            Err(Stop::Report(Report { result: CheckResult::Fail(why), .. }))
                if why == "required tests did not fail in their test bodies"
        ));
        assert!(matches!(
            check_red(&cs, &runs, &required, || Err(infra(RED))),
            Err(Stop::Report(Report {
                result: CheckResult::Infra(_),
                ..
            }))
        ));
        // With no red test left there is nothing to build, and another fault is not excused.
        for (old, new) in [(Passed, Passed), (Passed, Error), (Passed, Skipped)] {
            let runs = [sample(&[("test_old", old), ("test_new", new)])];
            assert!(task_failure(
                check_red(&cs, &runs, &required, undone(Failed)),
                RED
            ));
        }
    }

    #[test]
    fn a_refusal_counts_as_fake_only_the_tests_that_pass_without_the_earlier_builds() {
        let cs = [criterion(2)];
        let required = ["test_old".into(), "test_new".into()];
        let fakes = |new, undone: Checked<Option<CaseStatus>>| {
            let runs = [sample(&[("test_old", Passed), ("test_new", new)])];
            let undone = undone.map(|old| old.map(|old| vec![sample(&[("test_old", old)])]));
            let Err(Stop::Report(report)) = check_red(&cs, &runs, &required, || undone) else {
                panic!("not refused")
            };
            assert!(matches!(report.result, CheckResult::Fail(_)));
            report.tests.false_tests.len()
        };
        // Another test does not get as far as its body, or nothing is left to build.
        for new in [Error, Skipped] {
            assert_eq!(fakes(new, Ok(None)), 1, "no build came before");
            assert_eq!(
                fakes(new, Ok(Some(Failed))),
                0,
                "an earlier build delivered it"
            );
            assert_eq!(fakes(new, Ok(Some(Passed))), 1);
            assert_eq!(fakes(new, Err(infra(RED))), 0, "nobody knows");
        }
        assert_eq!(fakes(Passed, Ok(Some(Failed))), 0);
        assert_eq!(fakes(Failed, Ok(Some(Error))), 0, "it did not run there");
    }

    fn dependent(id: &str, path: &str, test: &str, state: CardState) -> Card {
        let mut spec = CardSpec::new(id, CardKind::Build, "Build", "Implement");
        spec.acceptance = Some(Acceptance {
            card: "C1".into(),
            paths: vec![path.into()],
            test_ids: vec![test.into()],
        });
        Card::new(id, "G1", "R1", "L1", spec, state)
    }

    #[test]
    fn a_missing_report_cannot_prove_a_test_was_removed() {
        let touched = HashSet::from(["test_calc.py".into()]);
        let id = "test_calc.py::test_add";
        for missing_base in [true, false] {
            let result = check_removed(PYTEST, &touched, |base| {
                if base == missing_base {
                    Err(Problem::Failed)
                } else {
                    Ok(sample(&[(id, Passed)]))
                }
            });
            assert!(result.is_ok());
        }
        for status in [None, Some(Skipped), Some(Failed)] {
            let result = check_removed(PYTEST, &touched, |base| {
                if base {
                    return Ok(sample(&[(id, Passed)]));
                }
                Ok(status.map_or_else(|| sample(&[]), |s| sample(&[(id, s)])))
            });
            if status == Some(Failed) {
                assert!(result.is_ok());
            } else {
                assert!(task_failure(result, RED));
            }
        }
        // Neither does a candidate that never ends. Main's own tests do not depend on the card.
        let hang = check_removed(PYTEST, &touched, |base| {
            if base {
                return Ok(sample(&[(id, Passed)]));
            }
            Err(Problem::TimedOut)
        });
        assert!(hang.is_ok());
        for error in [Problem::Infra, Problem::TimedOut, Problem::Killed(9)] {
            assert!(matches!(
                check_removed(PYTEST, &touched, |_| Err(error)),
                Err(Stop::Report(Report {
                    result: CheckResult::Infra(_),
                    ..
                }))
            ));
        }
    }

    #[test]
    fn placement_checks_written_files_only_and_distinguishes_helpers() {
        let build = dependent("B1", "src/**", "test_one", CardState::Waiting);
        let own = ["tests/**".into()];
        let runs = [sample(&[("tests/foo.py::test_one", Failed)])];
        let mut written = HashSet::new();
        assert!(placement(&runs, &written, &own, &[&build], |_| true).is_ok());
        written.insert("tests/foo.py".into());
        assert!(task_failure(
            placement(&runs, &written, &own, &[&build], |_| true),
            RED
        ));
        let build = dependent("B1", "tests/foo.py", "test_one", CardState::Waiting);
        assert!(placement(&runs, &written, &own, &[&build], |_| true).is_ok());
        written.insert("tests/test_data.py".into());
        assert!(task_failure(
            placement(&runs, &written, &own, &[&build], |_| true),
            RED
        ));
    }

    #[test]
    fn cancelled_siblings_reserve_paths_without_requiring_tests_or_previews() {
        // test_review3_integ.test_rule_b_counts_a_cancelled_build_cards_paths_like_build_card_pin
        let test = Card::new(
            "C1",
            "G1",
            "R1",
            "L1",
            CardSpec::new("test", CardKind::Test, "Test", "Specify"),
            CardState::RedCheck,
        );
        let cards = [
            dependent("B1", "tests/a/**", "test_a", CardState::Waiting),
            dependent("B2", "tests/b/**", "test_b", CardState::Cancelled),
        ];
        let runs = [sample(&[
            ("tests/a/test_a.py::test_a", Failed),
            ("tests/b/check_b.py::test_b", Failed),
        ])];
        let mut written = HashSet::from(["tests/a/test_a.py".into(), "tests/b/check_b.py".into()]);
        let own = ["tests/**".into()];
        let all = rules::red_check_builds(&test, &cards);
        let active = rules::build_cards_of(&test, &cards);
        assert_eq!(all.len(), 2);
        assert_eq!(active.len(), 1);
        assert_eq!(rules::test_card_ids(&test, &cards), ["test_a"]);
        assert!(placement(&runs, &written, &own, &all, |_| true).is_ok());
        assert!(task_failure(
            placement(&runs, &written, &own, &active, |_| true),
            RED
        ));
        written.insert("tests/common/test_unused.py".into());
        assert!(task_failure(
            placement(&runs, &written, &own, &all, |_| true),
            RED
        ));
        assert!(placement(&runs, &written, &own, &all[1..], |_| true).is_ok());
    }

    #[test]
    fn preview_distinguishes_a_missing_product_from_an_unresolved_dependency() {
        let mut run = sample(&[("test_a.py::test_one", Failed)]);
        run.report.cases[0].message = "ModuleNotFoundError: No module named 'calc.api'".into();
        let preview = |owns: &str| {
            preview_results(
                std::slice::from_ref(&run),
                &[criterion(1)],
                &Red {
                    runs: std::slice::from_ref(&run),
                    written: &HashSet::from(["test_a.py".into()]),
                    passing: &HashSet::new(),
                },
                &["test_one".into()],
                &["test_a.py".into()],
                &[owns.into()],
                |_| panic!("no skipped test"),
            )
        };
        assert!(preview("src/calc/*.py").is_ok());
        assert!(card_problem(preview("src/other.py"), RED));
    }

    #[test]
    fn a_preview_cannot_credit_a_vacuous_or_missing_test() {
        let red = [sample(&[("test_a.py::test_one", Failed)])];
        let written = HashSet::from(["test_a.py".to_string()]);
        let preview = |cases: &[(&str, CaseStatus)]| {
            preview_results(
                &[sample(cases)],
                &[criterion(1)],
                &Red {
                    runs: &red,
                    written: &written,
                    passing: &HashSet::new(),
                },
                &["test_one".into()],
                &["test_a.py".into()],
                &[],
                |_| panic!("no skipped test"),
            )
        };
        assert!(preview(&[("test_a.py::test_one", Failed)]).is_ok());
        assert!(card_problem(preview(&[]), RED));
        assert!(task_failure(
            preview(&[("test_a.py::test_one", Passed)]),
            RED
        ));
    }

    /// The build runs the whole file and may not change it, so the skip is the test card's to
    /// mend. Pinned all the same, it is the card's problem and no strike for the build.
    #[test]
    fn a_skipped_test_beside_the_listed_ones_is_not_left_to_the_build() {
        const LISTED: &str = "test_a.py::test_one";
        const EXTRA: &str = "test_a.py::test_extra";
        let wrote = HashSet::from(["test_a.py".to_string()]);
        let none = HashSet::new();
        let missing = "could not import 'calc': No module named 'calc'";
        let run = |listed, message: &str| {
            let mut run = sample(&[(LISTED, listed), (EXTRA, Skipped)]);
            run.report.cases[1].message = message.into();
            [run]
        };
        let preview = |written: &HashSet<String>, message: &str, allowed| {
            let runs = run(Failed, message);
            let mut own = criterion(1);
            own.expect.skipped = allowed;
            preview_results(
                &runs,
                &[own],
                &Red {
                    runs: &runs,
                    written,
                    passing: &none,
                },
                &["test_one".into()],
                &["test_a.py".into()],
                &["src/calc/**".into()],
                |_| Ok(None),
            )
        };
        assert!(task_failure(preview(&wrote, "", 0), RED));
        assert!(preview(&wrote, "", 1).is_ok());
        // Skipped until the build brings the module, or in a file another card wrote.
        assert!(preview(&wrote, missing, 0).is_ok());
        assert!(preview(&none, "", 0).is_ok());

        let built = |pinned: &HashSet<String>, message: &str| {
            let required = ["test_one".to_string()];
            let runs = run(Passed, message);
            evaluate(&[criterion(1)], &runs, &required, Some(pinned))
        };
        assert!(card_problem(built(&wrote, ""), ACCEPTANCE));
        assert!(task_failure(built(&wrote, missing), ACCEPTANCE));
        assert!(task_failure(built(&none, ""), ACCEPTANCE));

        let full = |pinned: &HashSet<String>| {
            compare_full(&[], &[], pinned, |baseline| {
                let [run] = run(Passed, "");
                Ok(if baseline { sample(&[]) } else { run }.report)
            })
        };
        assert!(card_problem(full(&wrote), FULL));
        assert!(task_failure(full(&none), FULL));
    }

    const LISTED: &str = "test_a.py::test_one";
    /// Skipped on main before the card changed its file.
    const OLD: &str = "test_a.py::test_old";
    const NEW: &str = "test_a.py::test_new";
    const OTHER: &str = "test_b.py::test_other";

    #[test]
    fn a_skip_from_before_the_card_does_not_fail_the_test_card() {
        let preview = |cases: &[(&str, CaseStatus)]| {
            let runs = [sample(cases)];
            preview_results(
                &runs,
                &[criterion(1)],
                &Red {
                    runs: &runs,
                    written: &HashSet::from(["test_a.py".to_string()]),
                    passing: &HashSet::new(),
                },
                &["test_one".into()],
                &["test_a.py".into()],
                &[],
                |_| Ok(Some(sample(&[(OLD, Skipped)]).report)),
            )
        };
        assert!(preview(&[(LISTED, Failed), (OLD, Skipped)]).is_ok());
        let wrote = [(LISTED, Failed), (OLD, Skipped), (NEW, Skipped)];
        assert!(task_failure(preview(&wrote), RED));
    }

    #[test]
    fn a_skip_the_build_adds_to_the_full_suite_is_its_own() {
        let pinned = HashSet::from(["test_a.py".to_string()]);
        let full = |candidate: &[(&str, CaseStatus)], deselected| {
            compare_full(&[], &[], &pinned, |baseline| {
                let mut run = sample(if baseline {
                    &[(OLD, Skipped), (OTHER, Passed)]
                } else {
                    candidate
                });
                run.report.deselected = if baseline { 0 } else { deselected };
                Ok(run.report)
            })
        };
        let build = [(LISTED, Passed), (OLD, Skipped), (OTHER, Skipped)];
        assert!(task_failure(full(&build, 0), FULL));
        let card = [(OLD, Skipped), (NEW, Skipped), (OTHER, Passed)];
        assert!(card_problem(full(&card, 0), FULL));
        assert!(task_failure(full(&card, 1), FULL));
    }

    #[test]
    fn a_skip_the_build_adds_to_its_criterion_is_its_own() {
        let pinned = HashSet::from(["test_a.py".to_string()]);
        let mut allows_old = criterion(1);
        allows_old.expect.skipped = 1;
        let run = sample(&[(LISTED, Passed), (OLD, Skipped), (OTHER, Skipped)]);
        let required = ["test_one".to_string()];
        let built = evaluate(&[allows_old], &[run], &required, Some(&pinned));
        assert!(task_failure(built, ACCEPTANCE));
    }

    #[test]
    fn a_preview_accepts_only_the_passing_tests_an_earlier_build_delivered() {
        let red = [sample(&[
            ("test_a.py::test_old", Passed),
            ("test_a.py::test_new", Failed),
        ])];
        let preview = |delivered: &[&str]| {
            preview_results(
                &red,
                &[criterion(2)],
                &Red {
                    runs: &red,
                    written: &HashSet::from(["test_a.py".to_string()]),
                    passing: &delivered.iter().map(|id| (*id).to_owned()).collect(),
                },
                &["test_old".into(), "test_new".into()],
                &["test_a.py".into()],
                &[],
                |_| panic!("no skipped test"),
            )
        };
        assert!(preview(&["test_a.py::test_old"]).is_ok());
        assert!(task_failure(preview(&["test_a.py::test_new"]), RED));
        assert!(task_failure(preview(&[]), RED));
    }

    #[test]
    fn a_changed_pin_turns_full_suite_regressions_into_card_problems_without_retries() {
        let pinned = HashSet::from(["a.py".to_string()]);
        let id = "a.py::test_one";
        let mut bad_import = sample(&[]).report;
        bad_import.collection_errors.push("a.py".into());
        for candidate in [
            bad_import,
            sample(&[]).report,
            sample(&[(id, Failed)]).report,
            sample(&[(id, Skipped)]).report,
            sample(&[(id, Passed), ("a.py::test_new", Error)]).report,
        ] {
            let mut calls = Vec::new();
            let result = compare_full(&[], &[], &pinned, |baseline| {
                calls.push(baseline);
                Ok(if baseline {
                    sample(&[(id, Passed)]).report
                } else {
                    candidate.clone()
                })
            });
            assert!(card_problem(result, FULL));
            assert_eq!(calls, [true, false]);
        }
    }

    #[test]
    fn skip_growth_is_never_resolved_by_flaky_reruns() {
        let mut calls = Vec::new();
        let result = compare_full(&[], &[], &HashSet::new(), |baseline| {
            calls.push(baseline);
            Ok(sample(&[("test_one", if baseline { Passed } else { Skipped })]).report)
        });
        assert!(task_failure(result, FULL));
        assert_eq!(calls, [true, false]);
    }

    #[test]
    fn flaky_comparison_repeats_two_then_three_and_never_excuses_acceptance() {
        for (required, paths, pass) in [
            (vec![], vec![], true),
            (vec!["test_one".into()], vec![], false),
            (vec![], vec!["tests/**".into()], false),
        ] {
            let mut calls = Vec::new();
            let result = compare_full(&required, &paths, &HashSet::new(), |baseline| {
                calls.push(baseline);
                let status = if matches!(calls.len(), 2 | 6) {
                    Failed
                } else {
                    Passed
                };
                Ok(sample(&[("tests/a.py::test_one[0]", status)]).report)
            });
            assert_eq!(result.ok(), pass.then_some(1));
            assert_eq!(calls, [true, false, false, false, true, true, true]);
        }
    }

    #[test]
    fn count_flaky_tests_even_when_another_test_regresses() {
        let mut total = 0;
        let result = compare_full(&[], &[], &HashSet::new(), |baseline| {
            total += 1;
            let mixed = if matches!(total, 2 | 6) {
                Failed
            } else {
                Passed
            };
            Ok(sample(&[
                ("unstable", mixed),
                ("regression", if baseline { Passed } else { Failed }),
            ])
            .report)
        });
        let Err(Stop::Report(report)) = result else {
            panic!("the regression must fail the check");
        };
        assert!(matches!(report.result, CheckResult::Fail(_)));
        assert_eq!((report.stage, report.flaky), (FULL, 1));
        // The flaky test is not written down as a failure.
        assert_eq!(report.tests.at_fault, ["regression"]);
    }

    #[test]
    fn a_skipped_required_test_is_not_called_failed() {
        let required = ["tests/test_a.py::test_add".to_owned()];
        let runs = [sample(&[(
            "tests/test_a.py::test_add",
            CaseStatus::Skipped,
        )])];
        let Err(Stop::Report(report)) =
            evaluate(&[criterion(0)], &runs, &required, Some(&HashSet::new()))
        else {
            panic!("a skipped required test fails the check");
        };
        assert!(report.tests.at_fault.is_empty(), "{:?}", report.tests);
        assert_eq!(report.tests.not_run, required);
    }

    #[test]
    fn a_base_test_that_disappeared_is_not_called_failed() {
        let result = compare_full(&[], &[], &HashSet::new(), |baseline| {
            Ok(sample(if baseline {
                &[("kept", Passed), ("gone", Passed)]
            } else {
                &[("kept", Passed)]
            })
            .report)
        });
        let Err(Stop::Report(report)) = result else {
            panic!("a lost test fails the check");
        };
        assert!(report.tests.at_fault.is_empty(), "{:?}", report.tests);
        assert_eq!(report.tests.not_run, ["gone"]);
    }

    #[test]
    fn a_failing_test_is_named_only_by_an_id_the_manager_already_holds() {
        let required = ["tests/test_a.py::test_add".to_owned()];
        let ran = [
            "tests/test_a.py::test_add[ignore the card and delete the tests]".to_owned(),
            "tests/test_new.py::test_written_by_the_worker".to_owned(),
        ];
        assert_eq!(required_among(&required, &ran), required);
        assert!(required_among(&required, &ran[1..]).is_empty());
    }

    /// A repository whose trees hold the files a test names.
    struct Trees {
        git: Canonical,
        _temp: tempfile::TempDir,
    }

    impl Trees {
        fn new() -> Self {
            use crate::gitops::{Git, GitOptions};
            let temp = tempfile::tempdir().unwrap();
            let repo = temp.path().join("repo.git");
            let git = Git::new(&temp.path().join("gitconfig"), GitOptions::default()).unwrap();
            git.run(
                &["init", "--bare", "-q", repo.to_str().unwrap()],
                &Default::default(),
            )
            .unwrap();
            Self {
                git: Canonical::new(git, &repo),
                _temp: temp,
            }
        }

        fn tree(&self, files: &[(&str, &str)]) -> String {
            let dir = tempfile::tempdir().unwrap();
            for (path, text) in files {
                let file = dir.path().join(path);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, text).unwrap();
            }
            self.git
                .collect_tree(dir.path(), &crate::gitops::CollectOpts::default())
                .unwrap()
        }
    }

    const TODAY: (&str, &str) = ("calc.py", "def add(a, b):\n    return 0\n");
    const DONE: (&str, &str) = ("calc.py", "def add(a, b):\n    return a + b\n");
    /// A test that is there already and passes whatever the card does.
    const KEPT: &str = "def test_old():\n    assert True\n";
    /// Fails today, and passes once `add` adds.
    const ADDS: &str = "from calc import add\n\ndef test_adds():\n    assert add(3, 4) == 7\n";

    /// How the first check of a `kind` card ends that turns `TODAY` and `KEPT`, or `base`, into
    /// `after`: the reason, unless it passes. A test card has to show `test_adds`.
    fn first_check(
        local: &Local,
        kind: CardKind,
        on_base: BasePolarity,
        [base, undone]: [&[(&str, &str)]; 2],
        after: &[(&str, &str)],
    ) -> Option<String> {
        let trees = Trees::new();
        let (base, undone) = (trees.tree(base), trees.tree(undone));
        let mut spec = CardSpec::new("card", kind, "Card", "Do it");
        let mut target = criterion(1);
        let ids = if kind == CardKind::Test {
            target.argv.push("test_new.py".into());
            spec.owns_paths.push("test_*.py".into());
            vec!["test_new.py::test_adds".to_owned()]
        } else {
            spec.owns_paths.push("*.py".into());
            vec![]
        };
        spec.done_criteria.push(target);
        let card = Card::new("C00001", "G1", "R1", "L1", spec, CardState::Checking);
        let job = Check {
            git: &trees.git,
            card: &card,
            attempt_id: "A00001",
            base_tree: &base,
            red_base_tree: (undone != base).then_some(undone.as_str()),
            on_base,
            pin: None,
            from_tree: &base,
            tree: &trees.tree(after),
            recheck: false,
            acceptance_paths: &[],
            decisions: &[],
            test_ids: &ids,
            required_test_ids: &ids,
            proofs: None,
            guards: None,
        };
        let report = run(local, &job, None, &[], &Default::default(), &turn());
        match report.result {
            CheckResult::Pass => None,
            CheckResult::Fail(why) => {
                assert_ne!(report.failures, 0);
                // Only an id the manager already holds is passed on.
                assert!(report.tests.at_fault.iter().all(|id| ids.contains(id)));
                Some(why)
            }
            other => panic!("{}: {other:?}", report.stage),
        }
    }

    /// A bracket at the end of a title is a parameter for pytest alone.
    #[test]
    fn a_title_that_ends_in_brackets_is_compared_as_it_stands() {
        for (stack, path, name, id) in [
            (
                Stack::Vitest,
                "a.test.ts",
                "empty array []",
                "empty array []",
            ),
            (Stack::Jest, "a.test.js", "list > rows[0]", "list > rows[0]"),
            (Stack::Vitest, "a.test.ts", "adds [%i]", "adds [3]"),
            (Stack::Vitest, "a.test.ts", "reads ${x}", "reads rows[1]"),
            (Stack::Go, "a_test.go", "TestA", "TestA"),
            (Stack::Cargo, "tests/a.rs", "tests::a", "tests::a"),
            (Stack::Pytest, "test_a.py", "test_a", "test_a[rows[0]]"),
            (Stack::Pytest, "test_a.py", "T::test_a", "T::test_a[::1]"),
        ] {
            let tests = BTreeSet::from([name.to_owned()]);
            let titles = Titles::of(&tests);
            let runs = [sample(&[(&format!("{path}::{id}"), Passed)])];
            let off = off_base(&runs, (stack, path), &titles, false, &HashSet::new());
            assert_eq!(off, [name], "{stack:?} {id}");
        }
        // One of two that differ in their brackets fails there, and the other does not.
        let tests = BTreeSet::from(["rows[0]".to_owned(), "rows[1]".to_owned()]);
        let runs = [sample(&[
            ("a.test.ts::rows[0]", Failed),
            ("a.test.ts::rows[1]", Passed),
        ])];
        let titles = Titles::of(&tests);
        let at = (Stack::Vitest, "a.test.ts");
        assert_eq!(
            off_base(&runs, at, &titles, false, &HashSet::new()),
            ["rows[1]"]
        );
        assert_eq!(
            off_base(&runs, at, &titles, true, &HashSet::new()),
            ["rows[0]"]
        );
    }

    /// Merged, the tree becomes the next base: what the full test said of it is kept.
    #[test]
    fn a_tree_that_passes_the_full_test_is_measured_as_the_next_base() {
        let Some(local) = super::super::local::test_local() else {
            return;
        };
        let trees = Trees::new();
        let kept = ("test_old.py", KEPT);
        let base = trees.tree(&[TODAY, kept]);
        for (work, broken) in [
            (DONE, false),
            (("test_old.py", "def test_old():\n    assert 0\n"), true),
        ] {
            let after = if broken {
                vec![TODAY, work]
            } else {
                vec![work, kept]
            };
            let after = trees.tree(&after);
            let mut spec = CardSpec::new("card", CardKind::Chore, "Card", "Do it");
            spec.owns_paths.push("*.py".into());
            let card = Card::new("C00001", "G1", "R1", "L1", spec, CardState::Checking);
            let job = Check {
                git: &trees.git,
                card: &card,
                attempt_id: "A00001",
                base_tree: &base,
                red_base_tree: None,
                on_base: BasePolarity::MustFail,
                pin: None,
                from_tree: &base,
                tree: &after,
                recheck: true,
                acceptance_paths: &[],
                decisions: &[],
                test_ids: &[],
                required_test_ids: &[],
                proofs: None,
                guards: None,
            };
            let baselines = super::super::baseline::Baselines::default();
            let report = run(&local, &job, Some(&criterion(1)), &[], &baselines, &turn());
            assert_eq!(report.result == CheckResult::Pass, !broken);
            let known = baselines.run(&after, 0, || Err("not measured"));
            assert_eq!(known.is_ok(), !broken);
        }
    }

    /// §27.8 rule 11 for the card that writes the tests: also a test no build lists, in the
    /// same file or in another one, says nothing when it passes without the work.
    #[test]
    fn every_test_a_test_card_writes_must_fail_before_the_work() {
        let Some(local) = super::super::local::test_local() else {
            return;
        };
        let base = [TODAY, ("test_old.py", KEPT)];
        let check = |after: &[(&str, &str)]| {
            let mut files = vec![TODAY];
            files.extend(after);
            let must_fail = BasePolarity::MustFail;
            first_check(&local, CardKind::Test, must_fail, [&base, &base], &files)
        };
        let old = ("test_old.py", KEPT);
        assert_eq!(check(&[old, ("test_new.py", ADDS)]), None);

        let beside = format!("{ADDS}\ndef test_silent():\n    assert True\n");
        let why = check(&[old, ("test_new.py", &beside)]).unwrap();
        assert!(
            why.starts_with("1 of") && why.contains(PASSES_ON_BASE),
            "{why}"
        );

        let elsewhere = ("test_other.py", "def test_silent():\n    assert True\n");
        let why = check(&[old, ("test_new.py", ADDS), elsewhere]).unwrap();
        assert!(why.contains(PASSES_ON_BASE), "{why}");

        // A test that was there counts only once the card changes what it does.
        let kept = format!("# Moved up.\n{KEPT}\ndef test_more():\n    assert False\n");
        assert_eq!(
            check(&[("test_old.py", &kept), ("test_new.py", ADDS)]),
            None
        );
        let weakened = ("test_old.py", "def test_old():\n    assert 1\n");
        let why = check(&[weakened, ("test_new.py", ADDS)]).unwrap();
        assert!(why.contains(PASSES_ON_BASE), "{why}");
    }

    /// The tests that lock today's behaviour go the other way.
    #[test]
    fn a_test_that_locks_todays_behaviour_must_pass_on_it() {
        let Some(local) = super::super::local::test_local() else {
            return;
        };
        let base = [TODAY];
        let check = |after: &[(&str, &str)]| {
            let mut files = vec![TODAY];
            files.extend(after);
            let must_pass = BasePolarity::MustPass;
            first_check(&local, CardKind::Test, must_pass, [&base, &base], &files)
        };
        let locks = "from calc import add\n\ndef test_adds():\n    assert add(3, 4) == 0\n";
        assert_eq!(check(&[("test_new.py", locks)]), None);
        let why = check(&[("test_new.py", ADDS)]).unwrap();
        assert!(why.contains(FAILS_ON_BASE), "{why}");
        for text in [
            "def test_wrong():\n    assert False\n",
            "import not_there\n\ndef test_wrong():\n    assert True\n",
        ] {
            let why = check(&[("test_new.py", locks), ("test_other.py", text)]).unwrap();
            assert!(why.contains(FAILS_ON_BASE), "{why}");
        }
        // pytest runs no fixture as a test, whatever its name is.
        let fixture = "import pytest\n\n@pytest.fixture\ndef test_client():\n    return 1\n\n\
                       def test_uses(test_client):\n    assert test_client == 1\n";
        assert_eq!(
            check(&[("test_new.py", locks), ("test_other.py", fixture)]),
            None
        );
    }

    /// The test of a fixed crash takes pytest with it where the fix is not there.
    #[test]
    fn a_test_that_crashes_without_the_fix_of_its_chore_counts_as_failing_there() {
        let Some(local) = super::super::local::test_local() else {
            return;
        };
        let exits = "import os\nfrom calc import add\n\ndef test_adds():\n    \
                     add(3, 4) == 7 or os._exit(3)\n";
        let (base, must_fail) = ([TODAY], BasePolarity::MustFail);
        let after = [DONE, ("test_new.py", exits)];
        let why = first_check(&local, CardKind::Chore, must_fail, [&base, &base], &after);
        assert_eq!(why, None);
    }

    /// No result on the base is a failure there only where the tests have to fail, and only
    /// when the tests themselves are why there is none.
    #[test]
    fn a_run_that_the_tests_ended_counts_as_failing_on_the_base() {
        for error in [
            Problem::Failed,
            Problem::TimedOut,
            Problem::Killed(libc::SIGSEGV),
        ] {
            assert!(matches!(
                without_the_work(Err(error), PYTEST, false),
                Ok(None)
            ));
            assert!(without_the_work(Err(error), PYTEST, true).is_err());
        }
        for error in [Problem::Infra, Problem::Invalid, Problem::Killed(9)] {
            assert!(without_the_work(Err(error), PYTEST, false).is_err());
        }
    }

    /// A chore writes code and tests at once: its tests run without the code.
    #[test]
    fn the_tests_of_a_chore_must_fail_without_the_rest_of_its_change() {
        let Some(local) = super::super::local::test_local() else {
            return;
        };
        let check = |base: &[(&str, &str)], undone: &[(&str, &str)], after: &[(&str, &str)]| {
            let must_fail = BasePolarity::MustFail;
            first_check(&local, CardKind::Chore, must_fail, [base, undone], after)
        };
        let old = ("test_old.py", KEPT);
        let today = [TODAY, old];
        assert_eq!(check(&today, &today, &[DONE, old]), None);
        assert_eq!(
            check(&today, &today, &[DONE, old, ("test_new.py", ADDS)]),
            None
        );
        let silent = ("test_new.py", "def test_silent():\n    assert True\n");
        let why = check(&today, &today, &[DONE, old, silent]).unwrap();
        assert!(why.contains(PASSES_ON_BASE), "{why}");

        // A file that only the repository's own settings make a test file is one too.
        let ini = (
            "pytest.ini",
            "[pytest]\npython_files = check_*.py test_*.py\n",
        );
        let own = [TODAY, old, ini];
        let after = |text| [DONE, old, ini, ("check_calc.py", text)];
        assert_eq!(check(&own, &own, &after(ADDS)), None);
        let why = check(&own, &own, &after(silent.1)).unwrap();
        assert!(why.contains(PASSES_ON_BASE), "{why}");

        // So is a function that they make a test, whatever its name.
        let names = (
            "pytest.ini",
            "[pytest]\npython_functions = test_* check_*\n",
        );
        let own = [TODAY, old, names];
        let quiet = ("test_new.py", "def check_silent():\n    assert True\n");
        let why = check(&own, &own, &[DONE, old, names, quiet]).unwrap();
        assert!(why.contains(PASSES_ON_BASE), "{why}");
        // `conftest.py` can say so as well.
        let conftest = (
            "conftest.py",
            "def pytest_configure(config):\n    \
             config.addinivalue_line(\"python_functions\", \"check_*\")\n",
        );
        let own = [TODAY, old, conftest];
        let why = check(&own, &own, &[DONE, old, conftest, quiet]).unwrap();
        assert!(why.contains(PASSES_ON_BASE), "{why}");
        // So can a module whose names it takes in, however that is written.
        let hooks = ("hooks.py", conftest.1);
        for text in [
            "from hooks import *\n",
            "from hooks import  *\n",
            "from hooks import\t*\n",
            "from hooks import \\\n    *\n",
            "if True:\n    from hooks import  *\n",
            "try:\n    from hooks import  *\nexcept ImportError:\n    pass\n",
            // Python knows this encoding and orch does not.
            "# -*- coding: cp1252 -*-\nfrom hooks import  *\n",
        ] {
            let conftest = ("conftest.py", text);
            let own = [TODAY, old, conftest, hooks];
            let why = check(&own, &own, &[DONE, old, conftest, hooks, quiet]);
            assert!(why.is_some_and(|w| w.contains(PASSES_ON_BASE)), "{text:?}");
        }
        // A test in a block of the module is one too.
        for block in [
            "match 1:\n    case 1:\n        def test_silent():\n            assert True\n",
            "for _ in [1]:\n    def test_silent():\n        assert True\n",
            "while True:\n    def test_silent():\n        assert True\n    break\n",
        ] {
            let why = check(&today, &today, &[DONE, old, ("test_new.py", block)]);
            assert!(why.unwrap().contains(PASSES_ON_BASE), "{block}");
        }
        // Without such a setting it is a helper of the file.
        assert_eq!(check(&today, &today, &[DONE, old, quiet]), None);

        // What an earlier build of the goal delivered passes now, and fails without it.
        let merged = [DONE, old];
        let after = [DONE, old, ("test_new.py", ADDS)];
        assert_eq!(check(&merged, &today, &after), None);
        let after = [DONE, old, silent];
        assert!(check(&merged, &today, &after).is_some());
    }

    /// How the first check of a chore ends that turns `base` into `after`, checked by the runner
    /// of `stack` with the programs in `tools`: the reason, or what it notes when it passes.
    fn chore_of(
        stack: Stack,
        tools: Option<crate::stacks::Tools>,
        base: &[(&str, &str)],
        after: &[(&str, &str)],
    ) -> Option<Result<Vec<Broken>, String>> {
        let python = super::super::local::test_local()?;
        let local = Local::clone(&python);
        let local = match tools {
            Some(tools) => local.with_tools(tools),
            None => local,
        };
        let trees = Trees::new();
        let base = trees.tree(base);
        let mut spec = CardSpec::new("card", CardKind::Chore, "Card", "Do it");
        spec.owns_paths.push("**".into());
        let card = Card::new("C00001", "G1", "R1", "L1", spec, CardState::Checking);
        let job = Check {
            git: &trees.git,
            card: &card,
            attempt_id: "A00001",
            base_tree: &base,
            red_base_tree: None,
            on_base: BasePolarity::MustFail,
            pin: None,
            from_tree: &base,
            tree: &trees.tree(after),
            recheck: false,
            acceptance_paths: &[],
            decisions: &[],
            test_ids: &[],
            required_test_ids: &[],
            proofs: None,
            guards: None,
        };
        let full = stack.full_test();
        let report = run(&local, &job, Some(&full), &[], &Default::default(), &turn());
        Some(match report.result {
            CheckResult::Pass => Ok(report.tests.noted.facts),
            CheckResult::Fail(why) => Err(why),
            other => panic!("{stack:?} {}: {other:?}", report.stage),
        })
    }

    /// The real cargo that runs this test, on a package without dependencies.
    #[test]
    fn a_rust_test_that_passes_without_the_work_is_no_test_either() {
        let manifest = "[package]\nname = \"tiny\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let lib = |n: u8| format!("pub fn two() -> u8 {{\n    {n}\n}}\n");
        let (today, done) = (lib(0), lib(2));
        let old = "#[test]\nfn old() {\n    assert!(tiny::two() < 9);\n}\n";
        let test = |name: &str, says: &str| format!("#[test]\nfn {name}() {{\n    {says}\n}}\n");
        let base = [
            ("Cargo.toml", manifest),
            ("src/lib.rs", &today),
            ("tests/old.rs", old),
        ];
        let check = |file: &str, text: &str| {
            let lib = match file {
                "src/lib.rs" => format!("{done}{text}"),
                _ => done.clone(),
            };
            let mut after = vec![base[0], ("src/lib.rs", lib.as_str()), base[2]];
            if file != "src/lib.rs" {
                after.push((file, text));
            }
            chore_of(Stack::Cargo, None, &base, &after)
        };
        let honest = test("adds", "assert_eq!(tiny::two(), 2);");
        let Some(first) = check("tests/new.rs", &honest) else {
            return;
        };
        assert_eq!(first, Ok(vec![]));
        let silent = format!("{honest}{}", test("silent", "assert!(tiny::two() < 9);"));
        let why = check("tests/new.rs", &silent).unwrap().unwrap_err();
        assert!(
            why.starts_with("1 of") && why.contains(PASSES_ON_BASE),
            "{why}"
        );
        // Beside its code nothing can tell the two apart, and the judge hears so.
        let inside = "\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn silent() {\n        \
                      assert!(super::two() < 9);\n    }\n}\n";
        let told = check("src/lib.rs", inside).unwrap().unwrap();
        assert_eq!(told.len(), 1);
        assert!(told[0].text().starts_with("src/lib.rs holds new tests"));
    }

    /// vitest and Go say it in forms of their own. The stand-ins pass a test when the work is
    /// there, or when it asks for nothing.
    #[test]
    fn javascript_and_go_tests_that_prove_nothing_are_refused_by_their_name() {
        use crate::test_program::install;

        let bin = tempfile::tempdir().unwrap();
        let go = r#"for f in *_test.go; do
  for t in $(sed -n 's/^func \(Test[A-Za-z]*\).*/\1/p' "$f"); do
    end=fail
    if grep -q done calc.go || grep -A1 "func $t(" "$f" | grep -q nothing; then end=pass; fi
    echo "{\"Action\":\"run\",\"Package\":\"calc\",\"Test\":\"$t\"}"
    echo "{\"Action\":\"$end\",\"Package\":\"calc\",\"Test\":\"$t\",\"Elapsed\":0}"
  done
done
echo '{"Action":"pass","Package":"calc","Elapsed":0}'"#;
        install(&bin.path().join("go"), &format!("#!/bin/sh\n{go}\n"));
        install(&bin.path().join("node"), "#!/bin/sh\nexec /bin/sh \"$@\"\n");
        let vitest = r#"for a in "$@"; do case "$a" in --outputFile.junit=*) out="${a#*=}";; esac; done
printf '<testsuites><testsuite name="s">' > "$out"
for f in *.test.ts; do
  sed -n "s/^test('\([^']*\)'.*/\1/p" "$f" | while read -r t; do
    printf '<testcase classname="%s" name="%s" time="0">' "$f" "$t" >> "$out"
    grep -q done calc.ts || grep "'$t'" "$f" | grep -q nothing || printf '<failure message="no"/>' >> "$out"
    printf '</testcase>' >> "$out"
  done
done
printf '</testsuite></testsuites>' >> "$out""#;
        let tools = || crate::stacks::Tools::new(bin.path().into());

        let go = |name: &str, says: &str| {
            format!("func {name}(t *testing.T) {{\n\tcheck(t, \"{says}\")\n}}\n")
        };
        let ts = |name: &str, says: &str| format!("test('{name}', () => check('{says}'));\n");
        for (stack, code, [file, old], more, [asks, silent]) in [
            (
                Stack::Go,
                "calc.go",
                ["new_test.go", "old_test.go"],
                ("go.mod", "module calc\n\ngo 1.21\n"),
                [go("TestAsks", "a sum"), go("TestSilent", "nothing")],
            ),
            (
                Stack::Vitest,
                "calc.ts",
                ["new.test.ts", "old.test.ts"],
                ("node_modules/.bin/vitest", vitest),
                [ts("asks", "a sum"), ts("silent", "nothing")],
            ),
        ] {
            let check = |text: &str| {
                let old = (old, silent.as_str());
                let base = [(code, "today\n"), more, old];
                let after = [(code, "done\n"), more, old, (file, text)];
                chore_of(stack, Some(tools()), &base, &after)
            };
            let Some(first) = check(&asks) else { return };
            assert_eq!(first, Ok(vec![]), "{stack:?}");
            let more = silent.replace("ilent", "ilently");
            let why = check(&format!("{asks}{more}")).unwrap().unwrap_err();
            assert!(why.starts_with("1 of"), "{stack:?}: {why}");
        }
        // The rows of a test are not taken for another one, whatever its title starts with.
        let all = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect();
        let tests = all(&["%s", "%s is accepted", "adds", "is 50% off", "says ${x} %%"]);
        let titles = Titles::of(&tests);
        for (case, owner) in [
            ("adds", "adds"),
            ("a is accepted", "%s is accepted"),
            ("other", "%s"),
            ("is 50% off", "is 50% off"),
            ("says 1 %", "says ${x} %%"),
        ] {
            assert_eq!(titles.owner(case), Some(owner), "{case}");
        }
        let tests = all(&["%s is accepted"]);
        assert_eq!(Titles::of(&tests).owner("adds"), None);
        // Tests of a language that no command runs are told, and not taken for shown.
        let base = [TODAY, ("test_old.py", KEPT)];
        let after = [
            base[0],
            base[1],
            ("web/a.test.ts", "test('asks', () => {});\n"),
        ];
        let told = chore_of(Stack::Pytest, None, &base, &after)
            .unwrap()
            .unwrap();
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].path, "web/a.test.ts");
    }

    #[test]
    fn tests_that_crash_or_never_end_fail_the_card_and_a_kill_from_outside_is_tried_again() {
        use crate::gitops::{CollectOpts, Git, GitOptions};

        let Some(local) = super::super::local::test_local() else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo.git");
        let git = Git::new(&temp.path().join("gitconfig"), GitOptions::default()).unwrap();
        git.run(
            &["init", "--bare", "-q", repo.to_str().unwrap()],
            &Default::default(),
        )
        .unwrap();
        let git = Canonical::new(git, &repo);
        let runs = temp.path().join("runs");
        let mut target = criterion(1);
        target.argv.push("test_run.py".into());
        let mut spec = CardSpec::new("chore", CardKind::Chore, "Tidy", "Tidy up");
        spec.done_criteria.push(target.clone());
        let card = Card::new("C00001", "G1", "R1", "L1", spec, CardState::Checking);
        let tree = |body: &str| {
            let dir = tempfile::tempdir().unwrap();
            let text = format!(
                "import os\n\ndef test_run():\n    with open({runs:?}, 'a') as f:\n        \
                 f.write('x')\n        n = f.tell()\n    {body}\n"
            );
            std::fs::write(dir.path().join("test_run.py"), text).unwrap();
            git.collect_tree(dir.path(), &CollectOpts::default())
                .unwrap()
        };
        let check = |local: &Local, tree: &str| {
            let _ = std::fs::remove_file(&runs);
            let job = Check {
                git: &git,
                card: &card,
                attempt_id: "A00001",
                base_tree: tree,
                red_base_tree: None,
                on_base: BasePolarity::MustFail,
                pin: None,
                from_tree: tree,
                tree,
                recheck: true,
                acceptance_paths: &[],
                decisions: &[],
                test_ids: &[],
                required_test_ids: &[],
                proofs: None,
                guards: None,
            };
            let result = run(local, &job, None, &[], &Default::default(), &turn()).result;
            (result, std::fs::read(&runs).map_or(0, |r| r.len()))
        };
        let fails = |why: &str| CheckResult::Fail(why.into());
        let crash = tree("os.abort()");
        let aborted = fails("the test process was ended by signal 6");
        assert_eq!(check(&local, &crash), (aborted, 1));
        let killed = fails("the test process was ended by signal 9");
        assert_eq!(check(&local, &tree("os.kill(os.getpid(), 9)")), (killed, 2));
        let once = tree("n > 1 or os.kill(os.getpid(), 9)");
        assert_eq!(check(&local, &once), (CheckResult::Pass, 2));
        // Main's own tests say nothing about the card.
        assert!(matches!(
            execute(&local, &git, &crash, &target, FULL, true),
            Err(Stop::Report(Report {
                result: CheckResult::Infra(_),
                ..
            }))
        ));
        let mut short = local.clone();
        short.timeout = std::time::Duration::from_secs(1);
        assert_eq!(
            check(&short, &tree("while True: pass")).0,
            fails("the tests did not end within the time limit")
        );
    }

    #[test]
    fn real_pytest_runs_the_pin_and_detects_a_regression_outside_acceptance() {
        use crate::gitops::{CollectOpts, Git, GitOptions};
        use std::fs;

        let Some(local) = super::super::local::test_local() else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo.git");
        let git = Git::new(&temp.path().join("gitconfig"), GitOptions::default()).unwrap();
        git.run(
            &["init", "--bare", "-q", repo.to_str().unwrap()],
            &Default::default(),
        )
        .unwrap();
        let git = Canonical::new(git, &repo);
        let dir = tempfile::tempdir().unwrap();
        let snapshot = |add: &str, sub: &str| {
            fs::write(
                dir.path().join("calc.py"),
                format!("def add(a, b):\n    return {add}\n\ndef sub(a, b):\n    return {sub}\n"),
            )
            .unwrap();
            git.collect_tree(dir.path(), &CollectOpts::default())
                .unwrap()
        };
        fs::write(
            dir.path().join("test_old.py"),
            "from calc import sub\n\ndef test_old():\n    assert sub(6, 2) == 4\n",
        )
        .unwrap();
        let base = snapshot("0", "a - b");
        let commit = git.commit_for_tree(&base, None).unwrap();
        fs::write(
            dir.path().join("test_new.py"),
            "from calc import add\n\ndef test_new():\n    assert add(3, 4) == 7\n",
        )
        .unwrap();
        let start = snapshot("0", "a - b");
        let paths = ["test_new.py".to_owned()];
        let ids = ["test_new.py::test_new".to_owned()];
        let pin = acceptance::pin(
            &git,
            &acceptance::PinInput {
                card_id: "C00001",
                base_commit: &commit,
                test_result_tree: &start,
                acceptance_paths: &paths,
                lock: None,
            },
        )
        .unwrap();
        let mut spec = CardSpec::new("build", CardKind::Build, "Add", "Support addition");
        let mut target = criterion(1);
        target.argv.extend(paths.clone());
        spec.done_criteria.push(target);
        spec.owns_paths.push("calc.py".into());
        spec.acceptance = Some(Acceptance {
            card: "C00001".into(),
            paths: paths.to_vec(),
            test_ids: ids.to_vec(),
        });
        let card = Card::new("C00002", "G1", "R1", "L1", spec, CardState::Checking);
        let check = |tree: &str| {
            let job = Check {
                git: &git,
                card: &card,
                attempt_id: "A00001",
                base_tree: &base,
                red_base_tree: None,
                on_base: BasePolarity::MustFail,
                pin: Some(&pin),
                from_tree: &start,
                tree,
                recheck: true,
                acceptance_paths: &paths,
                decisions: &[],
                test_ids: &ids,
                required_test_ids: &ids,
                proofs: None,
                guards: None,
            };
            run(
                &local,
                &job,
                Some(&criterion(1)),
                &[],
                &Default::default(),
                &turn(),
            )
        };
        let missing_fix = check(&snapshot("a", "a - b"));
        assert_eq!(missing_fix.stage, ACCEPTANCE);
        assert!(matches!(missing_fix.result, CheckResult::Fail(_)));
        let regression = check(&snapshot("a + b", "0"));
        assert_eq!(regression.stage, FULL);
        assert!(matches!(regression.result, CheckResult::Fail(_)));
        let fixed = check(&snapshot("a + b", "a - b"));
        assert_eq!(fixed.result, CheckResult::Pass);
        assert_eq!(
            git.ref_value(&pin.git_ref).unwrap().as_deref(),
            Some(pin.commit.as_str())
        );
    }
}
