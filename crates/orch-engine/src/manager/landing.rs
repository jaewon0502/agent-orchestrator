//! One-click local landing from the canonical repository onto the person's source repository
//! (DESIGN.md §25.6, α25).
//!
//! Objects move only through `git fetch --no-tags` executed in the source repository: never
//! `--shared`, alternates, or `git worktree`. Every git command in the source repository clears
//! inherited `GIT_*` environment variables and forces `-c core.hooksPath=/dev/null` so repository
//! hooks never run during landing.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use orch_contract::LandingTarget;
use orch_contract::ids::{Kind, format_id, parse_id};

use crate::gitops::TRANSPORT_ENV;

const ZERO_OID: &str = "0000000000000000000000000000000000000000";

/// Why a requested `main` landing fell back to a branch landing (`orch/<goal_id>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackReason {
    /// The person's default branch is checked out and the working tree has uncommitted changes.
    DirtyWorktree,
    /// The person's default branch has commits not present on canonical `main` (not fast-forward).
    NotFastForward,
}

/// Result of a local landing attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LandingOutcome {
    /// Landed directly on the requested branch (`orch/<goal_id>`) or default branch.
    Landed {
        /// Short branch name landed (e.g. `"orch/G3"` or `"master"`).
        ref_name: String,
        /// Full 40-hex commit SHA now at `refs/heads/<ref_name>`.
        sha: String,
        /// Number of commits newly reachable compared to the previous tip, when known.
        commits: u64,
    },
    /// Requested `main` could not fast-forward cleanly; landed on `orch/<goal_id>` instead.
    FellBackToBranch {
        reason: FallbackReason,
        /// Default branch that was left untouched (e.g. `"master"`).
        skipped_default: String,
        /// Branch name actually landed (e.g. `"orch/G3"`).
        ref_name: String,
        /// Full 40-hex commit SHA now at `refs/heads/<ref_name>`.
        sha: String,
        /// Number of commits newly reachable compared to the previous tip, when known.
        commits: u64,
    },
    /// `orch/<goal_id>` already exists with commits not landed by orch; untouched.
    BranchDiverged {
        /// Existing branch that was left untouched (`"orch/G3"`).
        ref_name: String,
        /// Next unused branch name to offer the person (`"orch/G3-2"`, ...).
        suggested_ref: String,
        /// Optional fallback reason if this happened while falling back from `main`.
        fallback_from_main: Option<FallbackReason>,
    },
}

/// Errors that prevent landing from running.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LandingError {
    InvalidGoalId,
    InvalidDefaultBranch,
    InvalidRepository(&'static str),
    UnsupportedTarget,
    GitFailed(&'static str),
}

/// Inputs for one local landing operation.
#[derive(Clone, Copy, Debug)]
pub struct LandingRequest<'a> {
    pub goal_id: &'a str,
    /// Canonical bare repository whose `refs/heads/main` holds the merged result.
    pub canonical_repo: &'a Path,
    /// Person's source git repository.
    pub source_repo: &'a Path,
    /// Person's default branch name (e.g. `"main"` or `"master"`).
    pub default_branch: &'a str,
    /// Requested landing target (`Branch` or `Main`).
    pub target: LandingTarget,
    /// Commit SHA orch last landed onto `refs/heads/orch/<goal_id>`, if any, for CAS updates.
    pub last_landed_branch_sha: Option<&'a str>,
}

/// Land canonical `refs/heads/main` into the person's source repository according to
/// `DESIGN.md` §25.6.
///
/// # Errors
/// Returns [`LandingError`] if inputs are invalid, either repository is missing/unowned,
/// `target` is not locally supported (`LandingTarget::Pr`), or git cannot fetch/update refs.
pub fn land(req: &LandingRequest<'_>) -> Result<LandingOutcome, LandingError> {
    let (_, num) =
        parse_id(req.goal_id, Some(Kind::Goal)).map_err(|_| LandingError::InvalidGoalId)?;
    let goal_id = format_id(Kind::Goal, num).ok_or(LandingError::InvalidGoalId)?;
    if !matches!(req.target, LandingTarget::Branch | LandingTarget::Main) {
        return Err(LandingError::UnsupportedTarget);
    }

    let source = validate_owned_dir(req.source_repo)?;
    let canonical = validate_owned_dir(req.canonical_repo)?;
    if source == canonical {
        return Err(LandingError::InvalidRepository(
            "source and canonical repositories match",
        ));
    }
    if !is_work_tree(&source) {
        return Err(LandingError::InvalidRepository(
            "source is not a git work tree",
        ));
    }
    validate_branch_name(&source, req.default_branch)?;

    // Fetch canonical `refs/heads/main` into FETCH_HEAD only; never share object stores.
    let canonical_arg = canonical.to_str().ok_or(LandingError::InvalidRepository(
        "canonical path is not UTF-8",
    ))?;
    run_git(
        &source,
        false,
        &["fetch", "--no-tags", "--", canonical_arg, "refs/heads/main"],
    )
    .ok_or(LandingError::GitFailed("fetch from canonical failed"))?;
    let sha = rev_parse_commit(&source, "FETCH_HEAD")
        .ok_or(LandingError::GitFailed("missing fetched commit"))?;

    match req.target {
        LandingTarget::Branch => {
            land_branch(&source, &goal_id, &sha, req.last_landed_branch_sha, None)
        }
        LandingTarget::Main => land_main(
            &source,
            &goal_id,
            req.default_branch,
            &sha,
            req.last_landed_branch_sha,
        ),
        _ => Err(LandingError::UnsupportedTarget),
    }
}

