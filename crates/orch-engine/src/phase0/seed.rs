//! Phase 0 Screen 2 deterministic Seed tree, canonical Seed commit, `RepoProfile` confirmation,
//! and empty-folder initialization (DESIGN.md §25.3, §30 X13).
//!
//! No model calls run here: every file written to the Seed commit is derived deterministically
//! from the confirmed [`Blueprint`] (`skeleton`, `contracts`, `form`, `guardrails`). Object
//! transfers between `source_repo` and `canonical_repo` strictly use `git fetch --no-tags` under
//! the gitops safety options, `-c core.hooksPath=/dev/null` among them (never `--shared`,
//! alternates, or `git worktree`). Every git here runs through [`super::git::run`], with a
//! deadline and a stdout cap.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use orch_contract::{
    ArtifactForm, Blueprint, DisplayText, FolderKind, PrepareProgress, PrepareStep, SkeletonKind,
    StepStatus, TextOrigin,
};
use orch_store::read::kv_get;
use orch_store::v4::{self, RepoProfileRow};
use orch_store::write::kv_set;
use orch_store::{Connection, StoreError};
use serde_json::json;
use unicode_normalization::UnicodeNormalization as _;

use super::folder::{self, FolderGuard};
use super::git::{self, Limits, Opts, PLUMBING, WHOLE_REPO};
use crate::casefold::casefold;
use crate::diff::valid_relative_path;
use crate::hex;

const ZERO_OID: &str = "0000000000000000000000000000000000000000";
/// Author and committer of the Seed commit, as `-c` options.
pub(super) const SEED_IDENTITY: &[&str] = &["user.name=orch", "user.email=orch@local"];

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
    pub seed_sha: String,
    pub profile_hash: String,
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
    /// Canonical `main` is on a commit the manager did not put there ([`main_is_known`]).
    MainMoved,
    BaselineFailed(Box<PrepareProgress>),
    GitFailed(&'static str),
    Store(StoreError),
    Io(std::io::Error),
}

impl From<StoreError> for SeedError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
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

