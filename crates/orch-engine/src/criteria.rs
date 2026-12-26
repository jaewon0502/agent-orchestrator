//! done_criteria: JUnit flag injection and the pass, red, baseline and flaky rules
//! (port of `src/orch/checks/criteria.py`).
//!
//! - §3.1 v4: the card never names a JUnit output path. The manager adds the runner's output
//!   flag at run time, pointing at a path nobody can guess ([`random_junit_path`]). A card
//!   that already names an output path is refused.
//! - §3.1: exit 0 alone is not enough. JUnit decides: test count, failures, and skip + xfail
//!   + deselect against `expect`, and the acceptance test ids.
//! - §3.2 item 6: red check before a test card is pinned.
//! - §8.1 item 4: full tests on the candidate against the base SHA.
//! - §5 (v4): flaky tests.
//!
//! Pure functions; nothing here runs a process.
//!
//! Planned differences from the reference (R5): reasons are [`Reason`] values with the full
//! id lists, not Korean sentences; the screen shortens a list (the reference shows five ids
//! and a count of the rest). A refusal is a [`Refused`] value. [`flaky_decision`] takes statuses, not
//! arbitrary strings, and answers `None` where the reference raises on no candidate runs.
//! Only an id of pytest loses its parameters ([`strip_params`]): the reference cuts the title
//! `empty array []` of JavaScript as well.

use std::io::Read;

pub use orch_contract::verify::JunitExpect as Expect;

use crate::junit::{
    CaseResult, CaseStatus, GOTESTSUM, JEST, JunitReport, NEXTEST, PYTEST, VITEST,
    format_for_runner,
};
use crate::pystr::py_strip;
use crate::testfiles;

/// Where R2 puts JUnit files (a tmpfs owned by the test user).
pub const DEFAULT_JUNIT_DIR: &str = "/out";
/// Runs per SHA for a failed test: the failing run plus two reruns (§5).
pub const FLAKY_RUNS: usize = 3;

/// One machine check. `argv` is an array, never a shell string (§3.1).
#[derive(Clone, Debug, PartialEq)]
pub struct DoneCriterion {
    pub runner: String,
    pub argv: Vec<String>,
    pub expect: Expect,
}

impl DoneCriterion {
    /// Whether passing this one shows all that `other` asks: the same command, perhaps with
    /// more files, and at least as many tests.
    pub(crate) fn covers(&self, other: &Self) -> bool {
        self.runner == other.runner
            && other.argv.iter().all(|a| self.argv.contains(a))
            && (self.argv.iter()).all(|a| other.argv.contains(a) || !a.starts_with('-'))
            && self.expect.tests_min >= other.expect.tests_min
            && (self.expect.failed, self.expect.skipped)
                == (other.expect.failed, other.expect.skipped)
    }
}