fn land_branch(
    source: &Path,
    goal_id: &str,
    sha: &str,
    last_landed_sha: Option<&str>,
    fallback_from_main: Option<(FallbackReason, &str)>,
) -> Result<LandingOutcome, LandingError> {
    let ref_name = format!("orch/{goal_id}");
    let full_ref = format!("refs/heads/{ref_name}");
    if is_symbolic_ref(source, &full_ref) {
        return Err(LandingError::InvalidRepository(
            "target ref is a symbolic ref",
        ));
    }
    let existing = resolve_ref_commit(source, &full_ref);

    // Never rewrite `orch/<goal_id>` while it is checked out in this or any linked worktree.
    if !checked_out_worktrees_for(source, &full_ref)?.is_empty() {
        let suggested_ref = next_available_branch(source, &ref_name);
        return Ok(LandingOutcome::BranchDiverged {
            ref_name,
            suggested_ref,
            fallback_from_main: fallback_from_main.map(|(r, _)| r),
        });
    }

    let (old_oid, commits) = match existing {
        None => {
            let count = count_commits(source, None, sha);
            (ZERO_OID.to_owned(), count)
        }
        Some(current) => {
            if last_landed_sha == Some(current.as_str()) {
                let count = count_commits(source, Some(&current), sha);
                (current, count)
            } else {
                let suggested_ref = next_available_branch(source, &ref_name);
                return Ok(LandingOutcome::BranchDiverged {
                    ref_name,
                    suggested_ref,
                    fallback_from_main: fallback_from_main.map(|(r, _)| r),
                });
            }
        }
    };

    run_git(
        source,
        false,
        &["update-ref", "--no-deref", "--", &full_ref, sha, &old_oid],
    )
    .ok_or(LandingError::GitFailed("branch update-ref failed"))?;
    if resolve_ref_commit(source, &full_ref).as_deref() != Some(sha) {
        return Err(LandingError::GitFailed(
            "branch ref did not advance to expected commit",
        ));
    }

    match fallback_from_main {
        Some((reason, skipped_default)) => Ok(LandingOutcome::FellBackToBranch {
            reason,
            skipped_default: skipped_default.to_owned(),
            ref_name,
            sha: sha.to_owned(),
            commits,
        }),
        None => Ok(LandingOutcome::Landed {
            ref_name,
            sha: sha.to_owned(),
            commits,
        }),
    }
}