/// Execute Screen 2 deterministic preparation (DESIGN.md §25.3) with an optional `baseline_check`
/// hook invoked on the prepared Seed worktree before committing to canonical `main`.
///
/// # Errors
/// Returns [`SeedError`] on invalid inputs/paths, baseline check failure, git failure, I/O error,
/// or SQLite error.
pub fn prepare_seed<F>(
    conn: &mut Connection,
    req: &SeedRequest<'_>,
    now: f64,
    mut baseline_check: F,
) -> Result<SeedOutcome, SeedError>
where
    F: FnMut(&Path) -> Result<bool, SeedError>,
{
    if !now.is_finite() {
        return Err(SeedError::Invalid("now must be finite"));
    }
    if orch_store::user_version(conn)? < 4 {
        return Err(SeedError::Invalid("seed requires schema version 4"));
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

    let mut steps = initial_steps();

    // 1. Canonical bare repository setup.
    set_step(&mut steps, PrepareStep::Canonical, StepStatus::Running);
    if !req.canonical_repo.exists() {
        fs::create_dir_all(req.canonical_repo)?;
    }
    if run_git(
        req.canonical_repo,
        false,
        PLUMBING,
        &["rev-parse", "--git-dir"],
    )
    .is_none()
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
    if req.source_kind == FolderKind::Git {
        import_source(conn, req, now)?;
    }
    let initial_main = rev_parse_commit(req.canonical_repo, "refs/heads/main");
    if let Some(main) = &initial_main {
        // A commit of somebody else is not to become the start of a goal, and so a known one.
        if !main_is_known(conn, req.canonical_repo, req.repo_id)? {
            return Err(SeedError::MainMoved);
        }
        remember_main(conn, req.repo_id, &[main], now)?;
    }
    set_step(&mut steps, PrepareStep::Canonical, StepStatus::Ok);

    // 2. Materialize deterministic Seed tree in an isolated scratch repo and freeze the intended
    //    commit BEFORE running any baseline callback so check side effects can never enter Seed.
    set_step(&mut steps, PrepareStep::SeedTree, StepStatus::Running);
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

    let written = materialize_seed_tree(&scratch, req)?;
    stage(&scratch, &written)?;
    // Exit 1 is "the index differs from HEAD". Any other failure stops here: taken for changes,
    // it would commit an empty Seed and move canonical main on a same-input retry.
    let has_staged = match git_exit_code(&scratch, PLUMBING, &["diff", "--cached", "--quiet"]) {
        Some(0) => false,
        Some(1) => true,
        _ => return Err(SeedError::GitFailed("diff of staged seed files failed")),
    };
    let candidate_seed_sha = if has_staged || initial_main.is_none() {
        let commit_ok = git::run(
            &scratch,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "orch: seed repository",
            ],
            Opts {
                limits: WHOLE_REPO,
                read_only: false,
                config: SEED_IDENTITY,
                env: &[],
            },
        )
        .is_some();
        if !commit_ok {
            return Err(SeedError::GitFailed("git commit seed tree failed"));
        }
        Some(rev_parse_commit(&scratch, "HEAD").ok_or(SeedError::GitFailed("seed HEAD missing"))?)
    } else {
        None
    };
    set_step(&mut steps, PrepareStep::SeedTree, StepStatus::Ok);

    // 3. Environment preparation (local deterministic hook; skipped when no install step).
    set_step(&mut steps, PrepareStep::Environment, StepStatus::Skipped);

    // 4. Baseline deterministic check (e.g. smoke_seed) runs on a separate checkout of the frozen
    //    Seed commit so report files or accidental edits during checks never leak into canonical.
    set_step(&mut steps, PrepareStep::Baseline, StepStatus::Running);
    let check_dir = tmp.path().join("baseline_check");
    let scratch_str = scratch
        .to_str()
        .ok_or(SeedError::Invalid("scratch path is not valid UTF-8"))?;
    let check_str = check_dir
        .to_str()
        .ok_or(SeedError::Invalid("check path is not valid UTF-8"))?;
    if run_git(
        tmp.path(),
        false,
        WHOLE_REPO,
        &[
            "clone",
            "-q",
            "--no-hardlinks",
            "--",
            scratch_str,
            check_str,
        ],
    )
    .is_none()
    {
        return Err(SeedError::GitFailed(
            "clone frozen seed commit for baseline check failed",
        ));
    }
    if !baseline_check(&check_dir)? {
        set_step(&mut steps, PrepareStep::Baseline, StepStatus::Failed);
        return Err(SeedError::BaselineFailed(Box::new(PrepareProgress {
            steps,
            failed_detail: None,
            log_tail: vec![DisplayText::new(
                "baseline check failed",
                TextOrigin::Engine,
            )],
            skipped_detail: None,
        })));
    }
    set_step(&mut steps, PrepareStep::Baseline, StepStatus::Ok);

    // 5. CAS-advance canonical refs/heads/main to the frozen Seed commit, then persist RepoProfile.
    set_step(&mut steps, PrepareStep::SeedCommit, StepStatus::Running);
    let seed_sha = if let Some(sha) = candidate_seed_sha {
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
        let known: Vec<&String> = initial_main.iter().chain([&sha]).collect();
        remember_main(conn, req.repo_id, &known, now)?;
        let expected_old = initial_main.as_deref().unwrap_or(ZERO_OID);
        if run_git(
            req.canonical_repo,
            false,
            PLUMBING,
            &[
                "update-ref",
                "--no-deref",
                "refs/heads/main",
                &sha,
                expected_old,
            ],
        )
        .is_none()
        {
            return Err(SeedError::GitFailed("canonical main update-ref failed"));
        }
        sha
    } else {
        initial_main.ok_or(SeedError::GitFailed("canonical main missing"))?
    };

    let profile_row = build_repo_profile_row(req, now)?;
    let profile_hash = profile_row.hash.clone();
    orch_store::write(conn, |tx| v4::upsert_repo_profile(tx, &profile_row))?;
    set_step(&mut steps, PrepareStep::SeedCommit, StepStatus::Ok);

    // 6. Land into empty source folder only if it is STILL empty (DESIGN.md §25.3 step 6).
    let landed_empty_folder = if req.source_kind == FolderKind::Empty {
        if dir_is_empty(req.source_repo)? {
            set_step(&mut steps, PrepareStep::FolderLand, StepStatus::Running);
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
            set_step(&mut steps, PrepareStep::FolderLand, StepStatus::Ok);
            true
        } else {
            set_step(&mut steps, PrepareStep::FolderLand, StepStatus::Skipped);
            false
        }
    } else {
        set_step(&mut steps, PrepareStep::FolderLand, StepStatus::Skipped);
        false
    };

    Ok(SeedOutcome {
        seed_sha,
        profile_hash,
        landed_empty_folder,
        progress: PrepareProgress {
            steps,
            failed_detail: None,
            log_tail: Vec::new(),
            skipped_detail: None,
        },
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

/// Stage the files Seed `written` in `scratch`, less those a `.gitignore` leaves out. Never
/// `add -A`: read back from the disk, a file of the person's repository can come out changed, or
/// under a second name (a decomposed Hangul name on macOS).
fn stage(scratch: &Path, written: &[&str]) -> Result<(), SeedError> {
    if written.is_empty() {
        return Ok(());
    }
    let failed = SeedError::GitFailed("git add seed files failed");
    let paths_as_written = |limits, read_only| Opts {
        limits,
        read_only,
        config: &[],
        env: &[("GIT_LITERAL_PATHSPECS", "1")],
    };
    // `add` fails when it is given an ignored path.
    let mut args = vec!["ls-files", "-z", "--others", "--exclude-standard", "--"];
    args.extend_from_slice(written);
    let listed = git::run(scratch, &args, paths_as_written(git::STATUS, true))
        .and_then(|out| String::from_utf8(out).ok());
    let Some(listed) = listed else {
        return Err(failed);
    };
    let mut args = vec!["add", "--"];
    args.extend(listed.split_terminator('\0'));
    if args.len() > 2 && git::run(scratch, &args, paths_as_written(WHOLE_REPO, false)).is_none() {
        return Err(failed);
    }
    Ok(())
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

/// Write what of the Seed tree is not there yet. Returns the files it wrote.
fn materialize_seed_tree<'a>(
    scratch: &Path,
    req: &SeedRequest<'a>,
) -> Result<Vec<&'a str>, SeedError> {
    let mut written = Vec::new();
    // 1. .gitignore (never overwrite an existing repo's .gitignore)
    let gitignore = scratch.join(".gitignore");
    if !gitignore.exists() {
        fs::write(&gitignore, default_gitignore(req.blueprint.form))?;
        written.push(".gitignore");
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
        written.push(".orch/profile.toml");
    }
    let feature_map = features_dir.join("README.md");
    if !feature_map.exists() {
        let mut md = String::from("# Feature Map\n\n");
        for zone in &req.blueprint.contracts.work.zones {
            md.push_str(&format!("- `{}`: {}\n", zone.zone_id, zone.name.text));
        }
        fs::write(&feature_map, md)?;
        written.push(".orch/features/README.md");
    }

    // 3. Skeleton entries (dirs and one-line comment stubs; never overwrite existing files).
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
                    written.push(&entry.path);
                }
            }
            _ => {}
        }
    }

    Ok(written)
}

