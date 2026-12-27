//! Phase 0 Screen 2 deterministic Seed tree, canonical Seed commit, `RepoProfile` confirmation,
//! and empty-folder initialization (DESIGN.md §25.3, §30 X13).
//!
//! No model calls run here: every file written to the Seed commit is derived deterministically
//! from the confirmed [`Blueprint`] (`skeleton`, `contracts`, `form`, `guardrails`). Object
//! transfers between `source_repo` and `canonical_repo` strictly use `git fetch --no-tags` under
//! the gitops safety options, `-c core.hooksPath=/dev/null` among them (never `--shared`,
//! alternates, or `git worktree`). Every git here runs through [`super::git::run`], with a
//! deadline and a stdout cap.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;

use orch_contract::{
    ArtifactForm, Blueprint, FolderKind, GuardrailKind, MessageKey, MessageRef, PrepareProgress,
    PrepareStep, SkeletonKind, StepStatus,
};
use orch_store::read::kv_get;
use orch_store::v4::RepoProfileRow;
use orch_store::work::RepoRow;
use orch_store::write::kv_set;
use orch_store::{Connection, StoreError, Transaction};
use unicode_normalization::UnicodeNormalization as _;

use super::folder::{self, FolderGuard};
use super::git::{self, Limits, Opts, PLUMBING, WHOLE_REPO};
use crate::casefold::casefold;
use crate::diff::valid_relative_path;
use crate::guardrails;
use crate::hex;
use crate::stacks::Stack;

const ZERO_OID: &str = "0000000000000000000000000000000000000000";
/// Inputs for Screen 2 deterministic repository seeding.
#[derive(Clone, Copy, Debug)]
pub struct SeedRequest<'a> {
    pub repo_id: &'a str,
    pub source_kind: FolderKind,
    pub source_repo: &'a Path,
    pub canonical_repo: &'a Path,
    pub default_branch: &'a str,
    pub blueprint: &'a Blueprint,
    pub languages: &'a [String],
    pub manifests: &'a [String],
    /// The guard Screen 0 inspected the folder with. Right before Seed fetches from a Git
    /// source it applies the folder's repository checks again, since the folder may have
    /// changed since.
    pub guard: &'a FolderGuard,
}

/// Result of running Screen 2 preparation & deterministic Seed commit.
#[derive(Clone, Debug, PartialEq)]
pub struct SeedOutcome {
    /// The commit canonical `main` is at: the Seed, or the person's own in an existing
    /// repository.
    pub seed_sha: String,
    /// What orch knows of the repository. The caller stores it.
    pub profile: RepoProfileRow,
    pub landed_empty_folder: bool,
    pub progress: PrepareProgress,
}