fn land_main(
    source: &Path,
    goal_id: &str,
    default_branch: &str,
    sha: &str,
    last_landed_branch_sha: Option<&str>,
) -> Result<LandingOutcome, LandingError> {
    let full_ref = format!("refs/heads/{default_branch}");
    if is_symbolic_ref(source, &full_ref) {
        return Err(LandingError::InvalidRepository(
            "target ref is a symbolic ref",
        ));
    }
    let checked_out_in = checked_out_worktrees_for(source, &full_ref)?;
    // If the default branch is checked out in another linked worktree, do not move its ref
    // out from under that worktree; fall back to branch landing instead.
    if checked_out_in.iter().any(|p| p != source) {
        return land_branch(
            source,
            goal_id,
            sha,
            last_landed_branch_sha,
            Some((FallbackReason::DirtyWorktree, default_branch)),
        );
    }
    let head_ref = symbolic_head(source);
    let checked_out = head_ref.as_deref() == Some(full_ref.as_str());
    let existing = resolve_ref_commit(source, &full_ref);

    if checked_out {
        if worktree_is_dirty(source)? {
            return land_branch(
                source,
                goal_id,
                sha,
                last_landed_branch_sha,
                Some((FallbackReason::DirtyWorktree, default_branch)),
            );
        }
        if let Some(current) = &existing
            && !is_ancestor(source, current, sha)
        {
            return land_branch(
                source,
                goal_id,
                sha,
                last_landed_branch_sha,
                Some((FallbackReason::NotFastForward, default_branch)),
            );
        }
        let commits = count_commits(source, existing.as_deref(), sha);
        let clear_merge_opts = format!("branch.{default_branch}.mergeOptions=");
        let merged = run_git(
            source,
            false,
            &[
                "-c",
                "merge.ff=only",
                "-c",
                &clear_merge_opts,
                "merge",
                "--ff-only",
                "--no-squash",
                "--no-overwrite-ignore",
                "--",
                sha,
            ],
        );
        if merged.is_none() {
            let reason = if existing
                .as_deref()
                .is_some_and(|cur| !is_ancestor(source, cur, sha))
            {
                FallbackReason::NotFastForward
            } else {
                FallbackReason::DirtyWorktree
            };
            return land_branch(
                source,
                goal_id,
                sha,
                last_landed_branch_sha,
                Some((reason, default_branch)),
            );
        }
        if resolve_ref_commit(source, &full_ref).as_deref() != Some(sha) {
            return Err(LandingError::GitFailed(
                "default branch did not advance to expected commit",
            ));
        }
        return Ok(LandingOutcome::Landed {
            ref_name: default_branch.to_owned(),
            sha: sha.to_owned(),
            commits,
        });
    }

    let (old_oid, commits) = match existing {
        None => (ZERO_OID.to_owned(), count_commits(source, None, sha)),
        Some(current) => {
            if !is_ancestor(source, &current, sha) {
                return land_branch(
                    source,
                    goal_id,
                    sha,
                    last_landed_branch_sha,
                    Some((FallbackReason::NotFastForward, default_branch)),
                );
            }
            let count = count_commits(source, Some(&current), sha);
            (current, count)
        }
    };

    if run_git(
        source,
        false,
        &["update-ref", "--no-deref", "--", &full_ref, sha, &old_oid],
    )
    .is_none()
    {
        return land_branch(
            source,
            goal_id,
            sha,
            last_landed_branch_sha,
            Some((FallbackReason::NotFastForward, default_branch)),
        );
    }
    if resolve_ref_commit(source, &full_ref).as_deref() != Some(sha) {
        return Err(LandingError::GitFailed(
            "default branch did not advance to expected commit",
        ));
    }

    Ok(LandingOutcome::Landed {
        ref_name: default_branch.to_owned(),
        sha: sha.to_owned(),
        commits,
    })
}

pub(super) fn validate_owned_dir(path: &Path) -> Result<PathBuf, LandingError> {
    if !path.is_absolute() {
        return Err(LandingError::InvalidRepository(
            "repository path must be absolute",
        ));
    }
    let canon = path
        .canonicalize()
        .map_err(|_| LandingError::InvalidRepository("repository path missing"))?;
    let meta = fs::metadata(&canon)
        .map_err(|_| LandingError::InvalidRepository("repository metadata unavailable"))?;
    // SAFETY: geteuid is always safe.
    let euid = unsafe { libc::geteuid() };
    if !meta.is_dir() || meta.uid() != euid {
        return Err(LandingError::InvalidRepository(
            "repository is not a directory owned by current user",
        ));
    }
    Ok(canon)
}

pub(super) fn validate_branch_name(source: &Path, branch: &str) -> Result<(), LandingError> {
    if branch.is_empty() || branch == "HEAD" || branch.starts_with('-') || branch.contains('\0') {
        return Err(LandingError::InvalidDefaultBranch);
    }
    run_git(source, true, &["check-ref-format", "--branch", branch])
        .map(|_| ())
        .ok_or(LandingError::InvalidDefaultBranch)
}

/// Return canonicalized paths of all worktrees (main or linked) that currently have `full_ref`
/// checked out. Fails closed if `git worktree list` cannot be read.
pub(super) fn checked_out_worktrees_for(
    dir: &Path,
    full_ref: &str,
) -> Result<Vec<PathBuf>, LandingError> {
    let out = run_git(dir, true, &["worktree", "list", "--porcelain"])
        .ok_or(LandingError::GitFailed("worktree list failed"))?;
    let text = String::from_utf8_lossy(&out);
    let mut matched = Vec::new();
    let mut current_wt: Option<PathBuf> = None;
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            let p = PathBuf::from(path);
            current_wt = Some(p.canonicalize().unwrap_or(p));
        } else if let Some(branch) = line.strip_prefix("branch ") {
            if branch == full_ref
                && let Some(wt) = current_wt.clone()
            {
                matched.push(wt);
            }
        } else if line.is_empty() {
            current_wt = None;
        }
    }
    Ok(matched)
}