/// Why a criterion cannot be run as written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// `argv` is empty.
    EmptyArgv,
    /// The card names the JUnit output itself: the argv entry, cut to 60 characters.
    OutputFlag(String),
    /// Plain `go test` writes no JUnit. The manager reads what it prints instead
    /// ([`prints_report`]), so [`checked`] never answers this.
    GoTestWithoutGotestsum,
    /// cargo nextest takes the JUnit path only from a config file.
    Nextest,
    /// An unknown runner: the card's value, cut to 40 characters.
    UnsupportedRunner(String),
    /// The plan itself is malformed (the reference's `ValueError`): an empty or NUL argv
    /// entry, a bad env entry, or a relative JUnit path.
    Invalid(&'static str),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyArgv => f.write_str("done_criteria argv is empty"),
            Self::OutputFlag(flag) => write!(f, "the card names the JUnit output itself ({flag})"),
            Self::GoTestWithoutGotestsum => f.write_str("go test writes no JUnit; use gotestsum"),
            Self::Nextest => {
                f.write_str("cargo nextest takes the JUnit path only from a config file")
            }
            Self::UnsupportedRunner(r) => write!(f, "unsupported test runner: {r}"),
            Self::Invalid(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for Refused {}

/// One command for R2: argv (never a shell string), extra env, JUnit path in the container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandPlan {
    pub argv: Vec<String>,
    /// In the order the reference adds them.
    pub env: Vec<(String, String)>,
    pub junit_path: String,
    /// JUnit format name for `parse_junit`.
    pub runner: &'static str,
}

impl CommandPlan {
    fn new(
        argv: Vec<String>,
        env: Vec<(String, String)>,
        junit_path: &str,
        runner: &'static str,
    ) -> Result<Self, Refused> {
        if argv.is_empty() || argv.iter().any(|a| a.is_empty() || a.contains('\0')) {
            return Err(Refused::Invalid(
                "argv must be a non-empty sequence of non-empty strings without NUL",
            ));
        }
        if env.iter().any(|(k, v)| !env_key(k) || v.contains('\0')) {
            return Err(Refused::Invalid("bad env entry"));
        }
        if !junit_path.starts_with('/') || junit_path.contains('\0') {
            return Err(Refused::Invalid(
                "junit_path must be an absolute container path",
            ));
        }
        Ok(Self {
            argv,
            env,
            junit_path: junit_path.to_owned(),
            runner,
        })
    }
}

/// `^[A-Za-z_][A-Za-z0-9_]*$` (Python's `$` also takes one trailing newline).
fn env_key(k: &str) -> bool {
    let k = k.strip_suffix('\n').unwrap_or(k);
    let mut b = k.bytes();
    matches!(b.next(), Some(c) if c.is_ascii_alphabetic() || c == b'_')
        && b.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// `posixpath.join(dir, name)` for a relative `name`.
fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() || dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// A JUnit path that cannot be guessed before the run (§3.1 v4): 128 random bits from the
/// system's random source. `None` for a relative `dir` or no random source.
#[must_use]
pub fn random_junit_path(dir: &str) -> Option<String> {
    if !dir.starts_with('/') {
        return None;
    }
    let mut bits = [0_u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bits))
        .ok()?;
    Some(join(
        dir,
        &format!("junit-{}.xml", crate::hex::encode(&bits)),
    ))
}

// ---------------------------------------------------------------------------
// Injection

/// First argv entry before `--` that is one of `names`, `name=...` or `name.x=...`.
fn has_flag<'a>(argv: &'a [String], names: &[&str]) -> Option<&'a str> {
    for a in argv {
        if a == "--" {
            break;
        }
        for n in names {
            if let Some(rest) = a.strip_prefix(n)
                && (rest.is_empty() || rest.starts_with('=') || rest.starts_with('.'))
            {
                return Some(a);
            }
        }
    }
    None
}

/// A card-supplied `-o junit_*` or `--override-ini=junit_*`.
fn pytest_ini_override(argv: &[String]) -> Option<&str> {
    for (i, a) in argv.iter().enumerate() {
        if a == "--" {
            break;
        }
        let value = if (a == "-o" || a == "--override-ini") && i + 1 < argv.len() {
            Some(argv[i + 1].as_str())
        } else if let Some(v) = a.strip_prefix("--override-ini=") {
            Some(v)
        } else if a.len() > 2 && a.starts_with("-o") {
            Some(&a[2..])
        } else {
            None
        };
        if value.is_some_and(|v| py_strip(v).starts_with("junit_")) {
            return Some(a);
        }
    }
    None
}

/// Insert `extra` before the first `--` (runner options end there), else append.
fn before_dashdash(argv: &[String], extra: &[String]) -> Vec<String> {
    let at = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
    let mut out = argv[..at].to_vec();
    out.extend_from_slice(extra);
    out.extend_from_slice(&argv[at..]);
    out
}

fn cut(text: &str, chars: usize) -> String {
    crate::pystr::py_prefix(text, chars).to_owned()
}

