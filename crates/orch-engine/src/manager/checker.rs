//! Checks on immutable Git objects (pipeline.nonexec_stage, §8.1).
//! Never materialize the candidate or interpret a command in this phase.
//! An incomplete inspection can establish a failure but cannot establish a pass.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use orch_contract::AttemptBrief;
use sha2::{Digest, Sha256};

use super::added::{self, MAX_SCAN_CHARS};
use super::engine::{Error, Result};
use super::gate_weakening::{self, Broken, Weakening};
use super::guards::{self, Guarded, Guards, Noted};
use super::ports::{Check, CheckResult};
use super::pytest_collect::{self, PytestCollect};
use super::python::PythonFile;
use super::readiness::Place;
use super::{line_checks, nonexec};
use crate::casefold::casefold;
use crate::decisions::{self, Decision};
use crate::gitops::{
    Canonical, CanonicalError, Change, EXEC_MODE, FILE_MODE, SYMLINK_MODE, TreeEntry, glob_text,
};
use crate::model::{CardKind, CardSpec, DoneCriterion};
use crate::pystr::py_lines;
use crate::sizing::Size;
use crate::uxview::Turn;
use crate::{acceptance, protected, testfiles};

/// Longest path a link can hold on the systems orch runs on.
const MAX_LINK_BYTES: u64 = 4096;
/// More names than links give one file in practice, the shortest first. It bounds the search
/// when many links lead round in circles.
const MAX_NAMES: usize = 1000;

/// Broken rules that the stored result of a check names.
const BROKEN_KEPT: usize = 50;