pub(super) fn is_symbolic_ref(dir: &Path, full_ref: &str) -> bool {
    run_git(dir, true, &["symbolic-ref", "--quiet", "--", full_ref]).is_some()
}

fn build_git_cmd(dir: &Path, read_only: bool, args: &[&str]) -> Command {
    let path_env = std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
    let mut cmd = Command::new("git");
    cmd.env_clear()
        .env("PATH", path_env)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .envs(TRANSPORT_ENV.iter().copied());
    if read_only {
        cmd.env("GIT_OPTIONAL_LOCKS", "0");
    }
    cmd.arg("-C")
        .arg(dir)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

pub(super) fn run_git(dir: &Path, read_only: bool, args: &[&str]) -> Option<Vec<u8>> {
    let out = build_git_cmd(dir, read_only, args).output().ok()?;
    out.status.success().then_some(out.stdout)
}

pub(super) fn is_work_tree(dir: &Path) -> bool {
    run_git(dir, true, &["rev-parse", "--is-inside-work-tree"])
        .is_some_and(|out| String::from_utf8_lossy(&out).trim() == "true")
}

fn rev_parse_commit(dir: &Path, rev: &str) -> Option<String> {
    let target = format!("{rev}^{{commit}}");
    let out = run_git(dir, true, &["rev-parse", "--verify", "--quiet", &target])?;
    let sha = String::from_utf8(out).ok()?.trim().to_owned();
    (sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then_some(sha)
}

pub(super) fn resolve_ref_commit(dir: &Path, full_ref: &str) -> Option<String> {
    rev_parse_commit(dir, full_ref)
}

pub(super) fn symbolic_head(dir: &Path) -> Option<String> {
    let out = run_git(dir, true, &["symbolic-ref", "--quiet", "HEAD"])?;
    let s = String::from_utf8(out).ok()?.trim().to_owned();
    (!s.is_empty()).then_some(s)
}

pub(super) fn worktree_is_dirty(dir: &Path) -> Result<bool, LandingError> {
    let out = run_git(
        dir,
        true,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )
    .ok_or(LandingError::GitFailed("git status failed"))?;
    Ok(!out.is_empty())
}

pub(super) fn is_ancestor(dir: &Path, ancestor: &str, descendant: &str) -> bool {
    run_git(
        dir,
        true,
        &["merge-base", "--is-ancestor", ancestor, descendant],
    )
    .is_some()
}

fn count_commits(dir: &Path, old_sha: Option<&str>, new_sha: &str) -> u64 {
    let range = match old_sha {
        Some(old) => format!("{old}..{new_sha}"),
        None => new_sha.to_owned(),
    };
    run_git(dir, true, &["rev-list", "--count", &range])
        .and_then(|out| String::from_utf8(out).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn next_available_branch(dir: &Path, base: &str) -> String {
    for n in 2..=10_000u32 {
        let candidate = format!("{base}-{n}");
        let full = format!("refs/heads/{candidate}");
        if run_git(dir, true, &["show-ref", "--verify", "--quiet", &full]).is_none() {
            return candidate;
        }
    }
    format!("{base}-2")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = build_git_cmd(dir, false, args)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    struct Repos {
        _tmp: tempfile::TempDir,
        source: PathBuf,
        canonical: PathBuf,
        hook_marker: PathBuf,
    }

    impl Repos {
        fn new(default_branch: &str) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let source = root.join("source");
            let canonical = root.join("canonical.git");
            let hook_marker = root.join("hook-ran");
            fs::create_dir_all(&source).unwrap();
            fs::create_dir_all(&canonical).unwrap();

            git(&source, &["init", "-q", "-b", default_branch]);
            fs::write(source.join("app.txt"), "v1\n").unwrap();
            git(&source, &["add", "app.txt"]);
            git(&source, &["commit", "-q", "-m", "base"]);

            // Install hostile hooks in source repo; landing must never execute them.
            let hooks = source.join(".git/hooks");
            fs::create_dir_all(&hooks).unwrap();
            let script = format!(
                "#!/bin/sh\necho ran > '{}'\nexit 1\n",
                hook_marker.display()
            );
            for name in ["post-merge", "post-checkout", "pre-merge-commit"] {
                let p = hooks.join(name);
                fs::write(&p, &script).unwrap();
                fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
            }

            // Clone into bare canonical repo with `main` pointing at base commit.
            git(&canonical, &["init", "--bare", "-q"]);
            let base_sha = git(&source, &["rev-parse", "HEAD"]);
            git(
                &canonical,
                &[
                    "fetch",
                    "--no-tags",
                    source.to_str().unwrap(),
                    &format!("{base_sha}:refs/heads/main"),
                ],
            );

            Self {
                _tmp: tmp,
                source,
                canonical,
                hook_marker,
            }
        }

        /// Add a new commit on canonical `refs/heads/main` using a temporary scratch clone.
        fn add_canonical_commit(&self, file: &str, body: &str, msg: &str) -> String {
            let scratch = tempfile::tempdir().unwrap();
            let work = scratch.path().join("w");
            fs::create_dir_all(&work).unwrap();
            git(&work, &["init", "-q", "-b", "scratch"]);
            git(
                &work,
                &[
                    "fetch",
                    "--no-tags",
                    self.canonical.to_str().unwrap(),
                    "refs/heads/main",
                ],
            );
            git(&work, &["checkout", "-q", "-B", "main", "FETCH_HEAD"]);
            fs::write(work.join(file), body).unwrap();
            git(&work, &["add", file]);
            git(&work, &["commit", "-q", "-m", msg]);
            let sha = git(&work, &["rev-parse", "HEAD"]);
            git(
                &self.canonical,
                &[
                    "fetch",
                    "--no-tags",
                    work.to_str().unwrap(),
                    "refs/heads/main:refs/heads/main",
                ],
            );
            sha
        }
    }

    #[test]
    fn branch_landing_creates_updates_via_cas_and_refuses_human_commits() {
        let repos = Repos::new("main");
        let sha1 = repos.add_canonical_commit("app.txt", "v2\n", "card 1");

        // Initial branch landing creates orch/G3 without touching human worktree or hooks.
        let out = land(&LandingRequest {
            goal_id: "G3",
            canonical_repo: &repos.canonical,
            source_repo: &repos.source,
            default_branch: "main",
            target: LandingTarget::Branch,
            last_landed_branch_sha: None,
        })
        .unwrap();
        assert_eq!(
            out,
            LandingOutcome::Landed {
                ref_name: "orch/G3".into(),
                sha: sha1.clone(),
                commits: 2,
            }
        );
        assert_eq!(
            fs::read_to_string(repos.source.join("app.txt")).unwrap(),
            "v1\n"
        );
        assert!(!repos.hook_marker.exists());

        // Second landing updates orch/G3 via CAS when last_landed_branch_sha matches.
        let sha2 = repos.add_canonical_commit("app.txt", "v3\n", "card 2");
        let out2 = land(&LandingRequest {
            goal_id: "G3",
            canonical_repo: &repos.canonical,
            source_repo: &repos.source,
            default_branch: "main",
            target: LandingTarget::Branch,
            last_landed_branch_sha: Some(&sha1),
        })
        .unwrap();
        assert_eq!(
            out2,
            LandingOutcome::Landed {
                ref_name: "orch/G3".into(),
                sha: sha2.clone(),
                commits: 1,
            }
        );

        // If the person commits on orch/G3, landing refuses and suggests orch/G3-2.
        git(&repos.source, &["checkout", "-q", "orch/G3"]);
        fs::write(repos.source.join("human.txt"), "mine\n").unwrap();
        git(&repos.source, &["add", "human.txt"]);
        git(&repos.source, &["commit", "-q", "-m", "human edit"]);
        let human_sha = git(&repos.source, &["rev-parse", "HEAD"]);
        git(&repos.source, &["checkout", "-q", "main"]);

        let sha3 = repos.add_canonical_commit("app.txt", "v4\n", "card 3");
        let diverged = land(&LandingRequest {
            goal_id: "G3",
            canonical_repo: &repos.canonical,
            source_repo: &repos.source,
            default_branch: "main",
            target: LandingTarget::Branch,
            last_landed_branch_sha: Some(&sha2),
        })
        .unwrap();
        assert_eq!(
            diverged,
            LandingOutcome::BranchDiverged {
                ref_name: "orch/G3".into(),
                suggested_ref: "orch/G3-2".into(),
                fallback_from_main: None,
            }
        );
        // Human's branch commit is preserved and canonical commit was not forced over it.
        assert_eq!(
            resolve_ref_commit(&repos.source, "refs/heads/orch/G3").as_deref(),
            Some(human_sha.as_str())
        );
        assert_ne!(human_sha, sha3);
        assert!(!repos.hook_marker.exists());
    }

    #[test]
    fn main_landing_fast_forwards_clean_branch_without_running_hooks() {
        let repos = Repos::new("master");
        let sha = repos.add_canonical_commit("app.txt", "v2\n", "ship");

        let out = land(&LandingRequest {
            goal_id: "G1",
            canonical_repo: &repos.canonical,
            source_repo: &repos.source,
            default_branch: "master",
            target: LandingTarget::Main,
            last_landed_branch_sha: None,
        })
        .unwrap();
        assert_eq!(
            out,
            LandingOutcome::Landed {
                ref_name: "master".into(),
                sha: sha.clone(),
                commits: 1,
            }
        );
        assert_eq!(
            resolve_ref_commit(&repos.source, "refs/heads/master").as_deref(),
            Some(sha.as_str())
        );
        assert_eq!(
            fs::read_to_string(repos.source.join("app.txt")).unwrap(),
            "v2\n"
        );
        assert!(!repos.hook_marker.exists(), "git hooks must never run");
    }

    #[test]
    fn main_landing_falls_back_to_branch_when_worktree_is_dirty_or_diverged() {
        // Case 1: checked-out default branch with dirty worktree -> fallback to orch/G3.
        let repos = Repos::new("master");
        let base = resolve_ref_commit(&repos.source, "refs/heads/master").unwrap();
        let sha = repos.add_canonical_commit("app.txt", "v2\n", "ship");
        fs::write(repos.source.join("untracked.txt"), "wip\n").unwrap();

        let out = land(&LandingRequest {
            goal_id: "G3",
            canonical_repo: &repos.canonical,
            source_repo: &repos.source,
            default_branch: "master",
            target: LandingTarget::Main,
            last_landed_branch_sha: None,
        })
        .unwrap();
        assert_eq!(
            out,
            LandingOutcome::FellBackToBranch {
                reason: FallbackReason::DirtyWorktree,
                skipped_default: "master".into(),
                ref_name: "orch/G3".into(),
                sha: sha.clone(),
                commits: 2,
            }
        );
        assert_eq!(
            resolve_ref_commit(&repos.source, "refs/heads/master").as_deref(),
            Some(base.as_str())
        );
        assert_eq!(
            fs::read_to_string(repos.source.join("untracked.txt")).unwrap(),
            "wip\n"
        );
        assert!(!repos.hook_marker.exists());

        // Case 2: default branch diverged (non-FF) -> fallback to orch/G4.
        let repos2 = Repos::new("main");
        let sha2 = repos2.add_canonical_commit("app.txt", "v2\n", "ship");
        fs::write(repos2.source.join("local.txt"), "local\n").unwrap();
        git(&repos2.source, &["add", "local.txt"]);
        git(&repos2.source, &["commit", "-q", "-m", "local diverge"]);
        let local_tip = git(&repos2.source, &["rev-parse", "HEAD"]);

        let out2 = land(&LandingRequest {
            goal_id: "G4",
            canonical_repo: &repos2.canonical,
            source_repo: &repos2.source,
            default_branch: "main",
            target: LandingTarget::Main,
            last_landed_branch_sha: None,
        })
        .unwrap();
        assert_eq!(
            out2,
            LandingOutcome::FellBackToBranch {
                reason: FallbackReason::NotFastForward,
                skipped_default: "main".into(),
                ref_name: "orch/G4".into(),
                sha: sha2,
                commits: 2,
            }
        );
        assert_eq!(
            resolve_ref_commit(&repos2.source, "refs/heads/main").as_deref(),
            Some(local_tip.as_str())
        );
    }

    #[test]
    fn main_landing_updates_unchecked_out_default_branch_via_cas_even_when_worktree_dirty() {
        let repos = Repos::new("master");
        let sha = repos.add_canonical_commit("app.txt", "v2\n", "ship");
        // Person is working on a separate feature branch with dirty files.
        git(&repos.source, &["checkout", "-q", "-b", "feature/wip"]);
        fs::write(repos.source.join("wip.txt"), "dirty\n").unwrap();

        let out = land(&LandingRequest {
            goal_id: "G5",
            canonical_repo: &repos.canonical,
            source_repo: &repos.source,
            default_branch: "master",
            target: LandingTarget::Main,
            last_landed_branch_sha: None,
        })
        .unwrap();
        assert_eq!(
            out,
            LandingOutcome::Landed {
                ref_name: "master".into(),
                sha: sha.clone(),
                commits: 1,
            }
        );
        assert_eq!(
            resolve_ref_commit(&repos.source, "refs/heads/master").as_deref(),
            Some(sha.as_str())
        );
        // Feature branch and dirty worktree are untouched.
        assert_eq!(
            symbolic_head(&repos.source).as_deref(),
            Some("refs/heads/feature/wip")
        );
        assert_eq!(
            fs::read_to_string(repos.source.join("wip.txt")).unwrap(),
            "dirty\n"
        );
    }

    #[test]
    fn refuses_updating_checked_out_orch_branch_and_protects_linked_worktree_default_branch() {
        // Case 1: orch/G6 is currently checked out -> refuse rewriting it even with matching SHA.
        let repos = Repos::new("main");
        let sha1 = repos.add_canonical_commit("app.txt", "v2\n", "card 1");
        let first = land(&LandingRequest {
            goal_id: "G6",
            canonical_repo: &repos.canonical,
            source_repo: &repos.source,
            default_branch: "main",
            target: LandingTarget::Branch,
            last_landed_branch_sha: None,
        })
        .unwrap();
        assert!(matches!(first, LandingOutcome::Landed { .. }));
        git(&repos.source, &["checkout", "-q", "orch/G6"]);
        let _sha2 = repos.add_canonical_commit("app.txt", "v3\n", "card 2");
        let second = land(&LandingRequest {
            goal_id: "G6",
            canonical_repo: &repos.canonical,
            source_repo: &repos.source,
            default_branch: "main",
            target: LandingTarget::Branch,
            last_landed_branch_sha: Some(&sha1),
        })
        .unwrap();
        assert_eq!(
            second,
            LandingOutcome::BranchDiverged {
                ref_name: "orch/G6".into(),
                suggested_ref: "orch/G6-2".into(),
                fallback_from_main: None,
            }
        );
        assert_eq!(
            resolve_ref_commit(&repos.source, "refs/heads/orch/G6").as_deref(),
            Some(sha1.as_str())
        );

        // Case 2: default branch checked out in a linked worktree -> fall back to orch/G7.
        let repos2 = Repos::new("main");
        let base = resolve_ref_commit(&repos2.source, "refs/heads/main").unwrap();
        git(&repos2.source, &["checkout", "-q", "-b", "other"]);
        let linked = repos2._tmp.path().join("linked-main");
        git(
            &repos2.source,
            &["worktree", "add", "-q", linked.to_str().unwrap(), "main"],
        );
        let sha = repos2.add_canonical_commit("app.txt", "v2\n", "ship");
        let out = land(&LandingRequest {
            goal_id: "G7",
            canonical_repo: &repos2.canonical,
            source_repo: &repos2.source,
            default_branch: "main",
            target: LandingTarget::Main,
            last_landed_branch_sha: None,
        })
        .unwrap();
        assert_eq!(
            out,
            LandingOutcome::FellBackToBranch {
                reason: FallbackReason::DirtyWorktree,
                skipped_default: "main".into(),
                ref_name: "orch/G7".into(),
                sha,
                commits: 2,
            }
        );
        assert_eq!(
            resolve_ref_commit(&repos2.source, "refs/heads/main").as_deref(),
            Some(base.as_str())
        );
    }

    #[test]
    fn main_landing_protects_ignored_file_and_falls_back_to_branch() {
        let repos = Repos::new("main");
        // Put local.txt in .gitignore in both source and canonical.
        fs::write(repos.source.join(".gitignore"), "local.txt\n").unwrap();
        git(&repos.source, &["add", ".gitignore"]);
        git(&repos.source, &["commit", "-q", "-m", "add gitignore"]);
        let base = git(&repos.source, &["rev-parse", "HEAD"]);
        git(
            &repos.canonical,
            &[
                "fetch",
                "--no-tags",
                repos.source.to_str().unwrap(),
                &format!("{base}:refs/heads/main"),
            ],
        );

        // Canonical tracks local.txt with "incoming" (force-added).
        let scratch = tempfile::tempdir().unwrap();
        let work = scratch.path().join("w");
        fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q", "-b", "scratch"]);
        git(
            &work,
            &[
                "fetch",
                "--no-tags",
                repos.canonical.to_str().unwrap(),
                "refs/heads/main",
            ],
        );
        git(&work, &["checkout", "-q", "-B", "main", "FETCH_HEAD"]);
        fs::write(work.join("local.txt"), "incoming\n").unwrap();
        git(&work, &["add", "-f", "local.txt"]);
        git(&work, &["commit", "-q", "-m", "track local.txt"]);
        let incoming_sha = git(&work, &["rev-parse", "HEAD"]);
        git(
            &repos.canonical,
            &[
                "fetch",
                "--no-tags",
                work.to_str().unwrap(),
                "refs/heads/main:refs/heads/main",
            ],
        );

        // Person has an ignored local.txt with "original" (git status is clean!).
        fs::write(repos.source.join("local.txt"), "original\n").unwrap();
        assert!(!worktree_is_dirty(&repos.source).unwrap());

        let out = land(&LandingRequest {
            goal_id: "G8",
            canonical_repo: &repos.canonical,
            source_repo: &repos.source,
            default_branch: "main",
            target: LandingTarget::Main,
            last_landed_branch_sha: None,
        })
        .unwrap();
        assert_eq!(
            out,
            LandingOutcome::FellBackToBranch {
                reason: FallbackReason::DirtyWorktree,
                skipped_default: "main".into(),
                ref_name: "orch/G8".into(),
                sha: incoming_sha,
                commits: 3,
            }
        );
        assert_eq!(
            fs::read_to_string(repos.source.join("local.txt")).unwrap(),
            "original\n"
        );
        assert_eq!(
            resolve_ref_commit(&repos.source, "refs/heads/main").as_deref(),
            Some(base.as_str())
        );
        assert!(!worktree_is_dirty(&repos.source).unwrap());
    }

    #[test]
    fn main_landing_overrides_branch_merge_options_squash_and_advances_head() {
        let repos = Repos::new("main");
        git(
            &repos.source,
            &["config", "branch.main.mergeOptions", "--squash"],
        );
        let sha = repos.add_canonical_commit("app.txt", "v2\n", "ship");

        let out = land(&LandingRequest {
            goal_id: "G9",
            canonical_repo: &repos.canonical,
            source_repo: &repos.source,
            default_branch: "main",
            target: LandingTarget::Main,
            last_landed_branch_sha: None,
        })
        .unwrap();
        assert_eq!(
            out,
            LandingOutcome::Landed {
                ref_name: "main".into(),
                sha: sha.clone(),
                commits: 1,
            }
        );
        assert_eq!(git(&repos.source, &["rev-parse", "HEAD"]), sha);
        assert_eq!(
            resolve_ref_commit(&repos.source, "refs/heads/main").as_deref(),
            Some(sha.as_str())
        );
        assert!(!worktree_is_dirty(&repos.source).unwrap());
    }

    #[test]
    fn refuses_symbolic_ref_targets_without_moving_main_or_index() {
        let repos = Repos::new("main");
        let base = resolve_ref_commit(&repos.source, "refs/heads/main").unwrap();
        let _sha = repos.add_canonical_commit("app.txt", "v2\n", "ship");

        // Symbolic ref refs/heads/orch/G10 -> refs/heads/main must be refused before updating.
        git(
            &repos.source,
            &["symbolic-ref", "refs/heads/orch/G10", "refs/heads/main"],
        );
        let err = land(&LandingRequest {
            goal_id: "G10",
            canonical_repo: &repos.canonical,
            source_repo: &repos.source,
            default_branch: "main",
            target: LandingTarget::Branch,
            last_landed_branch_sha: Some(&base),
        })
        .unwrap_err();
        assert_eq!(
            err,
            LandingError::InvalidRepository("target ref is a symbolic ref")
        );
        assert_eq!(
            resolve_ref_commit(&repos.source, "refs/heads/main").as_deref(),
            Some(base.as_str())
        );
        assert!(is_symbolic_ref(&repos.source, "refs/heads/orch/G10"));
        assert!(!worktree_is_dirty(&repos.source).unwrap());

        // Symbolic ref passed as default_branch for Main landing must also be refused.
        git(
            &repos.source,
            &["symbolic-ref", "refs/heads/main-alias", "refs/heads/main"],
        );
        let err_main = land(&LandingRequest {
            goal_id: "G11",
            canonical_repo: &repos.canonical,
            source_repo: &repos.source,
            default_branch: "main-alias",
            target: LandingTarget::Main,
            last_landed_branch_sha: None,
        })
        .unwrap_err();
        assert_eq!(
            err_main,
            LandingError::InvalidRepository("target ref is a symbolic ref")
        );
        assert_eq!(
            resolve_ref_commit(&repos.source, "refs/heads/main").as_deref(),
            Some(base.as_str())
        );
        assert!(is_symbolic_ref(&repos.source, "refs/heads/main-alias"));
        assert!(!worktree_is_dirty(&repos.source).unwrap());
    }

    #[test]
    fn a_source_repo_config_cannot_make_a_read_run_a_program() {
        use crate::gitops::lure::{Lure, work_tree};
        let read = [
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/remotes/origin/HEAD^{commit}",
        ];
        for lure in Lure::ALL {
            let l = work_tree(lure);
            l.check_site(
                || {
                    let head = resolve_ref_commit(&l.repo, "refs/remotes/origin/HEAD");
                    assert_eq!(head, None, "{lure:?}");
                    assert!(worktree_is_dirty(&l.repo).is_err(), "{lure:?}");
                },
                || build_git_cmd(&l.repo, true, &read),
            );
        }
    }
}