fn refuse_output(flag: Option<&str>) -> Result<(), Refused> {
    match flag {
        Some(f) if !f.is_empty() => Err(Refused::OutputFlag(cut(f, 60))),
        _ => Ok(()),
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn env(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

/// Add the runner's JUnit output flag (and env) for `junit_path`.
///
/// # Errors
///
/// [`Refused`] when the runner is unsupported, the card already controls the output, or the
/// resulting plan is malformed.
pub fn inject_junit(criterion: &DoneCriterion, junit_path: &str) -> Result<CommandPlan, Refused> {
    let argv = &criterion.argv;
    if argv.is_empty() {
        return Err(Refused::EmptyArgv);
    }
    let kind = format_for_runner(&criterion.runner);
    let exe = argv[0].rsplit('/').next().unwrap_or("");

    match kind {
        Some(PYTEST) => {
            refuse_output(has_flag(
                argv,
                &[
                    "--junitxml",
                    "--junit-xml",
                    "--junitprefix",
                    "--junit-prefix",
                ],
            ))?;
            refuse_output(pytest_ini_override(argv))?;
            // xunit1 keeps the testcase `file` attribute, so ids are exact node ids.
            // `-p no:cacheprovider`: no --lf state, no cache writes. The plugin autoload env:
            // pytest imports no `pytest11` entry point of a *.dist-info in the tree (§8.1).
            let mut extra = vec![format!("--junitxml={junit_path}")];
            extra.extend(strings(&[
                "-o",
                "junit_family=xunit1",
                "-p",
                "no:cacheprovider",
            ]));
            CommandPlan::new(
                before_dashdash(argv, &extra),
                env(&[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")]),
                junit_path,
                PYTEST,
            )
        }
        Some(VITEST) => {
            refuse_output(has_flag(argv, &["--outputFile"]))?;
            // Per-reporter output (cac dot notation) so a card reporter cannot share the path.
            let mut extra = strings(&["--reporter=default", "--reporter=junit"]);
            extra.push(format!("--outputFile.junit={junit_path}"));
            // CI=true, so missing snapshots fail instead of being written.
            CommandPlan::new(
                before_dashdash(argv, &extra),
                env(&[("CI", "true")]),
                junit_path,
                VITEST,
            )
        }
        Some(JEST) => {
            refuse_output(has_flag(argv, &["--outputFile"]))?;
            let extra = strings(&["--ci", "--reporters=default", "--reporters=jest-junit"]);
            let mut vars = vec![("JEST_JUNIT_OUTPUT_FILE".to_owned(), junit_path.to_owned())];
            // Stable ids "file::describe > test" (same shape as vitest); a suite that fails to
            // load shows up as <error> instead of vanishing.
            vars.extend(env(&[
                ("JEST_JUNIT_CLASSNAME", "{filepath}"),
                ("JEST_JUNIT_TITLE", "{classname} {title}"),
                ("JEST_JUNIT_ANCESTOR_SEPARATOR", " > "),
                ("JEST_JUNIT_REPORT_TEST_SUITE_ERRORS", "true"),
                ("CI", "true"),
            ]));
            CommandPlan::new(before_dashdash(argv, &extra), vars, junit_path, JEST)
        }
        Some(GOTESTSUM) => {
            if exe != "gotestsum" {
                return Err(Refused::GoTestWithoutGotestsum);
            }
            refuse_output(has_flag(
                argv,
                &[
                    "--junitfile",
                    "--junitfile-testsuite-name",
                    "--junitfile-testcase-classname",
                ],
            ))?;
            // gotestsum flags must come before its own `--`; right after the executable is safe.
            let mut out = vec![
                argv[0].clone(),
                "--junitfile".to_owned(),
                junit_path.to_owned(),
            ];
            out.extend_from_slice(&argv[1..]);
            CommandPlan::new(out, Vec::new(), junit_path, GOTESTSUM)
        }
        Some(NEXTEST) => Err(Refused::Nextest),
        _ => Err(Refused::UnsupportedRunner(cut(&criterion.runner, 40))),
    }
}

/// Whether the manager reads what the runner itself prints (§3.1): `go test` and `cargo test`
/// write no JUnit file.
#[must_use]
pub fn prints_report(criterion: &DoneCriterion) -> bool {
    matches!(
        (
            criterion.runner.as_str(),
            criterion.argv.first().map(String::as_str),
            criterion.argv.get(1).map(String::as_str)
        ),
        ("go", Some("go"), Some("test")) | ("cargo", Some("cargo"), Some("test"))
    )
}

/// Whether the manager can run the criterion as written and read its report.
///
/// # Errors
///
/// [`Refused`], as from [`inject_junit`]; an option that changes what a [`prints_report`]
/// runner prints counts as an output the card names itself.
pub fn checked(criterion: &DoneCriterion) -> Result<(), Refused> {
    if !prints_report(criterion) {
        return inject_junit(criterion, "/out/intake-dry-run.xml").map(drop);
    }
    let argv = &criterion.argv;
    if argv.iter().any(|a| a.is_empty()) {
        return Err(Refused::Invalid(
            "argv must be a non-empty sequence of non-empty strings without NUL",
        ));
    }
    const CARGO: &[&str] = &[
        "--quiet",
        "--format",
        "--color",
        "--logfile",
        "--nocapture",
        "--no-capture",
        "--list",
        "--no-run",
        "--target-dir",
        "--no-fail-fast",
    ];
    let changes = |arg: &&String| {
        let name = arg.split('=').next().unwrap_or(arg);
        match criterion.runner.as_str() {
            "cargo" => {
                CARGO.contains(&name)
                    || arg
                        .strip_prefix('-')
                        .is_some_and(|short| short.trim_start_matches('v').starts_with('q'))
            }
            // `-args` hands the rest to the test program, where `-test.v=false` ends the report.
            _ => matches!(name, "-c" | "-o" | "-list" | "--list" | "-args" | "--args"),
        }
    };
    refuse_output(argv.iter().skip(2).find(changes).map(String::as_str))
}

// ---------------------------------------------------------------------------
// Matching test ids

/// `a.py::test_x[1-2]` -> `a.py::test_x`: only a trailing bracket, and not one in the file
/// name. A parameter may hold `::` itself, as in `a.py::test_x[::1]`. No other runner writes
/// parameters there: in `a.test.ts::empty array []` the bracket is part of the title, so an id
/// of a file in another language stays whole.
pub(crate) fn strip_params(tid: &str) -> &str {
    let after_file = tid.find("::").map_or(0, |i| i + 2);
    let file = tid[..after_file].trim_end_matches(':');
    if tid.ends_with(']')
        && testfiles::language(file).is_none_or(|lang| lang == "python")
        && let Some(open) = tid[after_file..].find('[')
    {
        return &tid[..after_file + open];
    }
    tid
}

/// Cases a required (acceptance) test id refers to.
///
/// The exact id, or a `::`-suffix of it (`test_rank_order` matches
/// `tests/test_search.py::test_rank_order`), with or without pytest parameters. Every match
/// must satisfy the rule, so a short id that matches several tests is held to all of them.
#[must_use]
pub fn match_test_ids<'a>(required: &str, report: &'a JunitReport) -> Vec<&'a CaseResult> {
    if let Some(exact) = report.cases.iter().find(|c| c.id == required) {
        return vec![exact];
    }
    let want = py_strip(required);
    if want.is_empty() {
        return Vec::new();
    }
    let suffix = format!("::{want}");
    report
        .cases
        .iter()
        .filter(|c| {
            [c.id.as_str(), strip_params(&c.id)]
                .iter()
                .any(|cand| *cand == want || cand.ends_with(&suffix))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Reasons

/// One reason a run fails a rule. Id lists are whole; the screen shortens them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reason {
    /// No JUnit file came back.
    NoJunit,
    /// Files or packages failed to load (pass rule and baseline).
    CollectionErrors { ids: Vec<String> },
    /// Fewer tests ran than `tests_min`.
    TooFewRan { ran: u64, min: i64 },
    /// More failed + error tests than `failed` allows.
    TooManyFailed {
        count: u64,
        allowed: i64,
        ids: Vec<String>,
    },
    /// skip + xfail + deselect over `skipped`.
    TooManySkipped {
        total: u64,
        allowed: i64,
        skip: i64,
        xfail: u64,
        deselect: u64,
    },
    /// Acceptance ids no collected test matches.
    AcceptanceNotCollected { ids: Vec<String> },
    /// Acceptance tests that did not pass, with their status.
    AcceptanceNotPassed { cases: Vec<(String, CaseStatus)> },
    /// The command failed but the JUnit records no failure.
    ExitWithoutFailure { code: i64 },
    /// Red check: files failed to load (syntax or import errors).
    RedLoadErrors { ids: Vec<String> },
    /// Red check: fewer tests collected than `tests_min`.
    TooFewCollected { collected: u64, min: i64 },
    /// Red check: no acceptance id to check.
    NoAcceptanceIds,
    /// Red check: acceptance ids no collected test matches.
    RedNotCollected { ids: Vec<String> },
    /// Red check: tests that already pass before the work (vacuous).
    Vacuous { ids: Vec<String> },
    /// Red check: skipped or xfail tests.
    SkippedOrXfail { ids: Vec<String> },
    /// Red check: tests that errored in setup, not in their body.
    SetupError { ids: Vec<String> },
    /// Red check: tests that "failed" only as a strict xfail that passed.
    StrictXfailOnly { ids: Vec<String> },
    /// Baseline: tests passing on base that the candidate no longer collects.
    BasePassingMissing { ids: Vec<String> },
    /// Baseline: tests passing on base that do not pass on the candidate.
    BasePassingBroken { cases: Vec<(String, CaseStatus)> },
    /// Baseline: skip + xfail + deselect grew.
    SkippedGrew { base: u64, cand: u64 },
}

fn bad(status: CaseStatus) -> bool {
    matches!(status, CaseStatus::Failed | CaseStatus::Error)
}

fn ids_of<I: IntoIterator<Item = S>, S: AsRef<str>>(ids: I) -> Vec<String> {
    ids.into_iter().map(|s| s.as_ref().to_owned()).collect()
}

/// Counts by name in the reference's order: [`JunitReport::counts`], then `ran` where given.
pub type Counts = Vec<(&'static str, u64)>;

/// Result of the pass rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CriterionResult {
    pub passed: bool,
    pub reasons: Vec<Reason>,
    pub counts: Counts,
}

/// Did this run meet `criterion.expect` and the required (acceptance) ids?
///
/// `tests_min` counts tests that ran (passed, failed, error), not skipped ones; `failed`
/// bounds failed + error; any collection error fails; a non-zero `exit_code` with no
/// failure in the JUnit fails.
#[must_use]
pub fn evaluate(
    criterion: &DoneCriterion,
    report: Option<&JunitReport>,
    required_test_ids: &[String],
    exit_code: Option<i64>,
) -> CriterionResult {
    let Some(report) = report else {
        return CriterionResult {
            passed: false,
            reasons: vec![Reason::NoJunit],
            counts: Vec::new(),
        };
    };
    let exp = &criterion.expect;
    let mut reasons = Vec::new();
    let ran = (report.passed() + report.failed() + report.errors()) as u64;
    let bad_ids: Vec<String> = report
        .cases
        .iter()
        .filter(|c| bad(c.status))
        .map(|c| c.id.clone())
        .collect();

    if !report.collection_errors.is_empty() {
        reasons.push(Reason::CollectionErrors {
            ids: report.collection_errors.clone(),
        });
    }
    if i128::from(ran) < i128::from(exp.tests_min) {
        reasons.push(Reason::TooFewRan {
            ran,
            min: exp.tests_min,
        });
    }
    if (bad_ids.len() as i128) > i128::from(exp.failed) {
        reasons.push(Reason::TooManyFailed {
            count: bad_ids.len() as u64,
            allowed: exp.failed,
            ids: bad_ids.clone(),
        });
    }
    let skipped_total = report.skipped_total();
    if i128::from(skipped_total) > i128::from(exp.skipped) {
        reasons.push(Reason::TooManySkipped {
            total: skipped_total,
            allowed: exp.skipped,
            skip: report.skipped() as i64 - report.xfail() as i64,
            xfail: report.xfail() as u64,
            deselect: report.deselected,
        });
    }
    let mut missing = Vec::new();
    let mut not_passed = Vec::new();
    for rid in required_test_ids {
        let matches = match_test_ids(rid, report);
        if matches.is_empty() {
            missing.push(rid.clone());
        }
        not_passed.extend(
            matches
                .iter()
                .filter(|c| c.status != CaseStatus::Passed)
                .map(|c| (c.id.clone(), c.status)),
        );
    }
    if !missing.is_empty() {
        reasons.push(Reason::AcceptanceNotCollected { ids: missing });
    }
    if !not_passed.is_empty() {
        reasons.push(Reason::AcceptanceNotPassed { cases: not_passed });
    }
    if let Some(code) = exit_code
        && code != 0
        && bad_ids.is_empty()
        && report.collection_errors.is_empty()
    {
        reasons.push(Reason::ExitWithoutFailure { code });
    }

    let mut counts: Counts = report.counts().to_vec();
    counts.push(("ran", ran));
    CriterionResult {
        passed: reasons.is_empty(),
        reasons,
        counts,
    }
}

// ---------------------------------------------------------------------------
// Red check (§3.2 item 6)

/// Result of the red check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedResult {
    pub ok: bool,
    pub reasons: Vec<Reason>,
    pub counts: Counts,
}

/// Tests of a test card, run on the base SHA, must collect cleanly and fail.
///
/// Rejects: no JUnit, any collection error, fewer than `tests_min` collected, no required
/// ids, a required id not collected, or a required test that passes (vacuous), is skipped
/// or xfail, errors outside its body (setup), or "fails" only as a strict xfail that passed.
#[must_use]
pub fn red_check(
    criterion: &DoneCriterion,
    report: Option<&JunitReport>,
    required_test_ids: &[String],
) -> RedResult {
    let Some(report) = report else {
        return RedResult {
            ok: false,
            reasons: vec![Reason::NoJunit],
            counts: Vec::new(),
        };
    };
    let mut reasons = Vec::new();
    if !report.collection_errors.is_empty() {
        reasons.push(Reason::RedLoadErrors {
            ids: report.collection_errors.clone(),
        });
    }
    let collected = report.collected() as u64;
    if i128::from(collected) < i128::from(criterion.expect.tests_min) {
        reasons.push(Reason::TooFewCollected {
            collected,
            min: criterion.expect.tests_min,
        });
    }
    if required_test_ids.is_empty() {
        reasons.push(Reason::NoAcceptanceIds);
    }
    let (mut missing, mut vacuous, mut skipped, mut setup, mut fake) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for rid in required_test_ids {
        let matches = match_test_ids(rid, report);
        if matches.is_empty() {
            missing.push(rid.clone());
        }
        for c in matches {
            match c.status {
                CaseStatus::Passed => vacuous.push(c.id.clone()),
                CaseStatus::Skipped => skipped.push(c.id.clone()),
                CaseStatus::Error => setup.push(c.id.clone()),
                CaseStatus::Failed if c.xpass_strict => fake.push(c.id.clone()),
                CaseStatus::Failed => {}
            }
        }
    }
    type Make = fn(Vec<String>) -> Reason;
    let lists: [(Vec<String>, Make); 5] = [
        (missing, |ids| Reason::RedNotCollected { ids }),
        (vacuous, |ids| Reason::Vacuous { ids }),
        (skipped, |ids| Reason::SkippedOrXfail { ids }),
        (setup, |ids| Reason::SetupError { ids }),
        (fake, |ids| Reason::StrictXfailOnly { ids }),
    ];
    for (ids, reason) in lists {
        if !ids.is_empty() {
            reasons.push(reason(ids));
        }
    }
    RedResult {
        ok: reasons.is_empty(),
        reasons,
        counts: report.counts().to_vec(),
    }
}

// ---------------------------------------------------------------------------
// Baseline (§8.1 item 4)

/// Reasons the candidate's full test run is worse than the base SHA's (empty: fine).
///
/// Every test passing on base must be collected and pass on the candidate, and skip + xfail
/// + deselect must not grow.
#[must_use]
pub fn compare_with_baseline(base: &JunitReport, cand: &JunitReport) -> Vec<Reason> {
    let mut base_pass: Vec<&str> = base
        .cases
        .iter()
        .filter(|c| c.status == CaseStatus::Passed)
        .map(|c| c.id.as_str())
        .collect();
    base_pass.sort_unstable();
    let cand_by_id = cand.by_id();
    let missing = ids_of(base_pass.iter().filter(|t| !cand_by_id.contains_key(*t)));
    let broken: Vec<(String, CaseStatus)> = base_pass
        .iter()
        .filter_map(|t| cand_by_id.get(t).map(|c| ((*t).to_owned(), c.status)))
        .filter(|(_, s)| *s != CaseStatus::Passed)
        .collect();
    let mut reasons = Vec::new();
    if !cand.collection_errors.is_empty() {
        reasons.push(Reason::CollectionErrors {
            ids: cand.collection_errors.clone(),
        });
    }
    if !missing.is_empty() {
        reasons.push(Reason::BasePassingMissing { ids: missing });
    }
    if !broken.is_empty() {
        reasons.push(Reason::BasePassingBroken { cases: broken });
    }
    if cand.skipped_total() > base.skipped_total() {
        reasons.push(Reason::SkippedGrew {
            base: base.skipped_total(),
            cand: cand.skipped_total(),
        });
    }
    reasons
}

// ---------------------------------------------------------------------------
// Flaky tests (§5 v4)

/// What a failed test's reruns mean.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlakyDecision {
    /// A plain failure of the task.
    TaskFail,
    /// Quarantine the test; not a task failure.
    Flaky,
    Pass,
}

impl FlakyDecision {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TaskFail => "task_fail",
            Self::Flaky => "flaky",
            Self::Pass => "pass",
        }
    }
}

/// §5 v4: a failed test is rerun twice on the same SHA.
///
/// - every candidate run passed: `Pass`
/// - every candidate run failed: `TaskFail`
/// - mixed on the candidate: the card's own acceptance test is `TaskFail`, never flaky; a
///   test base ran 3 times with mixed results is `Flaky`; anything else (passing 3/3 on base,
///   a new test, fewer than 3 base runs, failing 3/3 on base) is `TaskFail`.
///
/// A status other than passed, or `None` (not collected), counts as not passing. `None`
/// when there is no candidate run.
#[must_use]
pub fn flaky_decision(
    is_acceptance: bool,
    base_runs: &[Option<CaseStatus>],
    cand_runs: &[Option<CaseStatus>],
) -> Option<FlakyDecision> {
    let is_pass = |s: &Option<CaseStatus>| *s == Some(CaseStatus::Passed);
    if cand_runs.is_empty() {
        return None;
    }
    if cand_runs.iter().all(is_pass) {
        return Some(FlakyDecision::Pass);
    }
    if !cand_runs.iter().any(is_pass) || is_acceptance {
        return Some(FlakyDecision::TaskFail);
    }
    let passes = base_runs.iter().filter(|s| is_pass(s)).count();
    if base_runs.len() >= FLAKY_RUNS && passes > 0 && passes < base_runs.len() {
        return Some(FlakyDecision::Flaky);
    }
    Some(FlakyDecision::TaskFail)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crit(runner: &str, argv: &[&str]) -> DoneCriterion {
        DoneCriterion {
            runner: runner.to_owned(),
            argv: strings(argv),
            expect: Expect {
                tests_min: 1,
                failed: 0,
                skipped: 0,
            },
        }
    }

    #[test]
    fn random_paths_are_absolute_and_differ() {
        let a = random_junit_path(DEFAULT_JUNIT_DIR).expect("path");
        let b = random_junit_path("/out/").expect("path");
        assert!(
            a.starts_with("/out/junit-") && a.ends_with(".xml") && a.len() == 47,
            "{a}"
        );
        assert!(b.starts_with("/out/junit-") && !b.starts_with("/out//"));
        assert_ne!(a, b);
        assert_eq!(random_junit_path("out"), None);
    }

    #[test]
    fn pytest_gets_its_flags_before_the_dashdash() {
        let plan = inject_junit(
            &crit(" PyTest ", &["pytest", "-q", "--", "x"]),
            "/out/j.xml",
        )
        .expect("plan");
        assert_eq!(
            plan.argv,
            strings(&[
                "pytest",
                "-q",
                "--junitxml=/out/j.xml",
                "-o",
                "junit_family=xunit1",
                "-p",
                "no:cacheprovider",
                "--",
                "x"
            ])
        );
        assert_eq!(
            inject_junit(&crit("pytest", &["pytest", "-ojunit_suite_name=x"]), "/o"),
            Err(Refused::OutputFlag("-ojunit_suite_name=x".to_owned()))
        );
    }

    #[test]
    fn strip_params_only_on_the_last_segment() {
        assert_eq!(strip_params("a.py::t[1-2]"), "a.py::t");
        assert_eq!(strip_params("a[1]::t"), "a[1]::t");
        assert_eq!(strip_params("a.py::T::t[::1]"), "a.py::T::t");
        assert_eq!(strip_params("a[1]::t[b::c]"), "a[1]::t");
        assert_eq!(strip_params("t[x"), "t[x");
        assert_eq!(strip_params("[x]"), "");
        // Only pytest writes parameters there. Elsewhere the bracket is part of the name.
        for whole in [
            "a.test.ts::empty array []",
            "src/a.spec.js::list > reads rows[0]",
            "a_test.go::TestRead/rows[0]",
            "tests/a.rs::reads[0]",
        ] {
            assert_eq!(strip_params(whole), whole);
        }
    }

    #[test]
    fn a_test_whose_title_ends_in_brackets_does_not_stand_for_another_one() {
        let case = |id: &str| CaseResult {
            id: id.to_owned(),
            status: CaseStatus::Passed,
            xfail: false,
            xpass_strict: false,
            retried: false,
            message: String::new(),
        };
        let report = JunitReport {
            format: crate::junit::VITEST,
            cases: vec![case("a.test.ts::rows[0]"), case("a.test.ts::list > sum[]")],
            collection_errors: vec![],
            deselected: 0,
            collection_missing: vec![],
        };
        for (required, found) in [
            ("a.test.ts::rows", 0),
            ("rows", 0),
            ("a.test.ts::rows[0]", 1),
            ("rows[0]", 1),
            ("a.test.ts::list > sum", 0),
        ] {
            assert_eq!(match_test_ids(required, &report).len(), found, "{required}");
        }
    }
}