/// Stable rule identifiers only. A raw added line may contain sensitive data.
#[derive(Debug, PartialEq, Eq)]
pub struct Inspection {
    pub failures: Vec<&'static str>,
    /// The failures about where a file is, not what is in it, each with that path. They come
    /// first in `failures`.
    pub paths: Vec<(&'static str, String)>,
    /// Where the change makes the checks see less (§27.8 rule 14).
    pub weakened: Vec<Broken>,
    /// What may be that, for the judge.
    pub facts: Vec<Broken>,
    /// The numbers of the decisions the change breaks (§10).
    pub decisions: BTreeSet<String>,
    /// False for paths that cannot be identified losslessly (PORTING.md §6).
    pub complete: bool,
}

/// Inspect the change against the exact start tree, including its pytest settings
/// and those of the repository's full test, as `early_failure` does.
///
/// # Errors
/// Propagates Git failures. An unreadable tree must not count against the worker.
#[allow(clippy::too_many_arguments)]
pub fn inspect(
    git: &Canonical,
    spec: &CardSpec,
    start_tree: &str,
    tree: &str,
    acceptance_paths: &[String],
    decisions: &[Decision],
    test_ids: &[String],
    full_test: Option<&DoneCriterion>,
    shadow_names: Option<&[String]>,
) -> std::result::Result<Inspection, CanonicalError> {
    let collect = pytest_collect::from_entries(
        git,
        &git.ls_tree(start_tree)?,
        spec.done_criteria.iter().chain(full_test),
    )?;
    scan(
        git,
        spec,
        (start_tree, tree),
        acceptance_paths,
        decisions,
        test_ids,
        &collect,
        shadow_names,
    )
}

/// `tree` with every protected path it changed since `start_tree` put back as it was there,
/// for a folder a person opens in an editor (§25.5). What counts is the list no worker may
/// change (§9.3), for a plan card too: an editor runs some of these files by itself. New links
/// and submodules go wherever they are, since a link called `.vscode` turns any other folder
/// into a protected one; a link of the start tree makes what it leads to protected in the same
/// way. No other change is touched: a name the checks refuse is left for them to refuse.
/// Returns the new tree and the paths that were put back, in order.
///
/// # Errors
/// Propagates Git failures.
pub fn put_back_protected(
    git: &Canonical,
    spec: &CardSpec,
    start_tree: &str,
    tree: &str,
    acceptance_paths: &[String],
    full_test: Option<&DoneCriterion>,
) -> std::result::Result<(String, Vec<OsString>), CanonicalError> {
    let start = git.ls_tree(start_tree)?;
    let collect =
        pytest_collect::from_entries(git, &start, spec.done_criteria.iter().chain(full_test))?;
    // Only a card that writes the acceptance tests may keep a change to them.
    let acceptance = match spec.kind {
        CardKind::Build | CardKind::Chore => acceptance_paths,
        _ => &[],
    };
    let mut any = CardSpec::new("", CardKind::Chore, "", "");
    any.owns_paths.push("**".into());
    let links = links(git, &start)?;
    let changes = git.changes::<&str>(start_tree, tree, &[])?;
    let mut back = BTreeSet::new();
    for change in &changes {
        for name in names(&glob_text(&change.path), &links) {
            // The characters that make a whole name refused say nothing of what it names.
            let odd = |c: char| c == '~' || c == '\\' || c.is_ascii_control();
            let named = Change {
                path: name.replace(odd, "\u{fffd}").into(),
                ..change.clone()
            };
            if !nonexec::check(git, &[named], &any, acceptance, &[], &collect, None)?.is_empty() {
                back.insert(Path::new(&change.path));
                break;
            }
        }
    }
    if back.is_empty() {
        return Ok((tree.to_owned(), Vec::new()));
    }
    // A link or a file may stand where the start tree has a folder, and the other way round.
    let put_back = |path: &OsStr| Path::new(path).ancestors().any(|p| back.contains(p));
    let mut entries = git.ls_tree(tree)?;
    let restored: Vec<_> = start.iter().filter(|(path, _)| put_back(path)).collect();
    let folders: HashSet<&Path> = restored
        .iter()
        .flat_map(|(path, _)| Path::new(path).ancestors().skip(1))
        .collect();
    entries.retain(|path, _| !put_back(path) && !folders.contains(Path::new(path)));
    entries.extend(restored.into_iter().map(|(p, e)| (p.clone(), e.clone())));
    let paths = back
        .iter()
        .map(|path| path.as_os_str().to_owned())
        .collect();
    Ok((git.write_tree(&entries)?, paths))
}

/// The links in `entries` that lead to a place in the same tree, each with that place.
fn links(
    git: &Canonical,
    entries: &BTreeMap<OsString, TreeEntry>,
) -> std::result::Result<Vec<(String, String)>, CanonicalError> {
    let mut out = Vec::new();
    for (path, entry) in entries.iter().filter(|(_, e)| e.mode == SYMLINK_MODE) {
        let link = glob_text(path).into_owned();
        let target = git.blob_text(&entry.oid, MAX_LINK_BYTES)?.text;
        let mut place: Vec<&str> = link.split('/').collect();
        place.pop();
        let inside = !target.starts_with('/')
            && target.split('/').all(|part| match part {
                "" | "." => true,
                ".." => place.pop().is_some(),
                name => {
                    place.push(name);
                    true
                }
            });
        if inside {
            let place = place.join("/");
            out.push((link, place));
        }
    }
    Ok(out)
}

/// Every name under which `path` can be opened: its own and those `links` give it. As on the
/// default macOS file system, a link finds its place in any case.
fn names(path: &str, links: &[(String, String)]) -> Vec<String> {
    // Each name with the links it went through: one that leads round in circles counts once.
    let mut found = vec![(path.to_owned(), Vec::new())];
    let mut next = 0;
    while let Some((name, through)) = found.get(next).cloned() {
        next += 1;
        for (i, (link, place)) in links.iter().enumerate() {
            if through.contains(&i) {
                continue;
            }
            let rest = if place.is_empty() {
                Some(name.as_str())
            } else {
                below(&name, place)
            };
            let Some(rest) = rest else { continue };
            let new = match rest {
                "" => link.clone(),
                rest => format!("{link}/{rest}"),
            };
            if found.len() < MAX_NAMES && !found.iter().any(|(known, _)| *known == new) {
                let mut through = through.clone();
                through.push(i);
                found.push((new, through));
            }
        }
    }
    found.into_iter().map(|(name, _)| name).collect()
}

/// What of `path` is below `place`, empty for `place` itself.
fn below<'a>(path: &'a str, place: &str) -> Option<&'a str> {
    let depth = place.split('/').count();
    let end = path
        .match_indices('/')
        .nth(depth - 1)
        .map_or(path.len(), |(at, _)| at);
    let (head, rest) = path.split_at(end);
    (casefold(head) == casefold(place)).then(|| rest.trim_start_matches('/'))
}