/// Errors raised during Screen 2 deterministic seeding.
#[derive(Debug)]
pub enum SeedError {
    Invalid(&'static str),
    InvalidSkeletonPath(String),
    /// Files of the person's repository that the disk takes for one.
    SameNameOnDisk(Vec<String>),
    /// Canonical `main` is on a commit the manager did not put there, or gone although there was
    /// one ([`is_known_main`]).
    MainMoved,
    /// The packages cannot be installed. `log` is the end of what the package manager said.
    EnvironmentFailed {
        manager: &'static str,
        log: Vec<String>,
    },
    BaselineFailed,
    /// A guardrail finds something in the first tree. `log` names it.
    GuardrailFailed {
        kind: GuardrailKind,
        rule: String,
        log: Vec<String>,
    },
    GitFailed(&'static str),
    /// The person's repository has commits, but none on this branch: canonical `main` could
    /// only be prepared without what is new there.
    BranchMissing(String),
    /// A merge moved canonical `main` meanwhile. The same preparation starts again from there.
    Moved,
    /// The caller ended it.
    Stopped,
    Io(std::io::Error),
}

impl From<std::io::Error> for SeedError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

pub(crate) fn initial_steps() -> Vec<(PrepareStep, StepStatus)> {
    PrepareStep::ALL
        .into_iter()
        .map(|s| (s, StepStatus::Pending))
        .collect()
}

pub(crate) fn set_step(
    steps: &mut [(PrepareStep, StepStatus)],
    step: PrepareStep,
    status: StepStatus,
) {
    if let Some((_, st)) = steps.iter_mut().find(|(s, _)| *s == step) {
        *st = status;
    }
}

/// The steps so far, told to whoever shows them after each change.
struct Progress<R> {
    steps: Vec<(PrepareStep, StepStatus)>,
    report: R,
}

impl<R: FnMut(&[(PrepareStep, StepStatus)]) -> bool> Progress<R> {
    fn set(&mut self, step: PrepareStep, status: StepStatus) -> Result<(), SeedError> {
        set_step(&mut self.steps, step, status);
        if (self.report)(&self.steps) {
            Ok(())
        } else {
            Err(SeedError::Stopped)
        }
    }
}

/// Which commits canonical `main` may be on (§7.1), kept by the manager: the preparation runs
/// beside it, without the database.
pub trait KnownMain {
    /// Whether `main` is on a commit the manager put there ([`is_known_main`]). Without a `main`
    /// it is asked about [`ZERO_OID`].
    ///
    /// # Errors
    /// [`SeedError::Stopped`] when nobody answers any more.
    fn knows(&mut self, main: &str) -> Result<bool, SeedError>;

    /// Write down where `main` may be from now on ([`remember_main`]), before it moves there.
    ///
    /// # Errors
    /// As [`Self::knows`]. Nothing may move then.
    fn record(&mut self, mains: Vec<Option<String>>) -> Result<(), SeedError>;
}

/// Files by their path in the repository, with what is in them.
pub type Files = Vec<(String, Vec<u8>)>;

/// Execute Screen 2 deterministic preparation (DESIGN.md §25.3): the git work, without the
/// database, so that it can run beside the manager. `environment` installs the packages of the
/// prepared worktree and gives the dependency files it changed for those of the design, or
/// `None` when there is nothing to install. `baseline_check` runs on the worktree with these
/// files before canonical `main` moves. `report` gets the steps whenever one changed, and
/// ends the preparation with `false`. When a step fails it is the one last reported as running.
/// `mains` hears where canonical `main` goes before it moves.
///
/// # Errors
/// Returns [`SeedError`] on invalid inputs/paths, missing packages, baseline check failure, git
/// failure, I/O error, or when `report` ended it.
pub fn prepare_seed(
    req: &SeedRequest<'_>,
    now: f64,
    environment: impl FnOnce(&Path) -> Result<Option<Files>, SeedError>,
    mut baseline_check: impl FnMut(&Path) -> Result<bool, SeedError>,
    report: impl FnMut(&[(PrepareStep, StepStatus)]) -> bool,
    mains: &mut impl KnownMain,
) -> Result<SeedOutcome, SeedError> {
    if !now.is_finite() {
        return Err(SeedError::Invalid("now must be finite"));
    }
    if req.repo_id.trim().is_empty() || req.default_branch.trim().is_empty() {
        return Err(SeedError::Invalid("invalid repo_id or default_branch"));
    }
    if !matches!(req.source_kind, FolderKind::Empty | FolderKind::Git) {
        return Err(SeedError::Invalid("source_kind must be empty or git"));
    }
    if req.source_repo == req.canonical_repo {
        return Err(SeedError::Invalid(
            "source_repo and canonical_repo must differ",
        ));
    }

    let mut progress = Progress {
        steps: initial_steps(),
        report,
    };

    // 1. Canonical bare repository setup.
    progress.set(PrepareStep::Canonical, StepStatus::Running)?;
    let found = run_git(
        req.canonical_repo,
        false,
        PLUMBING,
        &["rev-parse", "--git-dir"],
    )
    .is_some();
    if !found && !mains.knows(ZERO_OID)? {
        return Err(SeedError::MainMoved);
    }
    if !req.canonical_repo.exists() {
        fs::create_dir_all(req.canonical_repo)?;
    }
    if !found
        && run_git(
            req.canonical_repo,
            false,
            PLUMBING,
            &["init", "--bare", "-q", "-b", "main"],
        )
        .is_none()
    {
        return Err(SeedError::GitFailed("git init bare canonical failed"));
    }
    if req.source_kind == FolderKind::Git
        && !folder::repository_still_allowed(req.source_repo, req.guard)
    {
        return Err(SeedError::Invalid(
            "source_repo no longer passes the Screen 0 repository checks",
        ));
    }
    let main = canonical_main(req.canonical_repo)?;
    let known = mains.knows(main.as_deref().unwrap_or(ZERO_OID))?;
    if main.is_none() && !known {
        // A new one would leave out what was merged and not landed yet.
        return Err(SeedError::MainMoved);
    }
    let initial_main = if req.source_kind == FolderKind::Git && has_default_branch(req)? {
        Some(import_source(req, main, known, mains)?)
    } else if known {
        main
    } else {
        // A commit of somebody else is not to become the start of a goal, and so a known one.
        return Err(SeedError::MainMoved);
    };
    progress.set(PrepareStep::Canonical, StepStatus::Ok)?;

    // 2. Materialize deterministic Seed tree in an isolated scratch repo and freeze the intended
    //    commit BEFORE running any baseline callback so check side effects can never enter Seed.
    //    An existing repository gets no Seed: its own main is checked as it is, and what orch
    //    knows of it stays in the RepoProfile row.
    let seeds = req.source_kind == FolderKind::Empty;
    progress.set(PrepareStep::SeedTree, StepStatus::Running)?;
    let tmp = tempfile::tempdir()?;
    let scratch = tmp.path().join("seed");
    fs::create_dir_all(&scratch)?;
    if run_git(&scratch, false, PLUMBING, &["init", "-q", "-b", "main"]).is_none() {
        return Err(SeedError::GitFailed("git init scratch failed"));
    }
    if initial_main.is_some() {
        let canonical_str = req
            .canonical_repo
            .to_str()
            .ok_or(SeedError::Invalid("canonical_repo path is not valid UTF-8"))?;
        if run_git(
            &scratch,
            false,
            WHOLE_REPO,
            &[
                "fetch",
                "--no-tags",
                "-q",
                "--",
                canonical_str,
                "refs/heads/main",
            ],
        )
        .is_none()
            || run_git(
                &scratch,
                false,
                WHOLE_REPO,
                &["checkout", "-q", "-B", "main", "FETCH_HEAD"],
            )
            .is_none()
        {
            return Err(SeedError::GitFailed(
                "checkout canonical main in scratch failed",
            ));
        }
    }

    if seeds {
        materialize_seed_tree(&scratch, req)?;
        if run_git(&scratch, false, WHOLE_REPO, &["add", "-A"]).is_none() {
            return Err(SeedError::GitFailed("git add seed files failed"));
        }
    }
    // Exit 1 is "the index differs from HEAD". Any other failure stops here: taken for changes,
    // it would commit an empty Seed and move canonical main on a same-input retry.
    let has_staged = seeds
        && match git_exit_code(&scratch, PLUMBING, &["diff", "--cached", "--quiet"]) {
            Some(0) => false,
            Some(1) => true,
            _ => return Err(SeedError::GitFailed("diff of staged seed files failed")),
        };
    let mut candidate_seed_sha = if has_staged || (seeds && initial_main.is_none()) {
        let args = ["--allow-empty", "-m", "orch: seed repository"];
        Some(commit_staged(&scratch, req, &args)?)
    } else {
        None
    };
    let seeded = if seeds {
        StepStatus::Ok
    } else {
        StepStatus::Skipped
    };
    progress.set(PrepareStep::SeedTree, seeded)?;

    // 3. Environment preparation. This and step 4 work on a separate checkout of the frozen Seed
    //    commit so report files or accidental edits during checks never leak into canonical.
    progress.set(PrepareStep::Environment, StepStatus::Running)?;
    let mut check_dir = tmp.path().join("baseline_check");
    clone_frozen(&scratch, &check_dir)?;
    let changed = environment(&check_dir)?;
    let installed = match changed {
        Some(_) => StepStatus::Ok,
        None => StepStatus::Skipped,
    };
    if let Some(files) = changed.filter(|files| !files.is_empty()) {
        candidate_seed_sha = Some(commit_dependencies(
            &scratch,
            req,
            &files,
            candidate_seed_sha.is_some(),
        )?);
        // Whatever else the package manager left in its checkout is no part of the commit.
        check_dir = tmp.path().join("baseline_with_packages");
        clone_frozen(&scratch, &check_dir)?;
    }
    progress.set(PrepareStep::Environment, installed)?;

    // 4. Baseline deterministic check (e.g. smoke_seed).
    progress.set(PrepareStep::Baseline, StepStatus::Running)?;
    if !baseline_check(&check_dir)? {
        return Err(SeedError::BaselineFailed);
    }
    progress.set(PrepareStep::Baseline, StepStatus::Ok)?;

    // 5. CAS-advance canonical refs/heads/main to the frozen Seed commit, then make its RepoProfile.
    progress.set(PrepareStep::SeedCommit, StepStatus::Running)?;
    let committed = if seeds || candidate_seed_sha.is_some() {
        StepStatus::Ok
    } else {
        StepStatus::Skipped
    };
    let seed_sha = if let Some(sha) = candidate_seed_sha {
        let scratch_str = scratch
            .to_str()
            .ok_or(SeedError::Invalid("scratch path is not valid UTF-8"))?;
        if run_git(
            req.canonical_repo,
            false,
            WHOLE_REPO,
            &["fetch", "--no-tags", "-q", "--", scratch_str, "HEAD"],
        )
        .is_none()
        {
            return Err(SeedError::GitFailed(
                "fetch seed commit into canonical failed",
            ));
        }
        // Written first: a stop in between must not leave main where nobody knows it.
        mains.record(vec![initial_main.clone(), Some(sha.clone())])?;
        move_main(
            req.canonical_repo,
            initial_main.as_deref(),
            &sha,
            "canonical main update-ref failed",
        )?;
        sha
    } else {
        initial_main.ok_or(SeedError::GitFailed("canonical main missing"))?
    };

    let profile = build_repo_profile_row(req, now)?;
    progress.set(PrepareStep::SeedCommit, committed)?;

    // 6. Land into empty source folder only if it is STILL empty (DESIGN.md §25.3 step 6). One
    //    that filled up meanwhile is left as it is, and the person is told: landing goes there.
    //    One that already has the Seed got it from a preparation nobody stored the end of.
    let mut not_empty = None;
    let landed_empty_folder = if req.source_kind == FolderKind::Empty {
        let landed_before =
            rev_parse_commit(req.source_repo, "refs/heads/main").is_some_and(|sha| {
                matches!(is_ancestor(req.canonical_repo, &sha, &seed_sha), Ok(true))
            });
        if landed_before {
            progress.set(PrepareStep::FolderLand, StepStatus::Ok)?;
            true
        } else if dir_is_empty(req.source_repo)? {
            progress.set(PrepareStep::FolderLand, StepStatus::Running)?;
            let canonical_str = req
                .canonical_repo
                .to_str()
                .ok_or(SeedError::Invalid("canonical_repo path is not valid UTF-8"))?;
            if run_git(
                req.source_repo,
                false,
                PLUMBING,
                &["init", "-q", "-b", "main"],
            )
            .is_none()
                || run_git(
                    req.source_repo,
                    false,
                    WHOLE_REPO,
                    &[
                        "fetch",
                        "--no-tags",
                        "-q",
                        "--",
                        canonical_str,
                        "refs/heads/main",
                    ],
                )
                .is_none()
                || run_git(
                    req.source_repo,
                    false,
                    WHOLE_REPO,
                    &["checkout", "-q", "-B", "main", "FETCH_HEAD"],
                )
                .is_none()
            {
                return Err(SeedError::GitFailed("land seed into empty folder failed"));
            }
            progress.set(PrepareStep::FolderLand, StepStatus::Ok)?;
            true
        } else {
            progress.set(PrepareStep::FolderLand, StepStatus::Skipped)?;
            not_empty = Some(MessageRef {
                key: MessageKey::PrepareDetailFolderNotEmpty,
                args: BTreeMap::new(),
                text_args: BTreeMap::new(),
            });
            false
        }
    } else {
        progress.set(PrepareStep::FolderLand, StepStatus::Skipped)?;
        false
    };

    Ok(SeedOutcome {
        seed_sha,
        profile,
        landed_empty_folder,
        progress: PrepareProgress {
            steps: progress.steps,
            failed_detail: None,
            log_tail: Vec::new(),
            skipped_detail: not_empty,
            suites_left_out: None,
        },
    })
}

/// Commit what is staged in `scratch` in the person's name, and name the commit.
fn commit_staged(
    scratch: &Path,
    req: &SeedRequest<'_>,
    args: &[&str],
) -> Result<String, SeedError> {
    let who = folder::person_identity(req.source_repo, req.guard.home.as_deref()).env(None);
    let who: Vec<_> = who
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    let args = [&["commit", "-q"][..], args].concat();
    let opts = Opts {
        limits: WHOLE_REPO,
        read_only: false,
        config: &[],
        env: &who,
    };
    git::run(scratch, &args, opts).ok_or(SeedError::GitFailed("git commit seed tree failed"))?;
    rev_parse_commit(scratch, "HEAD").ok_or(SeedError::GitFailed("seed HEAD missing"))
}

/// Commit the dependency files with the packages of the design (§25.3 step 5): in the Seed
/// commit when there is one, else in one of their own on top of the person's `main`.
fn commit_dependencies(
    scratch: &Path,
    req: &SeedRequest<'_>,
    files: &[(String, Vec<u8>)],
    seeded: bool,
) -> Result<String, SeedError> {
    // The project may ignore its lock file. The checks are made with it all the same.
    let mut add = vec!["add", "-f", "--"];
    for (path, data) in files {
        let file = scratch.join(path);
        if file.symlink_metadata().is_ok() {
            // Writing through a link would change what it points to.
            fs::remove_file(&file)?;
        }
        fs::write(&file, data)?;
        add.push(path);
    }
    if run_git(scratch, false, WHOLE_REPO, &add).is_none() {
        return Err(SeedError::GitFailed("git add dependency files failed"));
    }
    let args: &[&str] = if seeded {
        &["--amend", "--no-edit"]
    } else {
        &["-m", "orch: add the packages of the design"]
    };
    commit_staged(scratch, req, &[&["--allow-empty"][..], args].concat())
}

/// A checkout of its own of what `scratch` has committed.
fn clone_frozen(scratch: &Path, to: &Path) -> Result<(), SeedError> {
    let text = |path: &Path| path.to_str().map(str::to_owned);
    let (Some(from), Some(dir)) = (text(scratch), text(to)) else {
        return Err(SeedError::Invalid("scratch path is not valid UTF-8"));
    };
    let args = ["clone", "-q", "--no-hardlinks", "--", &from, &dir];
    if run_git(scratch, false, WHOLE_REPO, &args).is_none() {
        return Err(SeedError::GitFailed(
            "clone frozen seed commit for baseline check failed",
        ));
    }
    Ok(())
}

/// Whether the person's repository has the default branch to fetch. A folder that became a
/// repository only when a result landed in it as a branch ([`folder::begin_repository`]) has
/// none yet, and canonical main holds all of it. Any other commit without the branch is
/// refused: the branch was renamed or removed, and what is new would silently be left out.
fn has_default_branch(req: &SeedRequest<'_>) -> Result<bool, SeedError> {
    if folder::has_branch(req.source_repo, req.default_branch) {
        return Ok(true);
    }
    let main = rev_parse_commit(req.canonical_repo, "refs/heads/main");
    let known = |sha: &str| {
        rev_parse_commit(req.canonical_repo, sha).is_some()
            && matches!(
                is_ancestor(req.canonical_repo, sha, "refs/heads/main"),
                Ok(true)
            )
    };
    if main.is_some() && rev_parse_commit(req.source_repo, "HEAD").is_none_or(|sha| known(&sha)) {
        return Ok(false);
    }
    Err(SeedError::BranchMissing(req.default_branch.to_owned()))
}

/// Move canonical `main` from `old` (`None`: there is none yet) to `new`. A merge that moved
/// it first is [`SeedError::Moved`], any other failure `failed`.
fn move_main(
    canonical: &Path,
    old: Option<&str>,
    new: &str,
    failed: &'static str,
) -> Result<(), SeedError> {
    let args = [
        "update-ref",
        "--no-deref",
        "refs/heads/main",
        new,
        old.unwrap_or(ZERO_OID),
    ];
    if run_git(canonical, false, PLUMBING, &args).is_some() {
        return Ok(());
    }
    let main = rev_parse_commit(canonical, "refs/heads/main");
    Err(if main.as_deref() == old {
        SeedError::GitFailed(failed)
    } else {
        SeedError::Moved
    })
}

fn dir_is_empty(path: &Path) -> Result<bool, SeedError> {
    if !path.exists() {
        fs::create_dir_all(path)?;
        return Ok(true);
    }
    Ok(fs::read_dir(path)?.next().is_none())
}

fn valid_seed_rel_path(rel: &str) -> bool {
    valid_relative_path(rel) && !rel.split('/').any(|seg| seg == ".git")
}

fn stub_comment_line(rel: &str, purpose: &str) -> String {
    let clean = purpose
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("seed stub");
    if rel.ends_with(".py")
        || rel.ends_with(".sh")
        || rel.ends_with(".toml")
        || rel.ends_with(".yaml")
        || rel.ends_with(".yml")
    {
        format!("# {clean}\n")
    } else if rel.ends_with(".html") || rel.ends_with(".md") {
        format!("<!-- {clean} -->\n")
    } else {
        format!("// {clean}\n")
    }
}

fn default_gitignore(form: ArtifactForm) -> &'static str {
    match form {
        ArtifactForm::WebApp => "node_modules/\ndist/\n.env\n.env.local\n",
        ArtifactForm::MlPipeline | ArtifactForm::DataAnalysis => {
            "__pycache__/\n.venv/\n*.pyc\n.pytest_cache/\n.env\n"
        }
        _ => "target/\n__pycache__/\n.venv/\nnode_modules/\n.env\n",
    }
}

/// Two files of `commit` that the disk would take for one, as git found the disk to be when it
/// made the canonical repository: names that differ in letter case, or in their Unicode form. No
/// work folder can hold both. Empty when there are none.
fn same_name_on_disk(canonical: &Path, commit: &str) -> Result<Vec<String>, SeedError> {
    let set = |key| {
        let args = ["config", "--type=bool", "--get", key];
        run_git(canonical, true, PLUMBING, &args).is_some_and(|out| out == b"true\n")
    };
    let (case, form) = (set("core.ignoreCase"), set("core.precomposeUnicode"));
    if !case && !form {
        return Ok(Vec::new());
    }
    let args = ["ls-tree", "-r", "-z", "--name-only", commit];
    let out = run_git(canonical, true, git::STATUS, &args)
        .ok_or(SeedError::GitFailed("listing the source files failed"))?;
    let mut seen: HashMap<String, &str> = HashMap::new();
    // A name that is not UTF-8 cannot be on such a disk at all.
    for path in out
        .split(|&b| b == 0)
        .filter_map(|p| std::str::from_utf8(p).ok())
    {
        let mut key = path.to_owned();
        if form {
            key = key.nfc().collect();
        }
        if case {
            key = casefold(&key);
        }
        if let Some(other) = seen.insert(key, path)
            && other != path
        {
            return Ok(vec![other.to_owned(), path.to_owned()]);
        }
    }
    Ok(Vec::new())
}

/// The folder's name as a package name every tool takes, or `app`.
fn package_name(folder: &Path) -> String {
    let name = folder.file_name().unwrap_or_default().to_string_lossy();
    let words: Vec<String> = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let name = words.join("-");
    // Cargo refuses the names of its own crates and of its build folders.
    let taken = [
        "test",
        "core",
        "std",
        "alloc",
        "proc-macro",
        "build",
        "deps",
        "examples",
    ];
    if name.starts_with(|c: char| c.is_ascii_lowercase()) && !taken.contains(&&*name) {
        name
    } else {
        "app".to_owned()
    }
}

fn materialize_seed_tree(scratch: &Path, req: &SeedRequest<'_>) -> Result<(), SeedError> {
    // 1. .gitignore (never overwrite an existing repo's .gitignore)
    let gitignore = scratch.join(".gitignore");
    if !gitignore.exists() {
        fs::write(&gitignore, default_gitignore(req.blueprint.form))?;
    }

    // 2. .orch/profile.toml and .orch/features/README.md (Feature Map skeleton)
    let orch_dir = scratch.join(".orch");
    let features_dir = orch_dir.join("features");
    fs::create_dir_all(&features_dir)?;
    let profile_toml = orch_dir.join("profile.toml");
    if !profile_toml.exists() {
        let content = format!(
            "profile_version = 1\nform = \"{}\"\ndefault_branch = \"{}\"\nlanding_default = \"{}\"\n",
            req.blueprint.form.as_str(),
            req.default_branch,
            req.blueprint.contracts.work.landing.target.as_str(),
        );
        fs::write(&profile_toml, content)?;
    }
    let feature_map = features_dir.join("README.md");
    if !feature_map.exists() {
        let mut md = String::from("# Feature Map\n\n");
        for zone in &req.blueprint.contracts.work.zones {
            md.push_str(&format!("- `{}`: {}\n", zone.zone_id, zone.name.text));
        }
        fs::write(&feature_map, md)?;
    }

    // 3. The first files of a new project (§24.1). A repository that has its manifest has a
    //    program too.
    let starter = Stack::designed(req.blueprint).starter(&package_name(req.source_repo));
    if starter
        .first()
        .is_some_and(|(manifest, _)| !scratch.join(manifest).exists())
    {
        for (path, text) in starter {
            let target = scratch.join(path);
            if !target.exists() {
                fs::create_dir_all(target.parent().unwrap_or(scratch))?;
                fs::write(&target, text)?;
            }
        }
    }

    // 4. Skeleton entries (dirs and one-line comment stubs; never overwrite existing files).
    for entry in &req.blueprint.skeleton {
        if !valid_seed_rel_path(&entry.path) {
            return Err(SeedError::InvalidSkeletonPath(entry.path.clone()));
        }
        let target = scratch.join(&entry.path);
        match entry.kind {
            SkeletonKind::Dir => {
                fs::create_dir_all(&target)?;
            }
            SkeletonKind::File | SkeletonKind::Stub => {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                if !target.exists() {
                    fs::write(&target, stub_comment_line(&entry.path, &entry.purpose.text))?;
                }
            }
            _ => {}
        }
    }

    // 5. The settings of the guardrails that are on (§25.3). Those that an earlier preparation
    //    wrote for another version of the design go. What a person wrote or changed stays.
    for path in guardrails::setting_files() {
        let target = scratch.join(path);
        if target.symlink_metadata().is_ok_and(|m| m.is_file())
            && fs::read(&target)
                .is_ok_and(|data| std::str::from_utf8(&data).is_ok_and(guardrails::is_own))
        {
            fs::remove_file(&target)?;
        }
    }
    for (path, text) in guardrails::files(req.blueprint) {
        let target = scratch.join(path);
        if !target.exists() {
            fs::create_dir_all(target.parent().unwrap_or(scratch))?;
            fs::write(&target, text)?;
        }
    }

    Ok(())
}

fn known_main_key(repo_id: &str) -> String {
    format!("repo:{repo_id}:known_main")
}

/// Record where canonical `main` may be apart from the merges and undos made since, whose
/// commits are in their `merges` rows. `None` is a repository without a `main` yet.
pub(crate) fn remember_main(
    tx: &Transaction<'_>,
    repo_id: &str,
    mains: &[Option<String>],
    now: f64,
) -> Result<(), StoreError> {
    let value = serde_json::json!({"commits": mains, "at": now});
    kv_set(tx, &known_main_key(repo_id), &value, now)
}

/// Whether canonical `main` is on a commit the manager put there, or a person accepted (§7.1):
/// a recorded one, or that of a merge or an undo, as long as no later merge built on it. One
/// that was interrupted after it moved `main` counts. A repository without a record passes.
/// No `main` (`None`, or [`ZERO_OID`] as git writes it) is known only before the first one, and
/// again once every goal it was made for is cancelled.
pub(crate) fn is_known_main(
    conn: &Connection,
    repo_id: &str,
    main: Option<&str>,
) -> Result<bool, StoreError> {
    let main = main.filter(|sha| *sha != ZERO_OID);
    let record = kv_get(conn, &known_main_key(repo_id))?;
    let recorded = record.as_ref().is_some_and(|record| {
        let mains = record["commits"].as_array();
        mains.is_some_and(|mains| mains.contains(&serde_json::json!(main)))
    });
    let Some(main) = main else {
        // A database from before there were records has the merges.
        let merged: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM merges \
                            WHERE repo_id = ?1 AND status IN ('merged', 'committing'))",
            [repo_id],
            |r| r.get(0),
        )?;
        let Some(record) = record.filter(|_| !recorded && !merged) else {
            return Ok(!merged);
        };
        // The cancel emptied the repository (§25.3), or would have if `main` was still there. It
        // records nothing itself. Of a goal that is only prepared `main` has no more than a seed.
        return conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM goals \
                                WHERE repo_id = ?1 AND phase = 'cancelled' AND updated_at >= ?2) \
                    AND NOT EXISTS (SELECT 1 FROM goals \
                                    WHERE repo_id = ?1 AND phase NOT IN \
                                          ('intake', 'questioning', 'blueprint', 'preparing', \
                                           'prep_failed', 'cancelled')) \
                    AND NOT EXISTS (SELECT 1 FROM attempts \
                                    JOIN cards ON cards.id = attempts.card_id \
                                    WHERE cards.repo_id = ?1)",
                (repo_id, record["at"].as_f64()),
                |r| r.get(0),
            )
            .map_err(StoreError::from);
    };
    let Some(record) = record else {
        return Ok(true);
    };
    // A person can accept a main that went back to an older commit: only what was merged after
    // the record leaves a recorded commit behind.
    let since = if recorded {
        record["at"].as_f64()
    } else {
        None
    };
    let (merged, left): (bool, bool) = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM merges \
                        WHERE repo_id = ?1 AND status IN ('merged', 'committing') \
                          AND candidate_sha = ?2), \
                EXISTS (SELECT 1 FROM merges \
                        WHERE repo_id = ?1 AND status = 'merged' AND expected_old_sha = ?2 \
                          AND candidate_sha <> ?2 \
                          AND (?3 IS NULL OR COALESCE(merged_at, updated_at) >= ?3))",
        (repo_id, main, since),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok((recorded || merged) && !left)
}