fn known_main_key(repo_id: &str) -> String {
    format!("repo:{repo_id}:known_main")
}

/// Record the commits Seed leaves canonical `main` on. The one a merge or an undo makes is in
/// its `merges` row.
fn remember_main(
    conn: &mut Connection,
    repo_id: &str,
    commits: &[&String],
    now: f64,
) -> Result<(), SeedError> {
    orch_store::write(conn, |tx| {
        kv_set(tx, &known_main_key(repo_id), &json!(commits), now)
    })?;
    Ok(())
}

/// Whether canonical `main` is on a commit the manager put there (§7.1). A repository whose Seed
/// was never recorded passes.
pub(crate) fn main_is_known(
    conn: &Connection,
    canonical: &Path,
    repo_id: &str,
) -> Result<bool, StoreError> {
    let main = rev_parse_commit(canonical, "refs/heads/main");
    is_known_main(conn, repo_id, main.as_deref())
}

/// As [`main_is_known`], for a canonical `main` that was read already: the last Seed, or a merge
/// or an undo that no later one built on. One that was interrupted after it moved `main` counts.
pub(crate) fn is_known_main(
    conn: &Connection,
    repo_id: &str,
    main: Option<&str>,
) -> Result<bool, StoreError> {
    let Some(seeds) = kv_get(conn, &known_main_key(repo_id))? else {
        return Ok(true);
    };
    let Some(main) = main else {
        return Ok(false);
    };
    let (merged, left): (bool, bool) = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM merges \
                        WHERE repo_id = ?1 AND status IN ('merged', 'committing') \
                          AND candidate_sha = ?2), \
                EXISTS (SELECT 1 FROM merges \
                        WHERE repo_id = ?1 AND status = 'merged' AND expected_old_sha = ?2 \
                          AND candidate_sha <> ?2)",
        [repo_id, main],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let seeded = seeds.as_array().is_some_and(|s| s.contains(&json!(main)));
    Ok((merged || seeded) && !left)
}