#[allow(clippy::too_many_arguments)]
fn scan(
    git: &Canonical,
    spec: &CardSpec,
    (start, tree): (&str, &str),
    acceptance: &[String],
    decisions: &[Decision],
    ids: &[String],
    collect: &PytestCollect,
    shadows: Option<&[String]>,
) -> std::result::Result<Inspection, CanonicalError> {
    let changes = git.changes::<&str>(start, tree, &[])?;
    let paths = nonexec::check(git, &changes, spec, acceptance, decisions, collect, shadows)?;
    let mut failures: Vec<_> = paths.iter().map(|(code, _)| *code).collect();
    if !nonexec::dependencies(git, &changes)?.is_empty() {
        failures.push("dependency_unmanaged");
    }
    let lossless = changes.iter().all(|c| c.path.to_str().is_some());
    let mut patch = added::parse(&git.diff_text::<&str>(start, tree, &[])?);
    let numbers = patch.iter();
    let numbers = numbers
        .filter_map(|(path, lines)| Some((path.clone(), lines.numbers.clone()?)))
        .collect();
    let Weakening { broken, facts } = gate_weakening::of_change(
        git,
        spec.kind,
        (start, tree),
        &changes,
        &numbers,
        &collect.test_roots,
    )?;
    let mut omitted = Vec::new();
    let mut python = Vec::new();
    for c in &changes {
        let Some(oid) = &c.new_blob else { continue };
        if !matches!(c.new_mode.as_str(), FILE_MODE | EXEC_MODE) {
            continue;
        }
        let path = glob_text(&c.path);
        let head = git.blob_text(oid, 8000)?;
        let lang = testfiles::language(&path);
        if head.binary {
            if lang.is_some() {
                omitted.push("binary_code");
            }
            continue;
        }
        let is_python = lang == Some("python");
        if is_python && head.size > MAX_SCAN_CHARS as u64 {
            omitted.push("scan_too_large");
            continue;
        }
        let (lines, cut, diff, numbers) = if let Some(lines) = patch.remove(path.as_ref()) {
            (lines.text, lines.cut, true, lines.numbers)
        } else if c.old_blob == c.new_blob {
            // Only executable permission changed: no new line to read. A Python file is
            // still parsed whole.
            if !is_python {
                continue;
            }
            (Vec::new(), false, true, None)
        } else {
            // A diff attribute can suppress hunks for a text file.
            let blob = git.blob_text(oid, MAX_SCAN_CHARS as u64)?;
            (
                py_lines(&blob.text)
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                blob.truncated,
                false,
                None,
            )
        };
        // A coding declaration can change the meaning of even the line rules. Leave such
        // a file to the whole-module checks, which read it as Python does.
        let raw = if is_python {
            let mut raw = None;
            git.blob_bytes(&[oid.as_str()], MAX_SCAN_CHARS as u64, |_, data| {
                raw = data.map(<[u8]>::to_vec);
                Ok(())
            })?;
            raw
        } else {
            None
        };
        let scanned = raw.as_deref().is_none_or(super::python::reads_as_utf8);
        if scanned {
            failures.extend(line_checks::scan(
                &path,
                &lines,
                numbers.as_deref(),
                acceptance,
                ids,
                &collect.test_roots,
                &collect.plugins,
            ));
        }
        // Lines past the cut were never read for secrets or hook bypasses, whatever the
        // file's language, so a cut file cannot pass (the reference fails code files only).
        if cut {
            omitted.push("scan_too_large");
        }
        if let Some(raw) = raw {
            python.push(PythonFile {
                path: path.into_owned(),
                raw,
                lines,
                diff,
                numbers,
            });
        }
    }
    failures.extend(omitted);
    // Paths that are not UTF-8 leave the inspection incomplete anyway.
    if lossless && !python.is_empty() {
        failures.extend(super::python::inspect(
            git, tree, &python, acceptance, ids, collect,
        )?);
    }
    let against = paths
        .iter()
        .filter(|(code, _)| *code == "decision_path")
        .filter_map(|(_, path)| decisions::forbidding(decisions, path));
    let decisions = against.map(|d| d.number.clone()).collect();
    Ok(Inspection {
        failures,
        paths,
        weakened: broken,
        facts,
        decisions,
        complete: lossless,
    })
}

pub(super) struct Checks<'a> {
    /// The applied policy the checks were set up with, when they run locally.
    pub policy: Option<&'a super::applied::Snapshot>,
    pub place: Option<Place>,
    pub local: Option<super::local::Local>,
    pub full_test: Option<DoneCriterion>,
    pub paths: &'a crate::state::StatePaths,
    pub baselines: super::baseline::Baselines,
    /// Where the screens read how far the checks are.
    pub underway: crate::uxview::Shared,
    /// How long the last check that passed took, until it is stored. One that failed did not
    /// run every step.
    pub took: Mutex<Option<(Size, f64)>>,
}

/// Whether a check that fails at `stage` ran no test of the change: it read its text only.
pub(super) fn before_tests(stage: &str) -> bool {
    stage == "nonexec" || stage == gate_weakening::STAGE || guards::is_stage(stage)
}

/// What a failed check says about tests, in ids the manager already holds: required ids and
/// ids that passed on the base tree, never other text from the run. And about rules, by path.
#[derive(Debug, Clone, Default)]
pub(super) struct Tests {
    /// Ran, and did not do as they had to.
    pub at_fault: Vec<String>,
    /// Did not run.
    pub not_run: Vec<String>,
    /// A test file could not be loaded.
    pub load_error: bool,
    /// Passed without the work they are for ([`false_test`]).
    pub false_tests: BTreeSet<i64>,
    /// Where the change breaks a rule about its text.
    pub broken: Vec<Broken>,
    /// What the checks of its text say besides.
    pub noted: Noted,
}

/// A number for a test that passes without the work it is for. The event log counts such tests
/// by it: their ids are the worker's own words, which it does not take.
pub(super) fn false_test(id: &str) -> i64 {
    let digest = Sha256::digest(crate::criteria::strip_params(id));
    i64::from_be_bytes(digest[..8].try_into().expect("eight bytes"))
}

pub(super) struct Report {
    pub result: CheckResult,
    pub stage: &'static str,
    pub failures: usize,
    pub flaky: usize,
    pub tests: Box<Tests>,
}

