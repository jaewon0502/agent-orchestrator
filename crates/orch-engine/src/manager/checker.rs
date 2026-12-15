//! Checks on immutable Git objects (pipeline.nonexec_stage, §8.1).
//! Never materialize the candidate or interpret a command in this phase.
//! An incomplete inspection can establish a failure but cannot establish a pass.

use std::ffi::OsStr;

use super::added::{self, MAX_SCAN_CHARS};
use super::engine::{Error, Result};
use super::ports::{Check, CheckResult};
use super::pytest_collect::{self, PytestCollect};
use super::python::PythonFile;
use super::readiness::Place;
use super::{line_checks, nonexec};
use crate::gitops::{Canonical, CanonicalError, EXEC_MODE, FILE_MODE, glob_text};
use crate::model::{CardKind, CardSpec, DoneCriterion};
use crate::pystr::py_lines;
use crate::{acceptance, protected, testfiles};

/// Stable rule identifiers only. A raw added line may contain sensitive data.
#[derive(Debug, PartialEq, Eq)]
pub struct Inspection {
    pub failures: Vec<&'static str>,
    /// False for paths that cannot be identified losslessly and source that
    /// needs Python's whole-module AST checks (PORTING.md §6).
    pub complete: bool,
    lossless: bool,
    /// The changed Python files the whole-module checks still have to read.
    python: Vec<PythonFile>,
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
        test_ids,
        &collect,
        shadow_names,
    )
}

fn scan(
    git: &Canonical,
    spec: &CardSpec,
    (start, tree): (&str, &str),
    acceptance: &[String],
    ids: &[String],
    collect: &PytestCollect,
    shadows: Option<&[String]>,
) -> std::result::Result<Inspection, CanonicalError> {
    let changes = git.changes::<&str>(start, tree, &[])?;
    let mut failures: Vec<_> = nonexec::check(git, &changes, spec, acceptance, collect, shadows)?
        .into_iter()
        .map(|(code, _)| code)
        .collect();
    let lossless = changes.iter().all(|c| c.path.to_str().is_some());
    let mut patch = added::parse(&git.diff_text::<&str>(start, tree, &[])?);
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
        // A coding cookie can change the meaning of even the line rules. Leave such a
        // file to the whole-module checks, which read it as Python does.
        let scanned =
            !is_python || super::python::cookie(&head.text) != super::python::Cookie::Other;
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
        if is_python {
            python.push(PythonFile {
                path: path.into_owned(),
                oid: oid.clone(),
                lines,
                diff,
                numbers,
                scanned,
            });
        }
    }
    failures.extend(omitted);
    Ok(Inspection {
        failures,
        complete: lossless && python.is_empty(),
        lossless,
        python,
    })
}

impl Inspection {
    /// Run the whole-module Python checks, if any are left, and add what they find. The
    /// inspection stays incomplete when the interpreter gives no usable answer.
    fn resolve_python(
        &mut self,
        local: &super::local::Local,
        git: &Canonical,
        tree: &str,
        (acceptance, ids): (&[String], &[String]),
        collect: &PytestCollect,
    ) -> std::result::Result<(), CanonicalError> {
        if self.python.is_empty() || !self.lossless {
            return Ok(());
        }
        let found =
            super::python::inspect(local, git, tree, &self.python, acceptance, ids, collect)?;
        if let Some(found) = found {
            self.failures.extend(found);
            self.python.clear();
            self.complete = true;
        }
        Ok(())
    }
}

/// [`inspect`] followed by the whole-module Python checks with the interpreter at
/// `python`, as a check job runs them.
///
/// # Errors
/// Propagates Git failures.
#[allow(clippy::too_many_arguments)]
pub fn inspect_with_python(
    git: &Canonical,
    spec: &CardSpec,
    start_tree: &str,
    tree: &str,
    acceptance_paths: &[String],
    test_ids: &[String],
    full_test: Option<&DoneCriterion>,
    shadow_names: Option<&[String]>,
    python: &std::path::Path,
) -> std::result::Result<Inspection, CanonicalError> {
    let collect = pytest_collect::from_entries(
        git,
        &git.ls_tree(start_tree)?,
        spec.done_criteria.iter().chain(full_test),
    )?;
    let mut found = scan(
        git,
        spec,
        (start_tree, tree),
        acceptance_paths,
        test_ids,
        &collect,
        shadow_names,
    )?;
    found.resolve_python(
        &super::local::Local::static_only(python),
        git,
        tree,
        (acceptance_paths, test_ids),
        &collect,
    )?;
    Ok(found)
}

pub(super) struct Checks<'a> {
    pub place: Option<Place>,
    pub local: Option<super::local::Local>,
    pub full_test: Option<DoneCriterion>,
    pub paths: &'a crate::state::StatePaths,
    pub baselines: super::baseline::Baselines,
}

pub(super) struct Report {
    pub result: CheckResult,
    pub stage: &'static str,
    pub failures: usize,
    pub flaky: usize,
}

impl Inspection {
    fn failure(&self) -> Option<Report> {
        let code = self.failures.first()?;
        Some(Report {
            result: CheckResult::Fail(format!("non-executing check failed ({code})")),
            stage: "nonexec",
            flaky: 0,
            failures: self.failures.len(),
        })
    }
}

impl Checks<'_> {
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
    ) -> Result<Option<CheckResult>> {
        let found = inspect(
            git,
            spec,
            trees.0,
            trees.1,
            acceptance,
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
                        }));
                    }
                }
            }
        }
        let mut inspection = scan(
            git,
            spec,
            (job.from_tree, job.tree),
            job.acceptance_paths,
            job.test_ids,
            &collect,
            Some(&place.shadows),
        )?;
        if let Some(local) = &self.local {
            inspection.resolve_python(
                local,
                git,
                job.tree,
                (job.acceptance_paths, job.test_ids),
                &collect,
            )?;
        }
        if let Some(report) = inspection.failure() {
            return Ok(Some(report));
        }
        if !inspection.complete {
            return Ok(None);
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
                }));
            }
        }
        if let Some(local) = &self.local {
            return Ok(super::execution::run(
                local,
                job,
                self.full_test.as_ref(),
                builds,
                &self.baselines,
            ));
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
    pub stage: &'static str,
    pub failures: usize,
    pub flaky: usize,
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
            stage: report.stage,
            failures: report.failures,
            flaky: report.flaky,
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
        put_check_result(
            tx,
            &CheckRecord {
                repo_id: &card.repo_id,
                purpose,
                from_tree: trees.0,
                tree: trees.1,
                config_key: &self.key,
                outcome: self.outcome,
                report: &serde_json::json!({"stage":self.stage,"failures":self.failures,"flaky": self.flaky}),
                card_id: Some(&card.id),
                attempt_id: Some(attempt_id),
                checked_at: now,
            },
        )?;
        Ok(())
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
            inspect(&git, &spec, &start, tree, &[], &[], None, None)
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
}