/// Whether the canonical repository has a `main`, or had one that is gone now.
///
/// # Errors
/// A database failure.
pub(crate) fn ever_had_main(conn: &Connection, repo: &RepoRow) -> Result<bool, StoreError> {
    Ok(folder::has_branch(Path::new(&repo.canonical_path), "main")
        || !is_known_main(conn, &repo.id, None)?)
}

fn build_repo_profile_row(req: &SeedRequest<'_>, now: f64) -> Result<RepoProfileRow, SeedError> {
    let verification = serde_json::to_value(&req.blueprint.contracts.verification)
        .map_err(|_| SeedError::Invalid("failed to serialize verification"))?;
    let env = serde_json::to_value(&req.blueprint.contracts.environment)
        .map_err(|_| SeedError::Invalid("failed to serialize env"))?;
    let guardrail_tools = guardrails::tools(&req.blueprint.guardrails);
    let guardrail_gaps = guardrails::gaps(&req.blueprint.guardrails);
    let mut protected_extra: Vec<String> = vec![".orch/profile.toml".to_owned()];
    for g in &req.blueprint.guardrails {
        for path in &g.config_paths {
            if !protected_extra.contains(path) {
                protected_extra.push(path.clone());
            }
        }
    }
    let hash_input = serde_json::json!({
        "repo_id": req.repo_id,
        "source_kind": req.source_kind.as_str(),
        "default_branch": req.default_branch,
        "form": req.blueprint.form.as_str(),
        "languages": req.languages,
        "manifests": req.manifests,
        "verification": verification,
        "env": env,
        "guardrail_tools": guardrail_tools,
        "protected_extra": protected_extra,
        "landing_default": req.blueprint.contracts.work.landing.target.as_str(),
    });
    let hash_bytes = serde_json::to_vec(&hash_input)
        .map_err(|_| SeedError::Invalid("failed to serialize profile hash input"))?;
    let hash = format!("sha256:{}", hex::sha256(&hash_bytes));

    Ok(RepoProfileRow {
        repo_id: req.repo_id.to_owned(),
        profile_version: 1,
        source_kind: req.source_kind.as_str().to_owned(),
        default_branch: req.default_branch.to_owned(),
        remote: None,
        form: req.blueprint.form.as_str().to_owned(),
        languages: req.languages.to_vec(),
        manifests: req.manifests.to_vec(),
        verification,
        env,
        guardrail_tools,
        guardrail_gaps,
        protected_extra,
        landing_default: req
            .blueprint
            .contracts
            .work
            .landing
            .target
            .as_str()
            .to_owned(),
        hash,
        confirmed_at: now,
    })
}

/// Bring the default branch of the person's repository into canonical `main`: `main` starts there,
/// or moves on to it while it holds nothing of its own. A `main` with work of its own stays as it
/// is, whatever the person committed since: the goal was planned from it ([`planning_commit`]).
/// It moves only once the commit has been checked and recorded: the person may still rewrite one
/// that is refused, and everything stops on a `main` that is not recorded. Returns where it is.
///
/// # Errors
/// When the folder no longer passes the Screen 0 checks, the branch cannot be fetched, the disk
/// would take two of its files for one, or `main` holds work that is not `known`.
fn import_source(
    req: &SeedRequest<'_>,
    main: Option<String>,
    known: bool,
    mains: &mut impl KnownMain,
) -> Result<String, SeedError> {
    let canonical = req.canonical_repo;
    fetch_source(
        canonical,
        req.source_repo,
        req.default_branch,
        req.guard,
        &[],
    )?;
    let tip = rev_parse_commit(canonical, "FETCH_HEAD")
        .ok_or(SeedError::GitFailed("fetched source commit missing"))?;
    let next = match &main {
        Some(main) if *main != tip && !is_ancestor(canonical, main, &tip)? => {
            if !known {
                return Err(SeedError::MainMoved);
            }
            main.clone()
        }
        _ => tip,
    };
    let same = same_name_on_disk(canonical, &next)?;
    if !same.is_empty() {
        return Err(SeedError::SameNameOnDisk(same));
    }
    let stays = main.as_ref() == Some(&next);
    if stays && known {
        return Ok(next);
    }
    // Where it is now stays known too, in case it does not move after all.
    let mut commits = vec![Some(next.clone())];
    if known {
        commits.push(main.clone());
    }
    mains.record(commits)?;
    if !stays {
        move_main(
            canonical,
            main.as_deref(),
            &next,
            "move canonical main to the source failed",
        )?;
    }
    Ok(next)
}