impl Inspection {
    /// What the inspection alone decides: a failure, or a change it could not read. `None`
    /// leaves the answer to the checks that follow.
    fn verdict(&self) -> Option<Report> {
        self.failure().or_else(|| {
            // The only thing that leaves an inspection incomplete (see `inspect`).
            (!self.complete).then(|| Report {
                result: CheckResult::CardProblem(
                    "a changed path is not UTF-8, so the checks cannot read the change".into(),
                ),
                stage: "nonexec",
                flaky: 0,
                failures: 0,
                tests: Box::default(),
            })
        })
    }

    fn failure(&self) -> Option<Report> {
        let mut against = String::new();
        if !self.decisions.is_empty() {
            let numbers: Vec<&str> = self.decisions.iter().map(String::as_str).collect();
            against = format!(", against decision {}", numbers.join(", "));
        }
        if !self.weakened.is_empty() {
            let mut reason = format!(
                "the change weakens the checks ({}): {}",
                gate_weakening::STAGE,
                gate_weakening::listed(&self.weakened)
            );
            let decision = self.failures.iter().find(|code| **code == "decision_path");
            if let Some(code) = decision.or(self.failures.first()) {
                reason.push_str(&format!(". Another check failed too ({code}){against}"));
            }
            return Some(Report {
                result: CheckResult::Fail(reason),
                stage: gate_weakening::STAGE,
                flaky: 0,
                failures: self.weakened.len() + self.failures.len(),
                tests: Box::new(Tests {
                    broken: self.weakened.clone(),
                    ..Tests::default()
                }),
            });
        }
        let code = self.failures.first()?;
        let reason = format!("non-executing check failed ({code}){against}");
        Some(Report {
            result: CheckResult::Fail(reason),
            stage: "nonexec",
            flaky: 0,
            failures: self.failures.len(),
            tests: Box::default(),
        })
    }
}