fn build_repo_profile_row(req: &SeedRequest<'_>, now: f64) -> Result<RepoProfileRow, SeedError> {
    let verification = serde_json::to_value(&req.blueprint.contracts.verification)
        .map_err(|_| SeedError::Invalid("failed to serialize verification"))?;
    let env = serde_json::to_value(&req.blueprint.contracts.environment)
        .map_err(|_| SeedError::Invalid("failed to serialize env"))?;
    let guardrail_tools: Vec<serde_json::Value> = req
        .blueprint
        .guardrails
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<_, _>>()
        .map_err(|_| SeedError::Invalid("failed to serialize guardrails"))?;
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
        guardrail_gaps: Vec::new(),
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
/// or moves on to it while it holds nothing of its own. It moves only once the commit has been
/// checked and recorded: the person may still rewrite one that is refused, and another goal's
/// merges stop on a `main` that is not recorded.
///
/// # Errors
/// When the folder no longer passes the Screen 0 checks, the branch cannot be fetched, the two
/// have diverged, or the disk would take two of its files for one.
fn import_source(conn: &mut Connection, req: &SeedRequest<'_>, now: f64) -> Result<(), SeedError> {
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
    let main = rev_parse_commit(canonical, "refs/heads/main");
    let known = main_is_known(conn, canonical, req.repo_id)?;
    let own_work = match &main {
        Some(main) if *main != tip && !is_ancestor(canonical, main, &tip)? => Some(main),
        _ => None,
    };
    if let Some(main) = own_work {
        if !known {
            return Err(SeedError::MainMoved);
        }
        // Canonical already includes source (e.g. retrying after an earlier Seed commit).
        if !is_ancestor(canonical, &tip, main)? {
            return Err(SeedError::GitFailed(
                "source default branch diverged from canonical main",
            ));
        }
    }
    let same = same_name_on_disk(canonical, own_work.unwrap_or(&tip))?;
    if !same.is_empty() {
        return Err(SeedError::SameNameOnDisk(same));
    }
    if own_work.is_some() {
        return Ok(());
    }
    // Where it is now stays known too, in case it does not move after all.
    let commits: Vec<&String> = main.iter().filter(|_| known).chain([&tip]).collect();
    remember_main(conn, req.repo_id, &commits, now)?;
    if main.as_ref() != Some(&tip)
        && run_git(
            canonical,
            false,
            PLUMBING,
            &[
                "update-ref",
                "--no-deref",
                "refs/heads/main",
                &tip,
                main.as_deref().unwrap_or(ZERO_OID),
            ],
        )
        .is_none()
    {
        return Err(SeedError::GitFailed(
            "moving canonical main to the source commit failed",
        ));
    }
    Ok(())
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
    use orch_contract::SkeletonEntry;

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
        assert_eq!(who, b"orch <orch@local>|orch <orch@local>\n");
        assert_eq!(
            rev_parse_commit(&source, "refs/heads/main").as_deref(),
            Some(out.seed_sha.as_str())
        );
        // No git alternates / shared object store.
        assert!(!source.join(".git/objects/info/alternates").exists());
        assert!(source.join(".orch/profile.toml").exists());
        assert!(source.join("src/app.py").exists());

        // RepoProfile persisted in schema 4 repo_profiles.
        let stored = v4::get_repo_profile(&conn, "R1").unwrap().unwrap();
        assert_eq!(stored.hash, out.profile_hash);
        assert_eq!(stored.languages, vec!["python"]);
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
            Err(SeedError::BaselineFailed(_))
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

        // 2. Retrying prepare_seed with the exact same Git source succeeds (preserving Seed commit).
        let out2 = prepare_seed(&mut conn, &req, NOW + 10.0, |_| Ok(true)).unwrap();
        assert_eq!(out2.seed_sha, out1.seed_sha);
        assert_eq!(
            rev_parse_commit(&canonical, "refs/heads/main").as_deref(),
            Some(out1.seed_sha.as_str())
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
        let add = ["update-index", "--add", "--cacheinfo", &entry];
        assert!(run_git(source, false, PLUMBING, &add).is_some());
        let dev = Opts {
            limits: WHOLE_REPO,
            read_only: false,
            config: &["user.name=dev", "user.email=dev@local"],
            env: &[],
        };
        assert!(git::run(source, &["commit", "-q", "-m", path], dev).is_some());
    }

    /// macOS git lists a decomposed name composed, so `add -A` would commit such a file twice.
    #[test]
    fn the_seed_commit_holds_only_what_seed_wrote_and_the_person_does_not_ignore() {
        let tmp = tempfile::tempdir().unwrap();
        let source = git_source(tmp.path());
        commit_name(&source, "\u{1112}\u{1161}\u{11ab}.md");
        fs::write(source.join(".gitignore"), "build/\n").unwrap();
        assert!(run_git(&source, false, PLUMBING, &["add", ".gitignore"]).is_some());
        commit_name(&source, "app copy.txt");
        let canonical = tmp.path().join("canonical.git");
        let (_db_dir, mut conn) = setup_db(&source, &canonical);
        let mut bp = scenario_blueprint();
        bp.skeleton = ["build/out.py", "docs", "src/app.py", "app.txt"]
            .map(|path| SkeletonEntry {
                path: path.into(),
                kind: match path {
                    "docs" => SkeletonKind::Dir,
                    _ => SkeletonKind::Stub,
                },
                purpose: DisplayText::new("stub", TextOrigin::Model),
                layer: None,
            })
            .to_vec();

        let req = git_request(&source, &canonical, &bp);
        let out = prepare_seed(&mut conn, &req, NOW, |_| Ok(true)).unwrap();
        let range = format!("{0}^..{0}", out.seed_sha);
        let diff = ["diff", "--name-only", "-z", &range];
        let changed = run_git(&canonical, true, WHOLE_REPO, &diff).unwrap();
        assert_eq!(
            String::from_utf8(changed).unwrap(),
            ".orch/features/README.md\0.orch/profile.toml\0src/app.py\0"
        );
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
            assert!(main_is_known(conn, &canonical, "R1").unwrap());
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
            Err(SeedError::Store(_))
        ));
        conn.execute_batch("DROP TRIGGER temp.stop").unwrap();
        unmoved(&conn);

        prepare_seed(&mut conn, &req, NOW, |_| Ok(true)).unwrap();
        let tip = rev_parse_commit(&source, "HEAD").unwrap();
        assert!(is_ancestor(&canonical, &tip, &main().unwrap()).unwrap());
        assert!(main_is_known(&conn, &canonical, "R1").unwrap());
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
        let known = |conn: &Connection| main_is_known(conn, &canonical, "R1").unwrap();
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
                    config: SEED_IDENTITY,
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
                 VALUES ('M1', 'R1', 'C00001', 'merged', ?1, ?2, 1, 1, 1)",
                [&theirs, &seed],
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

    #[test]
    fn a_retry_with_new_seed_files_commits_them_on_top_of_canonical_main() {
        let tmp = tempfile::tempdir().unwrap();
        let source = git_source(tmp.path());
        let canonical = tmp.path().join("canonical.git");
        let (_db_dir, mut conn) = setup_db(&source, &canonical);
        let bp = scenario_blueprint();
        let out1 = prepare_seed(
            &mut conn,
            &git_request(&source, &canonical, &bp),
            NOW,
            |_| Ok(true),
        )
        .unwrap();

        // One more skeleton stub: `diff --cached --quiet` exits 1 and the retry commits it.
        let mut grown = scenario_blueprint();
        grown.skeleton.push(SkeletonEntry {
            path: "extra.py".into(),
            kind: SkeletonKind::Stub,
            purpose: DisplayText::new("extra", TextOrigin::Model),
            layer: None,
        });
        let out2 = prepare_seed(
            &mut conn,
            &git_request(&source, &canonical, &grown),
            NOW + 10.0,
            |_| Ok(true),
        )
        .unwrap();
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
        let source = git_source(tmp.path());
        let canonical = tmp.path().join("canonical.git");
        let (_db_dir, mut conn) = setup_db(&source, &canonical);
        let bp = scenario_blueprint();
        let req = git_request(&source, &canonical, &bp);
        let out1 = prepare_seed(&mut conn, &req, NOW, |_| Ok(true)).unwrap();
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

        // Under the real git again, the same input keeps its Seed commit.
        let out3 = prepare_seed(&mut conn, &req, NOW + 20.0, |_| Ok(true)).unwrap();
        assert_eq!(out3.seed_sha, out1.seed_sha);
    }
}