/// The commit a goal is planned from: the tip of `branch` in the person's repository, or the
/// canonical `main` when that holds work of its own. The tip is brought in as objects only. No
/// ref and no `FETCH_HEAD` changes, so the person may still rewrite it before they confirm a
/// design, and another goal can be prepared meanwhile. Nothing names the objects, but git
/// collects none by itself here (`gc.auto=0`), and the next planning call brings them again.
///
/// # Errors
/// When the folder no longer passes the Screen 0 checks or the branch cannot be fetched.
pub(crate) fn planning_commit(
    canonical: &Path,
    source: &Path,
    branch: &str,
    guard: &FolderGuard,
) -> Result<String, SeedError> {
    fetch_source(canonical, source, branch, guard, &["--no-write-fetch-head"])?;
    let missing = SeedError::GitFailed("fetched source commit missing");
    let tip = rev_parse_commit(source, &format!("refs/heads/{branch}"))
        .and_then(|sha| rev_parse_commit(canonical, &sha))
        .ok_or(missing)?;
    match rev_parse_commit(canonical, "refs/heads/main") {
        Some(main) if !is_ancestor(canonical, &main, &tip)? => Ok(main),
        _ => Ok(tip),
    }
}

/// Fetch `branch` of the person's repository into the canonical one, updating no ref.
fn fetch_source(
    canonical: &Path,
    source: &Path,
    branch: &str,
    guard: &FolderGuard,
    options: &[&str],
) -> Result<(), SeedError> {
    let source_str = source
        .to_str()
        .ok_or(SeedError::Invalid("source_repo path is not valid UTF-8"))?;
    if !folder::repository_still_allowed(source, guard) {
        return Err(SeedError::Invalid(
            "source_repo no longer passes the Screen 0 repository checks",
        ));
    }
    let src_ref = format!("refs/heads/{branch}");
    let mut args = vec!["fetch", "--no-tags", "-q"];
    args.extend_from_slice(options);
    args.extend_from_slice(&["--", source_str, &src_ref]);
    if run_git(canonical, false, WHOLE_REPO, &args).is_none() {
        return Err(SeedError::GitFailed(
            "fetch source default branch into canonical failed",
        ));
    }
    Ok(())
}

/// The commit canonical `main` is at, `None` when git says that there is no such ref. One that
/// cannot be read is an error, never taken for a new repository.
fn canonical_main(canonical: &Path) -> Result<Option<String>, SeedError> {
    let main = rev_parse_commit(canonical, "refs/heads/main");
    let args = ["rev-parse", "--verify", "--quiet", "refs/heads/main"];
    if main.is_none() && git_exit_code(canonical, PLUMBING, &args) != Some(1) {
        return Err(SeedError::GitFailed("canonical main cannot be read"));
    }
    Ok(main)
}