impl Checks<'_> {
    /// The guardrails of the goal of `card`, for checks that run here.
    pub fn guards(
        &self,
        conn: &orch_store::Connection,
        card: &crate::model::Card,
    ) -> Result<Option<Guards>> {
        match &self.local {
            Some(local) => Guards::of(conn, card, local.tools()),
            None => Ok(None),
        }
    }

    fn baseline_key(&self) -> Option<String> {
        Some(super::readiness::full_test_key(
            self.place.as_ref()?,
            self.full_test.as_ref()?,
        ))
    }

    /// r2places `load_baseline`, before a check job: main's stored full-test
    /// runs of `tree`, so the job does not run them again (DN-13).
    pub fn load_baseline(
        &self,
        conn: &orch_store::Connection,
        repo: &str,
        tree: &str,
    ) -> Result<()> {
        match self.baseline_key() {
            Some(key) => self.baselines.load(conn, repo, tree, &key),
            None => Ok(()),
        }
    }

    /// r2places `save_baselines`, after a check job: store what it measured.
    pub fn save_baselines(
        &self,
        conn: &mut orch_store::Connection,
        repo: &str,
        now: f64,
    ) -> std::result::Result<(), orch_store::StoreError> {
        let took = self
            .took
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((size, took)) = took {
            crate::estimate::record(conn, "check", None, Some(size), took, now);
        }
        match self.baseline_key() {
            Some(key) => self.baselines.save(conn, repo, &key, now),
            None => Ok(()),
        }
    }
    /// With no check place, only a non-executing failure can be applied (DN-19).
    pub fn early_failure(
        &self,
        git: &Canonical,
        spec: &CardSpec,
        trees: (&str, &str),
        acceptance: &[String],
        ids: &[String],
        decisions: &[Decision],
    ) -> Result<Option<CheckResult>> {
        let found = inspect(
            git,
            spec,
            trees.0,
            trees.1,
            acceptance,
            decisions,
            ids,
            self.full_test.as_ref(),
            None,
        )?;
        Ok(found.failure().map(|r| r.result))
    }

    pub fn run(
        &self,
        job: &Check<'_>,
        place: &Place,
        builds: &[&crate::model::Card],
    ) -> Result<Option<Report>> {
        let started = Instant::now();
        let card = &job.card.id;
        let turn = if job.recheck {
            self.underway.recheck(card)
        } else {
            let checks = all_checks(job, self.full_test.as_ref());
            self.underway.check(card, checks.len())
        };
        let report = self.stages(job, place, builds, &turn)?;
        if matches!(&report, Some(r) if matches!(r.result, CheckResult::Pass)) {
            let took = started.elapsed().as_secs_f64();
            *self.took.lock().unwrap_or_else(PoisonError::into_inner) =
                Some((job.card.spec.size_planned, took));
        }
        Ok(report)
    }

    fn stages(
        &self,
        job: &Check<'_>,
        place: &Place,
        builds: &[&crate::model::Card],
        turn: &Turn,
    ) -> Result<Option<Report>> {
        let spec = &job.card.spec;
        let git = job.git;
        let entries = git.ls_tree(job.from_tree)?;
        let collect = pytest_collect::from_entries(
            git,
            &entries,
            spec.done_criteria.iter().chain(&self.full_test),
        )?;
        if spec.kind == CardKind::Build {
            let pin = job.pin.ok_or(Error::Invalid("missing build pin"))?;
            if !acceptance::verify_hashes(git, job.from_tree, &pin.file_hashes, Some(&pin.paths))?
                .is_empty()
            {
                return Err(Error::Invalid("start tree does not match acceptance pin"));
            }
            for criterion in spec.done_criteria.iter().filter(|c| c.runner == "pytest") {
                for arg in pytest_collect::path_args(&criterion.argv) {
                    let path = arg.split("::").next().unwrap_or_default();
                    let path = path
                        .strip_prefix("./")
                        .unwrap_or(path)
                        .trim_end_matches('/');
                    if !path.is_empty()
                        && !entries.contains_key(OsStr::new(path))
                        && !pytest_collect::is_directory(&entries, path)
                        && (testfiles::is_test_file::<&str>(path, &[])
                            || protected::matches_any(path, &collect.test_globs, true)
                            || protected::matches_any(path, &collect.doctest_globs, true))
                    {
                        return Ok(Some(Report {
                            result: CheckResult::CardProblem(
                                "criterion names a test missing from the start tree".into(),
                            ),
                            stage: "acceptance",
                            flaky: 0,
                            failures: 0,
                            tests: Box::default(),
                        }));
                    }
                }
            }
        }
        let inspection = scan(
            git,
            spec,
            (job.from_tree, job.tree),
            job.acceptance_paths,
            job.decisions,
            job.test_ids,
            &collect,
            Some(&place.shadows),
        )?;
        if let Some(report) = inspection.verdict() {
            return Ok(Some(report));
        }
        if let Some(pin) = job.pin {
            let problems =
                acceptance::verify_hashes(git, job.tree, &pin.file_hashes, Some(&pin.paths))?;
            if !problems.is_empty() {
                return Ok(Some(Report {
                    result: CheckResult::Fail("acceptance files differ from the pin".into()),
                    stage: "acceptance",
                    flaky: 0,
                    failures: problems.len(),
                    tests: Box::default(),
                }));
            }
        }
        turn.passed();
        if let Some(local) = &self.local {
            let mut noted = match job.guards {
                Some(guards) => match guards.run(local, job, &|| turn.passed())? {
                    Guarded::Passed(noted) => noted,
                    Guarded::Broken(stage, why, failures, broken) => {
                        return Ok(Some(Report {
                            result: CheckResult::Fail(why),
                            stage,
                            flaky: 0,
                            failures,
                            tests: Box::new(Tests {
                                broken,
                                ..Tests::default()
                            }),
                        }));
                    }
                    Guarded::Undecided => {
                        return Ok(Some(Report {
                            result: CheckResult::Infra("the guardrail checks could not run".into()),
                            stage: "manager",
                            flaky: 0,
                            failures: 0,
                            tests: Box::default(),
                        }));
                    }
                },
                None => Noted::default(),
            };
            let mut report = super::execution::run(
                local,
                job,
                self.full_test.as_ref(),
                builds,
                &self.baselines,
                turn,
            );
            noted.facts.splice(0..0, inspection.facts);
            noted.facts.append(&mut report.tests.noted.facts);
            report.tests.noted = noted;
            return Ok(Some(report));
        }
        // Only the reference's no-criteria, no-full-test case is complete
        // here. Never infer the result of an unexecuted runner or red check.
        if !spec.done_criteria.is_empty()
            || self.full_test.is_some()
            || matches!(spec.kind, CardKind::Build | CardKind::Test)
        {
            return Ok(None);
        }
        Ok(Some(Report {
            result: CheckResult::Pass,
            stage: "done",
            flaky: 0,
            failures: 0,
            tests: Box::default(),
        }))
    }
}

/// r2places `_store_check`: PASS only when no test flipped on a rerun, so a
/// later recheck never reuses a flaky result as a clean one (DN-13).
fn stored_outcome(result: &CheckResult, flaky: usize) -> Option<&'static str> {
    match result {
        CheckResult::Pass if flaky > 0 => Some("flaky"),
        CheckResult::Pass => Some("pass"),
        CheckResult::Fail(_) => Some("fail"),
        CheckResult::CardProblem(_) | CheckResult::Infra(_) => None,
    }
}

// Commit DN-13 evidence in the same write as the card transition.
pub(super) struct Evidence {
    key: String,
    pub executed: bool,
    outcome: &'static str,
    /// The checks of a pass, for the briefing (DESIGN.md §27.10 `TrustedBase.checks`).
    ran: Vec<&'static str>,
    pub stage: &'static str,
    pub failures: usize,
    pub flaky: usize,
    pub tests: Box<Tests>,
}