fn rev_parse_commit(dir: &Path, rev: &str) -> Option<String> {
    let target = format!("{rev}^{{commit}}");
    let out = run_git(
        dir,
        true,
        PLUMBING,
        &["rev-parse", "--verify", "--quiet", &target],
    )?;
    let sha = String::from_utf8(out).ok()?.trim().to_owned();
    (sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then_some(sha)
}

/// Whether `ancestor` is an ancestor of `descendant` (`merge-base --is-ancestor` exits 0 or 1).
/// A merge-base that fails otherwise is `GitFailed`, never taken for diverged history.
fn is_ancestor(dir: &Path, ancestor: &str, descendant: &str) -> Result<bool, SeedError> {
    let args = ["merge-base", "--is-ancestor", ancestor, descendant];
    match git_exit_code(dir, PLUMBING, &args) {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(SeedError::GitFailed(
            "merge-base of source and canonical main failed",
        )),
    }
}

/// The exit code of a read-only `git -C <dir> <args>` under `limits` whose non-zero exit means
/// something; `None` when git did not run to its own end ([`git::exit_code`]).
fn git_exit_code(dir: &Path, limits: Limits, args: &[&str]) -> Option<i32> {
    git::exit_code(
        dir,
        args,
        Opts {
            limits,
            read_only: true,
            config: &[],
            env: &[],
        },
    )
}

/// `git -C <dir> <args>` under `limits` ([`PLUMBING`] or [`WHOLE_REPO`]); `read_only` adds
/// `--no-optional-locks`. `None` when git fails, runs past its deadline or prints past its cap.
fn run_git(dir: &Path, read_only: bool, limits: Limits, args: &[&str]) -> Option<Vec<u8>> {
    git::run(
        dir,
        args,
        Opts {
            limits,
            read_only,
            config: &[],
            env: &[],
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_contract::{DisplayText, SkeletonEntry, TextOrigin};
    use orch_store::v4;

    /// A guard with no orch roots, for tests about something else.
    static OPEN_GUARD: FolderGuard = FolderGuard {
        forbidden_roots: Vec::new(),
        home: None,
    };

    const NOW: f64 = 1_765_400_000.0;

    fn scenario_blueprint() -> Blueprint {
        let parsed: serde_json::Value =
            serde_json::from_str(include_str!("../../../orch-mock/scenarios/s1_web.json")).unwrap();
        for item in parsed["script"].as_array().unwrap() {
            if let Some(bp_val) = item["event"]["session"].get("blueprint")
                && !bp_val.is_null()
            {
                return serde_json::from_value(bp_val.clone()).unwrap();
            }
        }
        panic!("no blueprint in s1_web.json");
    }

    /// The manager's part, done at once. A database failure ends the preparation, as one of the
    /// manager does.
    struct Known<'a>(&'a mut Connection, &'a str);

    impl KnownMain for Known<'_> {
        fn knows(&mut self, main: &str) -> Result<bool, SeedError> {
            is_known_main(self.0, self.1, Some(main)).map_err(|_| SeedError::Stopped)
        }

        fn record(&mut self, mains: Vec<Option<String>>) -> Result<(), SeedError> {
            orch_store::write(self.0, |tx| remember_main(tx, self.1, &mains, NOW))
                .map_err(|_| SeedError::Stopped)
        }
    }

    fn main_is_known(conn: &Connection, canonical: &Path) -> bool {
        let main = rev_parse_commit(canonical, "refs/heads/main");
        is_known_main(conn, "R1", main.as_deref()).unwrap()
    }

    /// [`super::prepare_seed`] with what came of it stored, as the manager does.
    fn prepare_seed(
        conn: &mut Connection,
        req: &SeedRequest<'_>,
        now: f64,
        check: impl FnMut(&Path) -> Result<bool, SeedError>,
    ) -> Result<SeedOutcome, SeedError> {
        let mut known = Known(conn, req.repo_id);
        let out = super::prepare_seed(req, now, |_| Ok(None), check, |_| true, &mut known)?;
        orch_store::write(conn, |tx| {
            v4::upsert_repo_profile(tx, &out.profile)?;
            remember_main(tx, req.repo_id, &[Some(out.seed_sha.clone())], NOW)
        })
        .unwrap();
        Ok(out)
    }

    fn setup_db(source: &Path, canonical: &Path) -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', ?1, ?2, 'main', ?3)",
                (
                    source.to_str().unwrap(),
                    canonical.to_str().unwrap(),
                    NOW - 100.0,
                ),
            )?;
            Ok(())
        })
        .unwrap();
        (dir, conn)
    }

    /// A Git source repository with one commit on `main`.
    fn git_source(root: &Path) -> std::path::PathBuf {
        let source = root.join("git_src");
        fs::create_dir_all(&source).unwrap();
        assert!(run_git(&source, false, PLUMBING, &["init", "-q", "-b", "main"]).is_some());
        fs::write(source.join("app.txt"), "original-content\n").unwrap();
        assert!(run_git(&source, false, WHOLE_REPO, &["add", "."]).is_some());
        let dev = Opts {
            limits: WHOLE_REPO,
            read_only: false,
            config: &["user.name=dev", "user.email=dev@local"],
            env: &[],
        };
        assert!(git::run(&source, &["commit", "-q", "-m", "init"], dev).is_some());
        source
    }

    fn git_request<'a>(
        source: &'a Path,
        canonical: &'a Path,
        blueprint: &'a Blueprint,
    ) -> SeedRequest<'a> {
        SeedRequest {
            repo_id: "R1",
            source_kind: FolderKind::Git,
            source_repo: source,
            canonical_repo: canonical,
            default_branch: "main",
            blueprint,
            languages: &[],
            manifests: &[],
            guard: &OPEN_GUARD,
        }
    }

    #[test]
    fn seed_fetches_nothing_from_a_folder_that_reached_an_orch_root_or_went_partial_after_screen_0()
    {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let state = home.join(".local/state/agent-orchestrator");
        fs::create_dir_all(&state).unwrap();
        let guard = FolderGuard::new(
            state.clone(),
            home.join(".config/agent-orchestrator"),
            Some(home.clone()),
        );
        let source = git_source(tmp.path());
        let canonical = tmp.path().join("canonical.git");
        let (_db_dir, mut conn) = setup_db(&source, &canonical);
        let bp = scenario_blueprint();
        let req = SeedRequest {
            guard: &guard,
            ..git_request(&source, &canonical, &bp)
        };
        let path = source.to_str().unwrap();
        assert_eq!(folder::inspect(path, &guard).kind, FolderKind::Git);

        // After Screen 0 the folder's branches move into the state root, behind a symlink.
        let (heads, moved) = (source.join(".git/refs/heads"), state.join("heads"));
        fs::rename(&heads, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &heads).unwrap();
        assert!(matches!(
            prepare_seed(&mut conn, &req, NOW, |_| Ok(true)),
            Err(SeedError::Invalid(_))
        ));
        assert!(rev_parse_commit(&canonical, "refs/heads/main").is_none());
        assert!(v4::get_repo_profile(&conn, "R1").unwrap().is_none());

        fs::remove_file(&heads).unwrap();
        fs::rename(&moved, &heads).unwrap();
        // Nor from one that became a partial clone.
        let promisor = ["config", "remote.origin.promisor", "true"];
        assert!(run_git(&source, false, PLUMBING, &promisor).is_some());
        assert!(matches!(
            prepare_seed(&mut conn, &req, NOW, |_| Ok(true)),
            Err(SeedError::Invalid(_))
        ));
        assert!(rev_parse_commit(&canonical, "refs/heads/main").is_none());
        let unset = ["config", "--unset", "remote.origin.promisor"];
        assert!(run_git(&source, false, PLUMBING, &unset).is_some());
        let out = prepare_seed(&mut conn, &req, NOW, |_| Ok(true)).unwrap();
        assert_eq!(
            rev_parse_commit(&canonical, "refs/heads/main").as_deref(),
            Some(out.seed_sha.as_str())
        );
    }

    #[test]
    fn a_package_name_is_one_every_tool_takes() {
        for (folder, name) in [
            ("/x/Ledger Tool", "ledger-tool"),
            ("/x/notes_2", "notes-2"),
            ("/x/2024 plan", "app"),
            ("/x/가계부", "app"),
            ("/x/test", "app"),
            ("/", "app"),
        ] {
            assert_eq!(package_name(Path::new(folder)), name, "{folder}");
        }
    }

    /// What `git <args>` prints in `dir`.
    fn says(dir: &Path, args: &[&str]) -> String {
        let out = run_git(dir, true, PLUMBING, args).unwrap();
        String::from_utf8(out).unwrap().trim().to_owned()
    }

    /// The person goes back to the design after the first preparation, and confirms another one.
    #[test]
    fn a_second_preparation_writes_the_settings_of_the_design_it_has() {
        use crate::policy::schema::Guardrails;
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("project");
        let canonical = tmp.path().join("canonical.git");
        fs::create_dir_all(&source).unwrap();
        let (_db_dir, mut conn) = setup_db(&source, &canonical);
        let mut bp = scenario_blueprint();
        bp.layers = vec!["ui".to_owned(), "store".to_owned()];
        bp.skeleton = bp.layers.iter().map(|l| layer(l)).collect();
        guardrails::set(
            &mut bp,
            guardrails::seeded(Stack::Pytest, Guardrails::Strict, true),
        );
        assert!(guardrails::switch(&mut bp, "py.ruff.bugbear", false));
        let mut prepare = |bp: &Blueprint| {
            let req = SeedRequest {
                source_kind: FolderKind::Empty,
                ..git_request(&source, &canonical, bp)
            };
            prepare_seed(&mut conn, &req, NOW, |_| Ok(true)).unwrap();
        };
        let text = |name: &str| says(&canonical, &["show", &format!("main:{name}")]);
        prepare(&bp);
        assert!(!text("ruff.toml").contains("\"B\""));
        assert!(text(".importlinter").ends_with("layers =\n    ui\n    store"));

        bp.layers.reverse();
        for (rule, on) in [("py.ruff.bugbear", true), ("py.mypy.strict", false)] {
            assert!(guardrails::switch(&mut bp, rule, on));
        }
        prepare(&bp);
        assert!(text("ruff.toml").contains("\"B\""));
        assert!(text(".importlinter").ends_with("layers =\n    store\n    ui"));
        // A tool without a rule leaves no settings behind.
        let files = says(&canonical, &["ls-tree", "-r", "--name-only", "main"]);
        assert!(!files.contains("mypy.ini"), "{files}");
        assert!(files.contains("ui/__init__.py"), "{files}");
        let main = says(&canonical, &["rev-parse", "main"]);
        prepare(&bp);
        assert_eq!(says(&canonical, &["rev-parse", "main"]), main);

        // What a person changed or wrote stays, whatever the design says.
        let work = tmp.path().join("work");
        let (from, to) = (canonical.to_str().unwrap(), work.to_str().unwrap());
        says(tmp.path(), &["clone", "-q", from, to]);
        let ruff = fs::read_to_string(work.join("ruff.toml")).unwrap();
        fs::write(work.join("ruff.toml"), format!("line-length = 90\n{ruff}")).unwrap();
        let layers = fs::read_to_string(work.join(".importlinter")).unwrap();
        fs::write(work.join(".importlinter"), format!("{layers}# mine\n")).unwrap();
        fs::write(work.join("mypy.ini"), "[mypy]\n").unwrap();
        says(&work, &["add", "-A"]);
        let who = ["-c", "user.name=a", "-c", "user.email=a@b.c"];
        let commit = [&who[..], &["commit", "-q", "-m", "Mine"]].concat();
        says(&work, &commit);
        says(&work, &["push", "-q", "origin", "HEAD:main"]);
        let own = says(&canonical, &["rev-parse", "main"]);
        orch_store::write(&mut conn, |tx| remember_main(tx, "R1", &[Some(own)], NOW)).unwrap();
        let before = ["ruff.toml", ".importlinter", "mypy.ini"].map(text);
        bp.layers.reverse();
        for (rule, on) in [("py.ruff.bugbear", false), ("py.mypy.strict", true)] {
            assert!(guardrails::switch(&mut bp, rule, on));
        }
        let req = SeedRequest {
            source_kind: FolderKind::Empty,
            ..git_request(&source, &canonical, &bp)
        };
        prepare_seed(&mut conn, &req, NOW, |_| Ok(true)).unwrap();
        assert_eq!(["ruff.toml", ".importlinter", "mypy.ini"].map(text), before);
    }

    /// The folder of a layer.
    fn layer(name: &str) -> SkeletonEntry {
        SkeletonEntry {
            path: format!("src/{name}"),
            kind: SkeletonKind::Dir,
            purpose: DisplayText::new(name, TextOrigin::Engine),
            layer: Some(name.to_owned()),
        }
    }

    #[test]
    fn packages_come_before_the_baseline_and_without_them_nothing_is_committed() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("project");
        let canonical = tmp.path().join("canonical.git");
        fs::create_dir_all(&source).unwrap();
        let (_db_dir, mut conn) = setup_db(&source, &canonical);
        let bp = scenario_blueprint();
        let req = SeedRequest {
            repo_id: "R1",
            source_kind: FolderKind::Empty,
            source_repo: &source,
            canonical_repo: &canonical,
            default_branch: "main",
            blueprint: &bp,
            languages: &[],
            manifests: &[],
            guard: &OPEN_GUARD,
        };
        let mut prepare = |found: Result<Option<Files>, SeedError>| {
            let mut steps = Vec::new();
            let out = super::prepare_seed(
                &req,
                NOW,
                |dir| {
                    assert!(dir.join(".orch/profile.toml").exists());
                    // An installer leaves things behind.
                    fs::write(dir.join("debug.log"), "x")?;
                    found
                },
                |dir| {
                    assert!(!dir.join("debug.log").exists());
                    Ok(fs::read(dir.join("requirements.txt")).is_ok_and(|t| t == b"attrs\n"))
                },
                |now| {
                    steps = now.to_vec();
                    true
                },
                &mut Known(&mut conn, "R1"),
            );
            (out, steps)
        };
        let (failed, steps) = prepare(Err(SeedError::EnvironmentFailed {
            manager: "npm",
            log: vec!["npm error 404".to_owned()],
        }));
        assert!(matches!(failed, Err(SeedError::EnvironmentFailed { .. })));
        assert!(steps.contains(&(PrepareStep::Environment, StepStatus::Running)));
        assert!(steps.contains(&(PrepareStep::Baseline, StepStatus::Pending)));
        assert_eq!(rev_parse_commit(&canonical, "refs/heads/main"), None);

        let files = vec![("requirements.txt".to_owned(), b"attrs\n".to_vec())];
        let (done, steps) = prepare(Ok(Some(files)));
        assert_eq!(done.unwrap().progress.steps, steps);
        assert!(steps.contains(&(PrepareStep::Environment, StepStatus::Ok)));
        // They are part of the first commit, and nothing else of the installation is.
        assert_eq!(says(&canonical, &["rev-list", "--count", "main"]), "1");
        let shown = says(&canonical, &["show", "main:requirements.txt"]);
        assert_eq!(shown, "attrs");
        let names = says(&canonical, &["ls-tree", "-r", "--name-only", "main"]);
        assert!(!names.contains("debug.log"), "{names}");
    }

    #[test]
    fn an_existing_repository_gets_the_packages_of_the_design_and_nothing_else() {
        let tmp = tempfile::tempdir().unwrap();
        let source = git_source(tmp.path());
        let canonical = tmp.path().join("canonical.git");
        let (_db_dir, mut conn) = setup_db(&source, &canonical);
        let bp = scenario_blueprint();
        let req = SeedRequest {
            repo_id: "R1",
            source_kind: FolderKind::Git,
            source_repo: &source,
            canonical_repo: &canonical,
            default_branch: "main",
            blueprint: &bp,
            languages: &[],
            manifests: &[],
            guard: &OPEN_GUARD,
        };
        let mut prepare = |files: Files| {
            let mut known = Known(&mut conn, "R1");
            super::prepare_seed(
                &req,
                NOW,
                |_| Ok(Some(files)),
                |dir| Ok(dir.join("requirements.txt").exists()),
                |_| true,
                &mut known,
            )
            .unwrap()
        };
        let files = vec![("requirements.txt".to_owned(), b"attrs\n".to_vec())];
        let out = prepare(files);
        let steps = out.progress.steps;
        assert!(steps.contains(&(PrepareStep::SeedTree, StepStatus::Skipped)));
        assert!(steps.contains(&(PrepareStep::SeedCommit, StepStatus::Ok)));
        let own = rev_parse_commit(&source, "main").unwrap();
        assert_eq!(says(&canonical, &["rev-parse", "main^"]), own);
        let changed = says(&canonical, &["diff", "--name-only", "main^", "main"]);
        assert_eq!(changed, "requirements.txt");

        // The manager stopped before it stored that: the packages are there by now.
        let again = prepare(Vec::new());
        assert_eq!(again.seed_sha, out.seed_sha);
        assert!(main_is_known(&conn, &canonical));
    }

    #[test]
    fn seeds_empty_folder_commits_to_canonical_persists_profile_and_lands_via_fetch() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("project");
        let canonical = tmp.path().join("canonical.git");
        fs::create_dir_all(&source).unwrap();
        let (_db_dir, mut conn) = setup_db(&source, &canonical);

        let mut bp = scenario_blueprint();
        bp.skeleton = vec![
            SkeletonEntry {
                path: "src".into(),
                kind: SkeletonKind::Dir,
                purpose: DisplayText::new("source root", TextOrigin::Model),
                layer: None,
            },
            SkeletonEntry {
                path: "src/app.py".into(),
                kind: SkeletonKind::Stub,
                purpose: DisplayText::new("CLI entrypoint", TextOrigin::Model),
                layer: None,
            },
        ];

        let req = SeedRequest {
            repo_id: "R1",
            source_kind: FolderKind::Empty,
            source_repo: &source,
            canonical_repo: &canonical,
            default_branch: "main",
            blueprint: &bp,
            languages: &["python".to_owned()],
            manifests: &["pyproject.toml".to_owned()],
            guard: &OPEN_GUARD,
        };
        let out = prepare_seed(&mut conn, &req, NOW, |scratch| {
            assert!(scratch.join(".orch/profile.toml").exists());
            assert!(scratch.join(".orch/features/README.md").exists());
            assert!(scratch.join("src/app.py").exists());
            fs::write(scratch.join("report.tmp"), "ephemeral report\n")?;
            Ok(true)
        })
        .unwrap();

        assert!(out.landed_empty_folder);
        assert_eq!(
            rev_parse_commit(&canonical, "refs/heads/main").as_deref(),
            Some(out.seed_sha.as_str())
        );
        let who = run_git(
            &canonical,
            true,
            PLUMBING,
            &[
                "log",
                "-1",
                "--format=%an <%ae>|%cn <%ce>",
                "refs/heads/main",
            ],
        )
        .unwrap();
        let manager = "agent-orchestrator <orch@localhost>";
        assert_eq!(who, format!("{manager}|{manager}\n").as_bytes());
        assert_eq!(
            rev_parse_commit(&source, "refs/heads/main").as_deref(),
            Some(out.seed_sha.as_str())
        );
        // No git alternates / shared object store.
        assert!(!source.join(".git/objects/info/alternates").exists());
        assert!(source.join(".orch/profile.toml").exists());
        assert!(source.join("src/app.py").exists());
        assert!(!source.join("report.tmp").exists(), "left by the check");

        // RepoProfile persisted in schema 4 repo_profiles.
        let stored = v4::get_repo_profile(&conn, "R1").unwrap().unwrap();
        assert_eq!(stored.hash, out.profile.hash);
        assert_eq!(stored.languages, vec!["python"]);
    }

    #[test]
    fn an_existing_repository_gets_no_seed_and_its_profile_stays_in_the_database() {
        let tmp = tempfile::tempdir().unwrap();
        let source = git_source(tmp.path());
        let canonical = tmp.path().join("canonical.git");
        let (_db_dir, mut conn) = setup_db(&source, &canonical);
        let bp = scenario_blueprint();
        let own = rev_parse_commit(&source, "refs/heads/main");
        let req = git_request(&source, &canonical, &bp);
        let out = prepare_seed(&mut conn, &req, NOW, |dir| {
            // The check runs on the person's own files.
            let names: Vec<_> = fs::read_dir(dir)?
                .flatten()
                .map(|e| e.file_name())
                .collect();
            assert_eq!(names.len(), 2, "{names:?}");
            assert!(dir.join(".git").exists() && dir.join("app.txt").exists());
            Ok(true)
        })
        .unwrap();
        assert_eq!(Some(out.seed_sha), own);
        assert_eq!(rev_parse_commit(&canonical, "refs/heads/main"), own);
        let status = |step| {
            out.progress
                .steps
                .iter()
                .find(|(s, _)| *s == step)
                .unwrap()
                .1
        };
        assert_eq!(status(PrepareStep::SeedTree), StepStatus::Skipped);
        assert_eq!(status(PrepareStep::Baseline), StepStatus::Ok);
        assert_eq!(status(PrepareStep::SeedCommit), StepStatus::Skipped);
        let stored = v4::get_repo_profile(&conn, "R1").unwrap().unwrap();
        assert_eq!(
            (stored.source_kind.as_str(), stored.hash),
            ("git", out.profile.hash)
        );
    }

    #[test]
    fn a_folder_that_filled_up_is_left_alone_and_named() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("project");
        let canonical = tmp.path().join("canonical.git");
        fs::create_dir_all(&source).unwrap();
        let (_db_dir, mut conn) = setup_db(&source, &canonical);
        let bp = scenario_blueprint();
        let req = SeedRequest {
            source_kind: FolderKind::Empty,
            ..git_request(&source, &canonical, &bp)
        };
        let out = prepare_seed(&mut conn, &req, NOW, |_| {
            fs::write(source.join("todo.txt"), "mine\n")?;
            Ok(true)
        })
        .unwrap();
        assert!(!out.landed_empty_folder);
        let last = out.progress.steps.last().unwrap();
        assert_eq!(*last, (PrepareStep::FolderLand, StepStatus::Skipped));
        let told = out.progress.skipped_detail.unwrap();
        assert_eq!(told.key, MessageKey::PrepareDetailFolderNotEmpty);
        assert_eq!(fs::read_dir(&source).unwrap().count(), 1);

        // Once it is a repository without a commit, the next goal starts from canonical main.
        assert!(folder::begin_repository(&source, "main"));
        let req = git_request(&source, &canonical, &bp);
        let next = prepare_seed(&mut conn, &req, NOW, |_| Ok(true)).unwrap();
        assert_eq!(next.seed_sha, out.seed_sha);
    }

    #[test]
    fn baseline_failure_and_traversal_skeleton_leave_canonical_and_db_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("project");
        let canonical = tmp.path().join("canonical.git");
        fs::create_dir_all(&source).unwrap();
        let (_db_dir, mut conn) = setup_db(&source, &canonical);

        // 1. Traversal skeleton path is rejected.
        let mut bad_bp = scenario_blueprint();
        bad_bp.skeleton = vec![SkeletonEntry {
            path: "../escape.py".into(),
            kind: SkeletonKind::Stub,
            purpose: DisplayText::new("bad", TextOrigin::Model),
            layer: None,
        }];
        let bad_req = SeedRequest {
            repo_id: "R1",
            source_kind: FolderKind::Empty,
            source_repo: &source,
            canonical_repo: &canonical,
            default_branch: "main",
            blueprint: &bad_bp,
            languages: &[],
            manifests: &[],
            guard: &OPEN_GUARD,
        };
        assert!(matches!(
            prepare_seed(&mut conn, &bad_req, NOW, |_| Ok(true)),
            Err(SeedError::InvalidSkeletonPath(_))
        ));

        // 2. Failing baseline check aborts before canonical commit or DB write.
        let ok_bp = scenario_blueprint();
        let ok_req = SeedRequest {
            blueprint: &ok_bp,
            ..bad_req
        };
        assert!(matches!(
            prepare_seed(&mut conn, &ok_req, NOW, |_| Ok(false)),
            Err(SeedError::BaselineFailed)
        ));
        assert!(rev_parse_commit(&canonical, "refs/heads/main").is_none());
        assert!(v4::get_repo_profile(&conn, "R1").unwrap().is_none());
        assert!(fs::read_dir(&source).unwrap().next().is_none());
    }

    #[test]
    fn baseline_side_effects_never_leak_into_canonical_and_git_retry_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("git_src");
        let canonical = tmp.path().join("canonical.git");
        fs::create_dir_all(&source).unwrap();

        // Initialize a real Git source repo with one tracked file.
        assert!(run_git(&source, false, PLUMBING, &["init", "-q", "-b", "main"]).is_some());
        fs::write(source.join("app.txt"), "original-content\n").unwrap();
        assert!(run_git(&source, false, WHOLE_REPO, &["add", "."]).is_some());
        let dev = Opts {
            limits: WHOLE_REPO,
            read_only: false,
            config: &["user.name=dev", "user.email=dev@local"],
            env: &[],
        };
        assert!(git::run(&source, &["commit", "-q", "-m", "init"], dev).is_some());

        let (_db_dir, mut conn) = setup_db(&source, &canonical);
        let bp = scenario_blueprint();
        let req = SeedRequest {
            repo_id: "R1",
            source_kind: FolderKind::Git,
            source_repo: &source,
            canonical_repo: &canonical,
            default_branch: "main",
            blueprint: &bp,
            languages: &["python".to_owned()],
            manifests: &[],
            guard: &OPEN_GUARD,
        };

        // 1. Baseline check writes report.tmp AND mutates tracked app.txt before returning Ok(true).
        let out1 = prepare_seed(&mut conn, &req, NOW, |check_dir| {
            fs::write(check_dir.join("report.tmp"), "ephemeral report\n")?;
            fs::write(check_dir.join("app.txt"), "mutated-during-check\n")?;
            Ok(true)
        })
        .unwrap();

        // Verify canonical refs/heads/main has neither report.tmp nor the mutated app.txt.
        let tree_files = String::from_utf8(
            run_git(
                &canonical,
                true,
                PLUMBING,
                &["ls-tree", "-r", "--name-only", "refs/heads/main"],
            )
            .unwrap(),
        )
        .unwrap();
        assert!(
            !tree_files.lines().any(|l| l == "report.tmp"),
            "baseline report.tmp leaked into canonical: {tree_files}"
        );
        let app_blob = String::from_utf8(
            run_git(
                &canonical,
                true,
                PLUMBING,
                &["show", "refs/heads/main:app.txt"],
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(app_blob, "original-content\n");

        // 2. Retrying prepare_seed with the exact same Git source succeeds and moves nothing.
        let out2 = prepare_seed(&mut conn, &req, NOW + 10.0, |_| Ok(true)).unwrap();
        assert_eq!(out2.seed_sha, out1.seed_sha);
        assert_eq!(
            rev_parse_commit(&canonical, "refs/heads/main").as_deref(),
            Some(out1.seed_sha.as_str())
        );
    }

    #[test]
    fn a_renamed_default_branch_is_named_and_its_old_code_is_not_prepared() {
        let tmp = tempfile::tempdir().unwrap();
        let source = git_source(tmp.path());
        let canonical = tmp.path().join("canonical.git");
        let (_db_dir, mut conn) = setup_db(&source, &canonical);
        let bp = scenario_blueprint();
        let req = git_request(&source, &canonical, &bp);
        let done = |dir: &Path, args: &[&str]| {
            let dev = Opts {
                limits: WHOLE_REPO,
                read_only: false,
                config: &["user.name=dev", "user.email=dev@local"],
                env: &[],
            };
            assert!(git::run(dir, args, dev).is_some(), "{args:?}");
        };
        let first = prepare_seed(&mut conn, &req, NOW, |_| Ok(true)).unwrap();
        done(&source, &["branch", "-m", "main", "trunk"]);
        // Nothing is new there yet.
        let same = prepare_seed(&mut conn, &req, NOW, |_| Ok(true)).unwrap();
        assert_eq!(same.seed_sha, first.seed_sha);

        fs::write(source.join("app.txt"), "new-content\n").unwrap();
        done(&source, &["commit", "-q", "-a", "-m", "new"]);
        let refused = prepare_seed(&mut conn, &req, NOW, |_| panic!("the old code is checked"));
        assert!(
            matches!(&refused, Err(SeedError::BranchMissing(b)) if b == "main"),
            "{refused:?}"
        );
        done(&source, &["branch", "-m", "trunk", "main"]);
        let read = |dir: &Path| Ok(fs::read_to_string(dir.join("app.txt"))? == "new-content\n");
        prepare_seed(&mut conn, &req, NOW, read).unwrap();

        // A folder that became a repository when a result landed there as a branch has no
        // default branch, whether the person looks at the result or not.
        let landed = tmp.path().join("landed");
        fs::create_dir(&landed).unwrap();
        assert!(folder::begin_repository(&landed, "main"));
        let result = "refs/heads/main:refs/heads/orch/G1";
        done(
            &landed,
            &["fetch", "-q", canonical.to_str().unwrap(), result],
        );
        let req = git_request(&landed, &canonical, &bp);
        prepare_seed(&mut conn, &req, NOW, read).unwrap();
        done(&landed, &["checkout", "-q", "orch/G1"]);
        prepare_seed(&mut conn, &req, NOW, read).unwrap();
    }

    #[test]
    fn a_main_that_a_merge_moved_first_is_no_git_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = git_source(tmp.path());
        let main = rev_parse_commit(&repo, "refs/heads/main").unwrap();
        let before = "1".repeat(40);
        for old in [None, Some(before.as_str())] {
            let moved = move_main(&repo, old, &main, "failed");
            assert!(matches!(moved, Err(SeedError::Moved)), "{moved:?}");
        }
        move_main(&repo, Some(&main), &main, "failed").unwrap();
        fs::write(repo.join(".git/refs/heads/main.lock"), "").unwrap();
        let locked = move_main(&repo, Some(&main), &main, "failed");
        assert!(
            matches!(locked, Err(SeedError::GitFailed("failed"))),
            "{locked:?}"
        );
    }

    #[test]
    fn a_fetch_that_never_ends_gives_up_at_its_deadline_and_leaves_no_git_running() {
        use std::time::{Duration, Instant};

        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("src");
        let canonical = tmp.path().join("canonical.git");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&canonical).unwrap();
        assert!(run_git(&source, false, PLUMBING, &["init", "-q", "-b", "main"]).is_some());
        fs::write(source.join("app.txt"), "x\n").unwrap();
        assert!(run_git(&source, false, WHOLE_REPO, &["add", "."]).is_some());
        let dev = Opts {
            limits: WHOLE_REPO,
            read_only: false,
            config: &["user.name=dev", "user.email=dev@local"],
            env: &[],
        };
        assert!(git::run(&source, &["commit", "-q", "-m", "init"], dev).is_some());
        assert!(run_git(&canonical, false, PLUMBING, &["init", "--bare", "-q"]).is_some());

        // A FIFO as the source's HEAD: the upload-pack the fetch starts blocks opening it.
        let head = source.join(".git/HEAD");
        fs::remove_file(&head).unwrap();
        git::testing::mkfifo(&head);
        let _release = git::testing::release_fifo_after(&head, Duration::from_secs(20));
        let limits = Limits {
            timeout: Duration::from_secs(1),
            ..WHOLE_REPO
        };
        let fetch = [
            "fetch",
            "--no-tags",
            "-q",
            "--",
            source.to_str().unwrap(),
            "refs/heads/main",
        ];
        let started = Instant::now();
        assert_eq!(run_git(&canonical, false, limits, &fetch), None);
        let took = started.elapsed();
        assert!(
            took >= limits.timeout && took < limits.timeout + Duration::from_secs(8),
            "returned after {took:?}"
        );
        // Neither the fetch nor the upload-pack it started is left.
        assert_eq!(git::testing::running_with(tmp.path()), Vec::<String>::new());
    }

    /// Commit `path` with the content of `app.txt` in `source`, without writing it to the disk.
    fn commit_name(source: &Path, path: &str) {
        let blob = run_git(source, true, PLUMBING, &["rev-parse", "HEAD:app.txt"]).unwrap();
        let blob = String::from_utf8(blob).unwrap();
        let entry = format!("100644,{},{path}", blob.trim());
        let dev = Opts {
            limits: WHOLE_REPO,
            read_only: false,
            // On macOS git would turn the name into its other Unicode form.
            config: &[
                "user.name=dev",
                "user.email=dev@local",
                "core.precomposeUnicode=false",
            ],
            env: &[],
        };
        for args in [
            &["update-index", "--add", "--cacheinfo", &entry][..],
            &["commit", "-q", "-m", path],
        ] {
            assert!(git::run(source, args, dev).is_some(), "{args:?}");
        }
    }

    /// As on macOS, where no work folder can hold both files.
    #[test]
    fn two_files_the_disk_takes_for_one_stop_seed_until_the_person_renames_one() {
        for (key, names) in [
            ("core.ignoreCase", ["README.md", "Readme.md"]),
            (
                "core.precomposeUnicode",
                ["\u{1112}\u{1161}\u{11ab}.md", "\u{d55c}.md"],
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let source = git_source(tmp.path());
            let canonical = tmp.path().join("canonical.git");
            fs::create_dir_all(&canonical).unwrap();
            assert!(run_git(&canonical, false, PLUMBING, &["init", "--bare", "-q"]).is_some());
            assert!(run_git(&canonical, false, PLUMBING, &["config", key, "true"]).is_some());
            let (_db_dir, mut conn) = setup_db(&source, &canonical);
            let bp = scenario_blueprint();
            let req = git_request(&source, &canonical, &bp);
            for name in names {
                commit_name(&source, name);
            }
            match prepare_seed(&mut conn, &req, NOW, |_| Ok(true)) {
                Err(SeedError::SameNameOnDisk(two)) => assert_eq!(two, names),
                other => panic!("{key}: {other:?}"),
            }

            let gone = ["rm", "-q", "--cached", "--", names[1]];
            assert!(run_git(&source, false, PLUMBING, &gone).is_some());
            commit_name(&source, "other.md");
            prepare_seed(&mut conn, &req, NOW, |_| Ok(true)).unwrap();
        }
    }

    /// The person may rewrite the commit instead of adding one, and the merges of another goal
    /// go by the main they know.
    #[test]
    fn canonical_main_stays_until_the_persons_commit_is_checked_and_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let source = git_source(tmp.path());
        let canonical = tmp.path().join("canonical.git");
        fs::create_dir_all(&canonical).unwrap();
        for args in [
            &["init", "--bare", "-q", "-b", "main"][..],
            &["config", "core.ignoreCase", "true"],
        ] {
            assert!(run_git(&canonical, false, PLUMBING, args).is_some());
        }
        let (_db_dir, mut conn) = setup_db(&source, &canonical);
        let bp = scenario_blueprint();
        let req = git_request(&source, &canonical, &bp);
        let first = prepare_seed(&mut conn, &req, NOW, |_| Ok(true)).unwrap();
        let main = || rev_parse_commit(&canonical, "refs/heads/main");
        let unmoved = |conn: &Connection| {
            assert_eq!(main().as_ref(), Some(&first.seed_sha));
            assert!(main_is_known(conn, &canonical));
        };

        // The goal lands, and the person goes on from there.
        let landed = ["fetch", "-q", canonical.to_str().unwrap(), "main"];
        assert!(run_git(&source, false, WHOLE_REPO, &landed).is_some());
        let taken = ["merge", "-q", "--ff-only", "FETCH_HEAD"];
        assert!(run_git(&source, false, WHOLE_REPO, &taken).is_some());
        for name in ["README.md", "Readme.md"] {
            commit_name(&source, name);
        }
        assert!(matches!(
            prepare_seed(&mut conn, &req, NOW, |_| Ok(true)),
            Err(SeedError::SameNameOnDisk(_))
        ));
        unmoved(&conn);

        let gone = ["rm", "-q", "--cached", "--", "Readme.md"];
        assert!(run_git(&source, false, PLUMBING, &gone).is_some());
        let dev = Opts {
            limits: WHOLE_REPO,
            read_only: false,
            config: &["user.name=dev", "user.email=dev@local"],
            env: &[],
        };
        let amend = ["commit", "-q", "--amend", "--allow-empty", "-m", "one file"];
        assert!(git::run(&source, &amend, dev).is_some());

        conn.execute_batch(
            "CREATE TEMP TRIGGER stop BEFORE INSERT ON main.kv \
             BEGIN SELECT RAISE(ABORT, 'stopped'); END;",
        )
        .unwrap();
        assert!(matches!(
            prepare_seed(&mut conn, &req, NOW, |_| Ok(true)),
            Err(SeedError::Stopped)
        ));
        conn.execute_batch("DROP TRIGGER temp.stop").unwrap();
        unmoved(&conn);

        prepare_seed(&mut conn, &req, NOW, |_| Ok(true)).unwrap();
        let tip = rev_parse_commit(&source, "HEAD").unwrap();
        assert!(is_ancestor(&canonical, &tip, &main().unwrap()).unwrap());
        assert!(main_is_known(&conn, &canonical));
    }

    /// A worker can reach the canonical repository, and nobody checked what it puts on main.
    #[test]
    fn a_commit_somebody_else_put_on_canonical_main_is_no_start_for_a_goal() {
        let tmp = tempfile::tempdir().unwrap();
        let source = git_source(tmp.path());
        let canonical = tmp.path().join("canonical.git");
        let (_db_dir, mut conn) = setup_db(&source, &canonical);
        let bp = scenario_blueprint();
        let req = git_request(&source, &canonical, &bp);
        let known = |conn: &Connection| main_is_known(conn, &canonical);
        let move_main = |to: &str| {
            let args = ["update-ref", "refs/heads/main", to];
            assert!(run_git(&canonical, false, PLUMBING, &args).is_some());
        };
        let seed = prepare_seed(&mut conn, &req, NOW, |_| Ok(true)).unwrap();
        let seed = seed.seed_sha;
        assert!(known(&conn));

        let tree = format!("{seed}^{{tree}}");
        let commit = |parent: &str| {
            let args = ["commit-tree", &tree, "-p", parent, "-m", "x"];
            let made = git::run(
                &canonical,
                &args,
                Opts {
                    limits: PLUMBING,
                    read_only: false,
                    config: &["user.name=dev", "user.email=dev@local"],
                    env: &[],
                },
            );
            String::from_utf8(made.unwrap()).unwrap().trim().to_owned()
        };
        let theirs = commit(&seed);
        move_main(&theirs);
        assert!(!known(&conn));
        assert!(matches!(
            prepare_seed(&mut conn, &req, NOW, |_| Ok(true)),
            Err(SeedError::MainMoved)
        ));
        assert!(!known(&conn));

        // A merge is known by its row, and the commit it was built on is then the past.
        orch_store::write(&mut conn, |tx| {
            tx.execute_batch(
                "INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, \
                                    updated_at) \
                 VALUES ('G1', 'R1', 'p', 'running', '[]', 1, 1); \
                 INSERT INTO lineages (id, repo_id, owns_paths, test_ids, created_at, updated_at) \
                 VALUES ('L1', 'R1', '[]', '[]', 1, 1); \
                 INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
                                    created_at, updated_at) \
                 VALUES ('C00001', 'G1', 'R1', 'L1', 's', 'build', '{}', 'merged', 1, 1);",
            )?;
            tx.execute(
                "INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, \
                                     expected_old_sha, enqueued_at, updated_at, merged_at) \
                 VALUES ('M1', 'R1', 'C00001', 'merged', ?1, ?2, ?3, ?3, ?3)",
                (&theirs, &seed, NOW + 1.0),
            )?;
            Ok(())
        })
        .unwrap();
        assert!(known(&conn));
        // So is one that was interrupted before its row said so.
        for status in ["committing", "merged"] {
            conn.execute("UPDATE merges SET status = ?1", [status])
                .unwrap();
            assert!(known(&conn), "{status}");
        }
        move_main(&seed);
        assert!(!known(&conn));
        move_main(&theirs);
        prepare_seed(&mut conn, &req, NOW, |_| Ok(true)).unwrap();
        assert!(known(&conn));
    }

    /// What was merged there and not landed yet would be on no `main` any more (§7.1).
    #[test]
    fn a_canonical_main_that_is_gone_gets_no_new_one() {
        for kind in [FolderKind::Git, FolderKind::Empty] {
            let tmp = tempfile::tempdir().unwrap();
            let source = if kind == FolderKind::Git {
                git_source(tmp.path())
            } else {
                let source = tmp.path().join("project");
                fs::create_dir_all(&source).unwrap();
                source
            };
            let canonical = tmp.path().join("canonical.git");
            let (_db_dir, mut conn) = setup_db(&source, &canonical);
            let bp = scenario_blueprint();
            let req = SeedRequest {
                source_kind: kind,
                ..git_request(&source, &canonical, &bp)
            };
            let main = || rev_parse_commit(&canonical, "refs/heads/main");
            let first = prepare_seed(&mut conn, &req, NOW, |_| Ok(true)).unwrap();
            let refused = |conn: &mut Connection| {
                let again = prepare_seed(conn, &req, NOW, |_| panic!("a check ran"));
                assert!(matches!(again, Err(SeedError::MainMoved)), "{again:?}");
            };

            let gone = ["update-ref", "-d", "refs/heads/main"];
            assert!(run_git(&canonical, false, PLUMBING, &gone).is_some());
            refused(&mut conn);
            assert_eq!(main(), None);
            // Its objects are still there, and once it is back a goal starts from it.
            let back = ["update-ref", "refs/heads/main", &first.seed_sha];
            assert!(run_git(&canonical, false, PLUMBING, &back).is_some());
            prepare_seed(&mut conn, &req, NOW, |_| Ok(true)).unwrap();
            assert!(main_is_known(&conn, &canonical));

            // Nor is a new repository made where the whole one is gone.
            let away = tmp.path().join("away.git");
            fs::rename(&canonical, &away).unwrap();
            refused(&mut conn);
            assert!(!canonical.exists());
        }
    }

    /// Git reads such a ref, but not the commit. That is neither a new project nor a `main` that
    /// somebody moved: the person is shown the step that failed.
    #[test]
    fn a_canonical_main_that_cannot_be_read_fails_the_preparation() {
        let tmp = tempfile::tempdir().unwrap();
        let source = git_source(tmp.path());
        let canonical = tmp.path().join("canonical.git");
        let (_db_dir, mut conn) = setup_db(&source, &canonical);
        let bp = scenario_blueprint();
        let req = git_request(&source, &canonical, &bp);
        prepare_seed(&mut conn, &req, NOW, |_| Ok(true)).unwrap();
        fs::rename(canonical.join("objects"), canonical.join("away")).unwrap();
        fs::create_dir(canonical.join("objects")).unwrap();
        let again = prepare_seed(&mut conn, &req, NOW, |_| panic!("a check ran"));
        assert!(
            matches!(&again, Err(SeedError::GitFailed(m)) if *m == "canonical main cannot be read"),
            "{again:?}"
        );
    }

    /// A database from before there were records of `main` has its merges.
    #[test]
    fn a_repository_with_merges_had_a_main() {
        let tmp = tempfile::tempdir().unwrap();
        let (_db_dir, conn) = setup_db(tmp.path(), tmp.path());
        let known = || is_known_main(&conn, "R1", None).unwrap();
        assert!(known());
        conn.execute_batch(
            "INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, \
                                updated_at) \
             VALUES ('G1', 'R1', 'p', 'running', '[]', 1, 1); \
             INSERT INTO lineages (id, repo_id, owns_paths, test_ids, created_at, updated_at) \
             VALUES ('L1', 'R1', '[]', '[]', 1, 1); \
             INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
                                created_at, updated_at) \
             VALUES ('C00001', 'G1', 'R1', 'L1', 's', 'build', '{}', 'merged', 1, 1); \
             INSERT INTO merges (id, repo_id, card_id, status, enqueued_at, updated_at) \
             VALUES ('M1', 'R1', 'C00001', 'queued', 1, 1);",
        )
        .unwrap();
        assert!(known(), "nothing was merged yet");
        for status in ["committing", "merged"] {
            conn.execute("UPDATE merges SET status = ?1", [status])
                .unwrap();
            assert!(!known(), "{status}");
        }
    }

    /// The cancel emptied the canonical repository, unless a goal was planned on it or worked
    /// there.
    #[test]
    fn a_main_is_only_missed_until_the_goal_it_was_made_for_is_cancelled() {
        let tmp = tempfile::tempdir().unwrap();
        let (_db_dir, mut conn) = setup_db(tmp.path(), tmp.path());
        let known = |conn: &Connection| is_known_main(conn, "R1", None).unwrap();
        conn.execute_batch(
            "INSERT INTO goals (id, repo_id, prompt, state, phase, allowed_effects, created_at, \
                                updated_at) \
             VALUES ('G1', 'R1', 'p', 'cancelled', 'cancelled', '[]', 1, 4), \
                    ('G2', 'R1', 'p', 'active', 'blueprint', '[]', 1, 9); \
             INSERT INTO lineages (id, repo_id, owns_paths, test_ids, created_at, updated_at) \
             VALUES ('L1', 'R1', '[]', '[]', 1, 1); \
             INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
                                created_at, updated_at) \
             VALUES ('C00001', 'G1', 'R1', 'L1', 's', 'build', '{}', 'ready', 1, 1);",
        )
        .unwrap();
        let main = [Some("a".repeat(40))];
        orch_store::write(&mut conn, |tx| remember_main(tx, "R1", &main, 5.0)).unwrap();
        assert!(!known(&conn), "a goal cancelled before that main was made");
        conn.execute("UPDATE goals SET updated_at = 6 WHERE id = 'G1'", [])
            .unwrap();
        for (phase, new) in [
            ("blueprint", true),
            ("preparing", true),
            ("prep_failed", true),
            ("planning", false),
            ("launching", false),
            ("running", false),
            ("done", false),
            ("cancelled", true),
        ] {
            conn.execute("UPDATE goals SET phase = ?1 WHERE id = 'G2'", [phase])
                .unwrap();
            assert_eq!(known(&conn), new, "{phase}");
        }
        conn.execute(
            "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, base_sha, \
                                   start_tree, started_at) \
             VALUES ('A1', 'C00001', 'L1', 'chore', 'o', 'local', 'b', 't', 1)",
            [],
        )
        .unwrap();
        assert!(!known(&conn), "somebody worked there");
    }

    #[test]
    fn a_retry_with_new_seed_files_commits_them_on_top_of_canonical_main() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("project");
        fs::create_dir_all(&source).unwrap();
        let canonical = tmp.path().join("canonical.git");
        let (_db_dir, mut conn) = setup_db(&source, &canonical);
        let bp = scenario_blueprint();
        let first = SeedRequest {
            source_kind: FolderKind::Empty,
            ..git_request(&source, &canonical, &bp)
        };
        let out1 = prepare_seed(&mut conn, &first, NOW, |_| Ok(true)).unwrap();

        // One more skeleton stub: `diff --cached --quiet` exits 1 and the retry commits it.
        let mut grown = scenario_blueprint();
        grown.skeleton.push(SkeletonEntry {
            path: "extra.py".into(),
            kind: SkeletonKind::Stub,
            purpose: DisplayText::new("extra", TextOrigin::Model),
            layer: None,
        });
        let second = SeedRequest {
            blueprint: &grown,
            ..first
        };
        let out2 = prepare_seed(&mut conn, &second, NOW + 10.0, |_| Ok(true)).unwrap();
        assert_ne!(out2.seed_sha, out1.seed_sha);
        assert_eq!(
            rev_parse_commit(&canonical, "refs/heads/main").as_deref(),
            Some(out2.seed_sha.as_str())
        );
        assert_eq!(
            rev_parse_commit(&canonical, &format!("{}^", out2.seed_sha)).as_deref(),
            Some(out1.seed_sha.as_str())
        );
        let extra = format!("{}:extra.py", out2.seed_sha);
        assert!(run_git(&canonical, true, PLUMBING, &["cat-file", "-e", &extra]).is_some());
    }

    /// The last goal's work was not landed, and the person committed on their own branch. The
    /// next goal is prepared on the commit it was planned from.
    #[test]
    fn a_goal_is_prepared_where_it_was_planned_when_the_person_committed_meanwhile() {
        let tmp = tempfile::tempdir().unwrap();
        let source = git_source(tmp.path());
        let canonical = tmp.path().join("canonical.git");
        let (_db_dir, mut conn) = setup_db(&source, &canonical);
        let bp = scenario_blueprint();
        let req = git_request(&source, &canonical, &bp);
        let first = prepare_seed(&mut conn, &req, NOW, |_| Ok(true)).unwrap();

        let dev = Opts {
            limits: WHOLE_REPO,
            read_only: false,
            config: &["user.name=dev", "user.email=dev@local"],
            env: &[],
        };
        // A card of the last goal was merged.
        let tree = format!("{}^{{tree}}", first.seed_sha);
        let card = ["commit-tree", &tree, "-p", &first.seed_sha, "-m", "card"];
        let card = String::from_utf8(git::run(&canonical, &card, dev).unwrap()).unwrap();
        let card = card.trim();
        let merge = ["update-ref", "refs/heads/main", card];
        assert!(run_git(&canonical, false, PLUMBING, &merge).is_some());
        let merged = [Some(card.to_owned())];
        orch_store::write(&mut conn, |tx| remember_main(tx, "R1", &merged, NOW)).unwrap();

        fs::write(source.join("theirs.txt"), "theirs\n").unwrap();
        assert!(run_git(&source, false, WHOLE_REPO, &["add", "."]).is_some());
        assert!(git::run(&source, &["commit", "-q", "-m", "theirs"], dev).is_some());
        let planned = planning_commit(&canonical, &source, "main", &OPEN_GUARD).unwrap();
        assert_eq!(planned, card);
        let second = prepare_seed(&mut conn, &req, NOW + 10.0, |_| Ok(true)).unwrap();
        assert_eq!(second.seed_sha, card);
        let main = rev_parse_commit(&canonical, "refs/heads/main");
        assert_eq!(main.as_deref(), Some(card));
    }

    fn retry_under_a_failing_git(case: &str) {
        let fake = tempfile::tempdir().unwrap();
        assert!(
            git::testing::run_child_test(
                "phase0::seed::tests::child_retry_under_a_failing_git",
                fake.path(),
                case,
            ),
            "{case}: the child test failed"
        );
    }

    #[test]
    fn a_diff_that_fails_on_a_same_input_retry_stops_seed_and_keeps_main_and_profile() {
        retry_under_a_failing_git("diff-exits-128");
    }

    #[test]
    fn a_diff_that_never_exits_on_a_same_input_retry_stops_seed_at_its_deadline() {
        retry_under_a_failing_git("diff-never-exits");
    }

    #[test]
    fn a_merge_base_that_fails_on_a_retry_is_a_git_failure_not_diverged_history() {
        retry_under_a_failing_git("merge-base-exits-128");
    }

    /// The three tests above in a child process whose PATH starts with a fake git: Seed once
    /// under the real git, retry the same input with one command failing, then retry again.
    #[test]
    fn child_retry_under_a_failing_git() {
        use std::time::{Duration, Instant};

        let Some((fake, case)) = git::testing::child_case() else {
            return;
        };
        let (words, hang, want) = match case.as_str() {
            "diff-exits-128" => (
                "diff --cached --quiet",
                false,
                "diff of staged seed files failed",
            ),
            "diff-never-exits" => (
                "diff --cached --quiet",
                true,
                "diff of staged seed files failed",
            ),
            "merge-base-exits-128" => (
                "merge-base --is-ancestor",
                false,
                "merge-base of source and canonical main failed",
            ),
            other => panic!("unknown case {other}"),
        };
        let tmp = tempfile::tempdir().unwrap();
        // Only a new project has a Seed to diff, only an existing repository a history to
        // compare.
        let existing = words.starts_with("merge-base");
        let source = if existing {
            git_source(tmp.path())
        } else {
            let source = tmp.path().join("project");
            fs::create_dir_all(&source).unwrap();
            source
        };
        let canonical = tmp.path().join("canonical.git");
        let (_db_dir, mut conn) = setup_db(&source, &canonical);
        let bp = scenario_blueprint();
        let mut req = git_request(&source, &canonical, &bp);
        if !existing {
            req.source_kind = FolderKind::Empty;
        }
        let out1 = prepare_seed(&mut conn, &req, NOW, |_| Ok(true)).unwrap();
        let mut healed = out1.seed_sha.clone();
        if existing {
            // The person's main moved on since.
            let dev = Opts {
                limits: WHOLE_REPO,
                read_only: false,
                config: &["user.name=dev", "user.email=dev@local"],
                env: &[],
            };
            let more = ["commit", "-q", "--allow-empty", "-m", "more"];
            assert!(git::run(&source, &more, dev).is_some());
            healed = rev_parse_commit(&source, "refs/heads/main").unwrap();
        }
        let profile = v4::get_repo_profile(&conn, "R1").unwrap();
        assert!(profile.is_some());

        git::testing::fail_git(&fake, words, hang);
        let deadline = Duration::from_secs(3);
        let cap = hang.then(|| git::testing::cap_deadlines(deadline));
        let mut baseline_ran = false;
        let started = Instant::now();
        let retry = prepare_seed(&mut conn, &req, NOW + 10.0, |_| {
            baseline_ran = true;
            Ok(true)
        });
        let took = started.elapsed();
        drop(cap);
        git::testing::heal_git(&fake);

        assert!(
            matches!(&retry, Err(SeedError::GitFailed(m)) if *m == want),
            "{case}: {retry:?}"
        );
        assert!(!baseline_ran, "{case}: the baseline ran");
        if hang {
            assert!(
                took >= deadline && took < deadline + Duration::from_secs(10),
                "{case}: returned after {took:?}"
            );
        }
        assert_eq!(
            rev_parse_commit(&canonical, "refs/heads/main").as_deref(),
            Some(out1.seed_sha.as_str()),
            "{case}: canonical main moved"
        );
        assert_eq!(v4::get_repo_profile(&conn, "R1").unwrap(), profile);

        // Under the real git again, the same input keeps its Seed commit, and main follows the
        // person's.
        let out3 = prepare_seed(&mut conn, &req, NOW + 20.0, |_| Ok(true)).unwrap();
        assert_eq!(out3.seed_sha, healed);
    }
}