/// Every check a change that passed went through, by the stage it would have failed at.
fn all_checks(job: &Check<'_>, full_test: Option<&DoneCriterion>) -> Vec<&'static str> {
    let spec = &job.card.spec;
    let mut ran = vec!["nonexec"];
    if let Some(guards) = job.guards {
        ran.extend(guards.stages());
    }
    if spec.kind == CardKind::Test && !job.recheck {
        ran.push("red_check");
        return ran;
    }
    if !spec.done_criteria.is_empty() {
        ran.push("acceptance");
    }
    if full_test.is_some() {
        ran.push("full_test");
    }
    ran
}

impl Evidence {
    pub fn new(
        report: &Report,
        job: &Check<'_>,
        place: &Place,
        full_test: Option<&DoneCriterion>,
        builds: &[&crate::model::Card],
    ) -> Option<Self> {
        let outcome = stored_outcome(&report.result, report.flaky)?;
        Some(Self {
            key: place.check_key(job, full_test, builds),
            executed: place.is_local(),
            outcome,
            ran: match report.result {
                CheckResult::Pass => {
                    let mut ran = all_checks(job, full_test);
                    // What did not run did not pass (§27.8 rule 15).
                    let not_run = &report.tests.noted.not_run;
                    ran.retain(|stage| !not_run.iter().any(|(check, _)| check == stage));
                    ran
                }
                _ => Vec::new(),
            },
            stage: report.stage,
            failures: report.failures,
            flaky: report.flaky,
            tests: report.tests.clone(),
        })
    }

    pub fn store(
        &self,
        tx: &orch_store::Transaction<'_>,
        card: &crate::model::Card,
        attempt: &orch_store::read::AttemptRow,
        now: f64,
    ) -> std::result::Result<(), orch_store::StoreError> {
        self.save(
            tx,
            card,
            &attempt.id,
            (
                &attempt.start_tree,
                attempt.result_tree.as_deref().expect("checked result"),
            ),
            "attempt",
            now,
        )
    }

    pub fn recheck(
        &self,
        tx: &orch_store::Transaction<'_>,
        job: &Check<'_>,
        now: f64,
    ) -> std::result::Result<(), orch_store::StoreError> {
        self.save(
            tx,
            job.card,
            job.attempt_id,
            (job.from_tree, job.tree),
            "recheck",
            now,
        )
    }

    fn save(
        &self,
        tx: &orch_store::Transaction<'_>,
        card: &crate::model::Card,
        attempt_id: &str,
        trees: (&str, &str),
        purpose: &str,
        now: f64,
    ) -> std::result::Result<(), orch_store::StoreError> {
        use orch_store::work::{CheckRecord, put_check_result};
        let mut report = serde_json::json!({
            "stage": self.stage,
            "failures": self.failures,
            "flaky": self.flaky,
        });
        if !self.ran.is_empty() {
            report["ran"] = self.ran.clone().into();
        }
        // The other stages find fault with a test that did not fail, or with a proof.
        if matches!(self.stage, "acceptance" | "full_test") {
            let mut names = super::handoff::names(&self.tests.at_fault);
            let left_out = names.len().saturating_sub(AttemptBrief::FAILED_TESTS_MAX);
            names.truncate(AttemptBrief::FAILED_TESTS_MAX);
            report["failed_tests"] = names.into();
            report["failed_tests_left_out"] = left_out.into();
        }
        if self.tests.noted != Noted::default() {
            report["noted"] = serde_json::json!(self.tests.noted);
        }
        if !self.tests.broken.is_empty() {
            let told = &self.tests.broken[..self.tests.broken.len().min(BROKEN_KEPT)];
            report["broken"] = serde_json::json!(told);
        }
        put_check_result(
            tx,
            &CheckRecord {
                repo_id: &card.repo_id,
                purpose,
                from_tree: trees.0,
                tree: trees.1,
                config_key: &self.key,
                outcome: self.outcome,
                report: &report,
                card_id: Some(&card.id),
                attempt_id: Some(attempt_id),
                checked_at: now,
            },
        )?;
        let fired = &self.tests.broken;
        let fired = fired.iter().map(|b| b.rule.as_str()).collect();
        orch_store::gates::rules_fired(tx, "check", &card.goal_id, Some(attempt_id), &fired, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pass_with_flipped_tests_is_stored_as_flaky() {
        assert_eq!(stored_outcome(&CheckResult::Pass, 0), Some("pass"));
        assert_eq!(stored_outcome(&CheckResult::Pass, 2), Some("flaky"));
        assert_eq!(
            stored_outcome(&CheckResult::Fail("x".into()), 1),
            Some("fail")
        );
        assert_eq!(stored_outcome(&CheckResult::Infra("x".into()), 0), None);
        assert_eq!(
            stored_outcome(&CheckResult::CardProblem("x".into()), 0),
            None
        );
    }

    fn bare() -> (tempfile::TempDir, Canonical) {
        use crate::gitops::{Git, GitOptions, Run};
        let tmp = tempfile::tempdir().unwrap();
        let git = Git::new(&tmp.path().join("gitconfig"), GitOptions::default()).unwrap();
        let dir = tmp.path().join("repo.git");
        git.run(
            &["init", "--bare", "-q", dir.to_str().unwrap()],
            &Run::default(),
        )
        .unwrap();
        let git = Canonical::new(git, &dir);
        (tmp, git)
    }

    /// Each entry is a path and its text; a text that starts with "->" is a link.
    fn tree_of(git: &Canonical, files: &[(&str, &str)]) -> String {
        use crate::gitops::{Run, SYMLINK_MODE, TreeEntry};
        let entries = files
            .iter()
            .map(|(path, text)| {
                let (mode, data) = match text.strip_prefix("->") {
                    Some(target) => (SYMLINK_MODE, target),
                    None => (FILE_MODE, *text),
                };
                let run = Run {
                    input: Some(data.as_bytes()),
                    ..Run::default()
                };
                let res = git.run(&["hash-object", "-w", "--stdin"], run).unwrap();
                let entry = TreeEntry {
                    mode: mode.into(),
                    kind: "blob".into(),
                    oid: String::from_utf8(res.stdout).unwrap().trim().into(),
                };
                ((*path).into(), entry)
            })
            .collect();
        git.write_tree(&entries).unwrap()
    }

    #[test]
    fn a_folder_for_a_person_keeps_only_the_workers_unprotected_changes() {
        let (_tmp, git) = bare();
        let tree = |files: &[(&str, &str)]| tree_of(&git, files);
        let opened = |kind, start: &[(&str, &str)], after: &[(&str, &str)]| {
            let spec = CardSpec::new("check", kind, "Example", "Example");
            let acceptance = ["tests/acceptance/**".to_owned()];
            put_back_protected(&git, &spec, &tree(start), &tree(after), &acceptance, None)
                .unwrap()
                .0
        };
        let start = [
            (".envrc", "a"),
            (".vscode/tasks.json", "a"),
            ("old.txt", "a"),
            ("src/app.py", "a"),
            ("src/lib.py", "a"),
            ("tests/acceptance/test_a.py", "a"),
        ];

        // Changed, deleted, added, spelled another way, and an unprotected change of each kind.
        let after = [
            (".VSCODE/Tasks.json", "planted"),
            (".vscode/tasks.json", "planted"),
            ("AGENTS.md", "planted"),
            ("new.txt", "b"),
            ("src/app.py", "b"),
            ("src/lib.py", "a"),
            ("web/.claude/settings.json", "planted"),
        ];
        let kept = [
            (".envrc", "a"),
            (".vscode/tasks.json", "a"),
            ("new.txt", "b"),
            ("src/app.py", "b"),
            ("src/lib.py", "a"),
        ];
        for kind in [CardKind::Build, CardKind::Chore] {
            let mut want = kept.to_vec();
            want.push(("tests/acceptance/test_a.py", "a"));
            assert_eq!(opened(kind, &start, &after), tree(&want), "{kind:?}");
        }
        // These cards may change the acceptance tests, but nothing an editor runs.
        for kind in [CardKind::Test, CardKind::Plan] {
            assert_eq!(opened(kind, &start, &after), tree(&kept), "{kind:?}");
        }

        // A link or a file in place of a folder, and a folder in place of a file.
        let after = [
            (".envrc/run", "planted"),
            (".vscode", "->evil"),
            ("evil/tasks.json", "b"),
            ("old.txt", "a"),
            ("src", "->/etc"),
            ("tests/acceptance/test_a.py", "a"),
        ];
        let mut want = start.to_vec();
        want.push(("evil/tasks.json", "b"));
        assert_eq!(opened(CardKind::Build, &start, &after), tree(&want));

        // A name the checks refuse is the worker's own work, unless what it names is protected.
        let after = [
            ("a\\b.txt", "b"),
            ("~plan.txt", "b"),
            ("~x/.envrc", "planted"),
            ("~y", "->src"),
        ];
        let kept = [("a\\b.txt", "b"), ("~plan.txt", "b")];
        assert_eq!(opened(CardKind::Build, &[], &after), tree(&kept));

        // Nothing protected changed: the tree is the worker's own.
        let after = [("src/app.py", "b"), (".envrc", "a")];
        let whole = [(".envrc", "a")];
        assert_eq!(opened(CardKind::Build, &whole, &after), tree(&after));
    }

    #[test]
    fn a_folder_for_a_person_keeps_no_change_that_a_link_makes_a_protected_one() {
        let (_tmp, git) = bare();
        let opened = |start: &[(&str, &str)], after: &[(&str, &str)]| {
            let spec = CardSpec::new("check", CardKind::Build, "Example", "Example");
            let (start, after) = (tree_of(&git, start), tree_of(&git, after));
            put_back_protected(&git, &spec, &start, &after, &[], None)
                .unwrap()
                .0
        };
        let links = [
            // A folder, a file, and a link inside a linked folder.
            (".claude", "->conf/claude"),
            (".envrc", "->./conf/env"),
            (".vscode", "->./tools/VSCode"),
            ("conf/claude/skills", "->../../shared/skills"),
            // These lead round in circles, or out of the repository.
            ("conf/up", "->.."),
            ("shared/conf", "->../conf"),
            ("out", "->../../etc"),
            ("root", "->/etc"),
        ];
        let with = |files: &[(&'static str, &'static str)]| {
            let mut all = links.to_vec();
            all.extend(files);
            all
        };
        let start = with(&[
            ("conf/env", "a"),
            ("shared/note.md", "a"),
            ("shared/skills/one.md", "a"),
            ("tools/vscode/tasks.json", "a"),
        ]);
        let after = with(&[
            ("conf/claude/settings.json", "planted"),
            ("conf/env", "planted"),
            ("shared/note.md", "b"),
            ("shared/skills/one.md", "planted"),
            ("shared/skills/two.md", "planted"),
            ("tools/vscode/colors.json", "b"),
            ("tools/vscode/tasks.json", "planted"),
        ]);
        let want = with(&[
            ("conf/env", "a"),
            ("shared/note.md", "b"),
            ("shared/skills/one.md", "a"),
            ("tools/vscode/colors.json", "b"),
            ("tools/vscode/tasks.json", "a"),
        ]);
        assert_eq!(opened(&start, &after), tree_of(&git, &want));
    }

    #[test]
    fn a_change_a_decision_forbids_fails_and_names_the_decision() {
        let (_tmp, git) = bare();
        let start = tree_of(&git, &[("src/old/a.py", "a")]);
        let tree = tree_of(&git, &[("src/new.py", "b"), ("src/old/a.py", "b")]);
        let header = "scope = [\"src/**\"]\nforbid_paths = [\"src/old/**\"]";
        let all = [decisions::record("0007-a.md", header).unwrap()];
        let said = |kind, all: &[Decision]| {
            let mut spec = CardSpec::new("card", kind, "Example", "Example");
            spec.owns_paths.push("src/**".into());
            let applying = decisions::applying(all, &spec);
            inspect(&git, &spec, &start, &tree, &[], &applying, &[], None, None)
                .unwrap()
                .failure()
                .map(|r| r.result)
        };
        assert_eq!(
            said(CardKind::Chore, &all),
            Some(CheckResult::Fail(
                "non-executing check failed (decision_path), against decision 0007".into()
            ))
        );
        assert_eq!(said(CardKind::Plan, &all), None);
        assert_eq!(said(CardKind::Chore, &[]), None);
    }

    #[test]
    fn a_cut_scan_of_any_text_file_fails() {
        use crate::gitops::{CollectOpts, Git, GitOptions, Run};
        let tmp = tempfile::tempdir().unwrap();
        let git = Git::new(&tmp.path().join("gitconfig"), GitOptions::default()).unwrap();
        let dir = tmp.path().join("repo.git");
        git.run(
            &["init", "--bare", "-q", dir.to_str().unwrap()],
            &Run::default(),
        )
        .unwrap();
        let git = Canonical::new(git, &dir);
        let files = tmp.path().join("files");
        std::fs::create_dir(&files).unwrap();
        let tree = || git.collect_tree(&files, &CollectOpts::default()).unwrap();
        let start = tree();
        let mut spec = CardSpec::new("check", CardKind::Build, "Example", "Example");
        spec.owns_paths.push("**".into());
        let failures = |tree: &str| {
            inspect(&git, &spec, &start, tree, &[], &[], &[], None, None)
                .unwrap()
                .failures
        };
        // A shell script is no code language: its lines get the secret and hook rules.
        let script = files.join("setup.sh");
        std::fs::write(&script, "echo step\n").unwrap();
        assert_eq!(failures(&tree()), Vec::<&str>::new());
        // Lines past the cut are never read, so they cannot pass.
        let line = format!("{}\n", "0123456789".repeat(100));
        std::fs::write(&script, line.repeat(MAX_SCAN_CHARS / line.len() + 1)).unwrap();
        assert_eq!(failures(&tree()), ["scan_too_large"]);
    }

    #[test]
    fn a_path_that_is_not_utf8_is_a_card_problem_rather_than_no_answer() {
        use crate::gitops::{Git, GitOptions, Run};
        let tmp = tempfile::tempdir().unwrap();
        let git = Git::new(&tmp.path().join("gitconfig"), GitOptions::default()).unwrap();
        let dir = tmp.path().join("repo.git");
        git.run(
            &["init", "--bare", "-q", dir.to_str().unwrap()],
            &Run::default(),
        )
        .unwrap();
        let git = Canonical::new(git, &dir);
        let write = |args: &[&str], data: &[u8]| {
            let run = Run {
                input: Some(data),
                ..Run::default()
            };
            let out = git.run(args, run).unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        let blob = write(&["hash-object", "-w", "--stdin"], b"x\n");
        // Some file systems refuse such a name, so the tree is made without one.
        let entry = [format!("100644 blob {blob}\t").as_bytes(), b"bad\xff\0"].concat();
        let start = write(&["mktree"], b"");
        let tree = write(&["mktree", "-z"], &entry);
        let mut spec = CardSpec::new("check", CardKind::Chore, "Example", "Example");
        spec.owns_paths.push("**".into());
        let inspection = inspect(&git, &spec, &start, &tree, &[], &[], &[], None, None).unwrap();
        let report = inspection
            .verdict()
            .expect("the checks cannot read the change");
        assert!(matches!(report.result, CheckResult::CardProblem(_)));
    }
}
