//! One-click local landing from the canonical repository onto the person's source repository
//! (DESIGN.md §25.6, α25).
//!
//! Objects move only through `git fetch --no-tags` executed in the source repository: never
//! `--shared`, alternates, or `git worktree`.
//!
//! The source is the person's folder, which may come from someone else, so no git landing runs
//! in it may start a program its repository names or write into an orch root. Before anything
//! else landing checks the source again as Screen 0 did ([`folder::check_repository`]),
//! and every git goes through [`Git::run`] as the manager's own do: the safety options of
//! [`crate::gitops::SAFE_CONFIG`] (no hooks, no fsmonitor, no submodule recursion), the hooks
//! the source's config names turned off by name, neither system nor global config, an
//! environment built from scratch with [`crate::gitops::TRANSPORT_ENV`], and a deadline. The
//! dirty check is the Screen 0 count, which turns off the filters the folder's config defines,
//! and a source that defines any is never merged into: its filters would run as the work tree
//! is updated.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io::{ErrorKind, Read as _};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use orch_contract::LandingTarget;
use orch_contract::ids::{Kind, format_id, parse_id};

use crate::gitops::{Git, GitOptions, Run, SLOW_TIMEOUT};
use crate::phase0::folder::{self, FolderGuard, Unfit};
use crate::phase0::git::Unended;

const ZERO_OID: &str = "0000000000000000000000000000000000000000";

/// Why a requested `main` landing fell back to a branch landing (`orch/<goal_id>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackReason {
    /// The person's default branch is checked out and the working tree has uncommitted changes.
    DirtyWorktree,
    /// The person's default branch has commits not present on canonical `main` (not fast-forward).
    NotFastForward,
    /// Another work tree or an unfinished rebase holds the person's default branch.
    Held,
    /// The config defines a filter driver a checkout would run, or its drivers cannot be listed.
    Filter,
    /// Git refused the merge.
    GitRefused,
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
    /// The branch already exists with commits not landed by orch; untouched.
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
    /// `step` got no answer from git or the disk (`why`). The source may well be in order, and the
    /// same landing can be tried again, also when it was the move of the ref that did not end.
    NoAnswer {
        step: &'static str,
        why: &'static str,
    },
}

impl From<Unfit> for LandingError {
    fn from(unfit: Unfit) -> Self {
        match unfit {
            Unfit::Gone(why) | Unfit::NotAllowed(why) => Self::InvalidRepository(why),
            Unfit::NoAnswer { step, why } => Self::NoAnswer { step, why },
        }
    }
}

impl LandingError {
    /// A stable word for the event log, and what exactly was wrong.
    pub(super) fn reason(&self) -> (&'static str, Option<String>) {
        match self {
            Self::InvalidGoalId => ("invalid_goal_id", None),
            Self::InvalidDefaultBranch => ("invalid_default_branch", None),
            Self::InvalidRepository(why) => ("invalid_repository", Some((*why).to_owned())),
            Self::UnsupportedTarget => ("unsupported_target", None),
            Self::GitFailed(why) => ("git_failed", Some((*why).to_owned())),
            Self::NoAnswer { step, why } => ("no_answer", Some(format!("{step}: {why}"))),
        }
    }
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
    /// The branch of a branch landing, when it is not `orch/<goal_id>` ([`free_branch`]).
    pub branch: Option<&'a str>,
    /// Commit SHA orch last landed onto that branch, if any, for CAS updates.
    pub last_landed_branch_sha: Option<&'a str>,
    /// The Screen 0 guard (orch roots and home) the source must still pass.
    pub guard: &'a FolderGuard,
}

impl LandingRequest<'_> {
    fn branch(&self, goal_id: &str) -> String {
        self.branch
            .map_or_else(|| format!("orch/{goal_id}"), str::to_owned)
    }
}

/// The name for the goal's next branch landing once `branch` is the person's to move: they
/// committed to it, or have it checked out. `None` while orch may still move it, and when the
/// source cannot be read safely, which the landing itself then says.
#[must_use]
pub fn free_branch(
    source: &Path,
    guard: &FolderGuard,
    goal_id: &str,
    branch: &str,
    last_landed_sha: Option<&str>,
) -> Option<String> {
    let source = validate_owned_dir(source).ok()?;
    folder::check_repository(&source, guard).ok()?;
    if !is_work_tree(&source).ok()? {
        return None;
    }
    let full_ref = format!("refs/heads/{branch}");
    let current = resolve_ref_commit(&source, &full_ref);
    let ours = may_move(&source, &full_ref, current.as_deref(), last_landed_sha).ok()?;
    (!ours).then(|| next_available_branch(&source, &format!("orch/{goal_id}")))
}

/// Whether [`free_branch`] could have offered `branch` for the goal, or it is the goal's own.
#[must_use]
pub fn is_goal_branch(goal_id: &str, branch: &str) -> bool {
    let own = format!("orch/{goal_id}");
    branch == own
        || branch
            .strip_prefix(&format!("{own}-"))
            .and_then(|n| n.parse::<u32>().ok().filter(|n| *n >= 2))
            .is_some_and(|n| branch == format!("{own}-{n}"))
}

/// Whether orch may move the branch at `current`: no worktree has it checked out or is in the
/// middle of rebasing it, and it is new or still where orch left it.
fn may_move(
    source: &Path,
    full_ref: &str,
    current: Option<&str>,
    last_landed_sha: Option<&str>,
) -> Result<bool, LandingError> {
    Ok((current.is_none() || current == last_landed_sha)
        && checked_out_worktrees_for(source, full_ref)?.is_empty()
        && !held_by_rebase(source, full_ref)?)
}

/// Read-only preview of how many commits will land for `req` without mutating either repository.
///
/// Counts commits reachable from canonical `refs/heads/main` since:
/// - for [`LandingTarget::Branch`]: the existing branch of the landing when it matches
///   `req.last_landed_branch_sha`, otherwise `refs/heads/<default_branch>` in `source`,
/// - for [`LandingTarget::Main`]: `refs/heads/<default_branch>` in `source`.
///
/// Returns `None` if either repository fails safety validation, canonical `refs/heads/main` is
/// missing, or the source baseline commit is not in canonical and either shares no history
/// with it or has more source-only history than the walk of `DIVERGED_WALKS` reaches.
#[must_use]
pub fn preview_commit_count(req: &LandingRequest<'_>) -> Option<u64> {
    let (_, num) = parse_id(req.goal_id, Some(Kind::Goal)).ok()?;
    let goal_id = format_id(Kind::Goal, num)?;
    if !matches!(req.target, LandingTarget::Branch | LandingTarget::Main) {
        return None;
    }

    let source = validate_owned_dir(req.source_repo).ok()?;
    let canonical = validate_owned_dir(req.canonical_repo).ok()?;
    if source == canonical {
        return None;
    }
    folder::check_repository(&source, req.guard).ok()?;
    if !is_work_tree(&source).ok()? {
        return None;
    }
    validate_branch_name(&source, req.default_branch).ok()?;

    let default_ref = format!("refs/heads/{}", req.default_branch);
    let base_sha = match req.target {
        LandingTarget::Branch => {
            let branch_ref = format!("refs/heads/{}", req.branch(&goal_id));
            match resolve_ref_commit(&source, &branch_ref) {
                Some(current) if req.last_landed_branch_sha == Some(current.as_str()) => {
                    Some(current)
                }
                _ => resolve_ref_commit(&source, &default_ref),
            }
        }
        LandingTarget::Main => resolve_ref_commit(&source, &default_ref),
        _ => return None,
    };

    let canonical_head = rev_parse_commit(&canonical, "refs/heads/main")?;
    match base_sha {
        Some(base) => {
            if rev_parse_commit(&canonical, &base).is_some()
                && is_ancestor(&canonical, &base, &canonical_head)
            {
                rev_count(&canonical, &[&canonical_head, "--not", &base])
            } else {
                diverged_commit_count(&source, &canonical, &base, &canonical_head, &DIVERGED_WALKS)
            }
        }
        None => rev_count(&canonical, &[&canonical_head]),
    }
}

/// How many commits the first landing brings to a folder that is no repository yet.
#[must_use]
pub fn first_commit_count(canonical: &Path) -> Option<u64> {
    let canonical = validate_owned_dir(canonical).ok()?;
    let head = rev_parse_commit(&canonical, "refs/heads/main")?;
    rev_count(&canonical, &[&head])
}

/// How far [`diverged_commit_count`] walks back from a source tip canonical lacks: the tip's
/// newest ancestors, one window after another until the count is exact. It gives up past the
/// last one.
const DIVERGED_WALKS: [usize; 3] = [512, 4_096, 32_768];

fn rev_count(dir: &Path, revs: &[&str]) -> Option<u64> {
    let args: Vec<&str> = ["rev-list", "--count"]
        .into_iter()
        .chain(revs.iter().copied())
        .collect();
    run_git(dir, true, &args)
        .and_then(|out| String::from_utf8(out).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

/// `git rev-list <args> --stdin` in `dir`, read-only, with `revs` one per line on its stdin,
/// so no list of commits can grow the command line toward `ARG_MAX`. git reads stdin when it
/// reaches `--stdin`, so every option in `args` applies to `revs`.
fn rev_list_stdin(dir: &Path, args: &[&str], revs: &[String]) -> Option<Vec<u8>> {
    let mut input = revs.join("\n");
    input.push('\n');
    let args: Vec<&str> = std::iter::once("rev-list")
        .chain(args.iter().copied())
        .chain(["--stdin"])
        .collect();
    run_git_with(dir, true, &args, Some(input.as_bytes()), &[])
}

/// The listed commits of `shas` that exist in `dir`, in one read-only git rev-list.
fn present_commits(dir: &Path, shas: &[String]) -> Option<Vec<String>> {
    if shas.is_empty() {
        return Some(Vec::new());
    }
    commit_lines(&rev_list_stdin(
        dir,
        &["--no-walk", "--ignore-missing"],
        shas,
    )?)
}

fn commit_lines(out: &[u8]) -> Option<Vec<String>> {
    let text = std::str::from_utf8(out).ok()?;
    let shas: Vec<String> = text.lines().map(str::trim).map(str::to_owned).collect();
    shas.iter()
        .all(|sha| sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some(shas)
}

/// Commits `land` would bring from canonical `head` onto a source `base` that canonical does
/// not hold (the source moved on by itself, as when the person pulls upstream work). It
/// excludes every ancestor of `base` that canonical holds, merges with several common
/// ancestors included, which it finds by walking the newest ancestors of `base` through each
/// window of `walks`, smallest first. The count is `git rev-list`'s own, which can be off where
/// commit dates run backwards. `None` (fail closed) when there is no common history or the last
/// window is not enough.
fn diverged_commit_count(
    source: &Path,
    canonical: &Path,
    base: &str,
    head: &str,
    walks: &[usize],
) -> Option<u64> {
    // The cache below counts on the last window being the largest.
    debug_assert!(walks.is_sorted());
    let last = *walks.last()?;
    // A `shared` and the commits of `base` that none of it reaches, the newest `last + 1` at
    // most. git goes through all of them whatever the limit, which makes this the long step,
    // so a window whose walk finds no more of canonical's commits takes the list made for the
    // one before instead of walking again; listed to `last + 1`, it is whole for every window
    // it is short enough for.
    let mut own_of: Option<(Vec<String>, Vec<String>)> = None;
    for &walk in walks {
        let max = format!("--max-count={walk}");
        let walked = commit_lines(&run_git(source, true, &["rev-list", &max, base])?)?;
        // Fewer than asked for: the walk reached every ancestor of `base`.
        let whole = walked.len() < walk;
        // The walked ancestors of `base` that canonical holds.
        let mut shared = present_commits(canonical, &walked)?;
        if shared.is_empty() {
            if whole {
                return None;
            }
            continue;
        }
        shared.sort_unstable();
        let not_shared: Vec<String> = shared.iter().map(|sha| format!("^{sha}")).collect();
        if !whole {
            // Every source-only commit must be outside canonical, or an ancestor of `base`
            // that canonical holds was left out of `shared` and would be counted again. The
            // walked ones that canonical holds are in `shared`, so only the others are asked;
            // past `walk` the list is too long to ask about.
            let own = match &own_of {
                Some((of, own)) if *of == shared => own,
                _ => {
                    let limit = format!("--max-count={}", last + 1);
                    let own = rev_list_stdin(source, &[&limit, base], &not_shared)?;
                    &own_of.insert((shared, commit_lines(&own)?)).1
                }
            };
            if own.len() > walk {
                continue;
            }
            let seen: HashSet<&str> = walked.iter().map(String::as_str).collect();
            let unwalked: Vec<String> = own
                .iter()
                .filter(|sha| !seen.contains(sha.as_str()))
                .cloned()
                .collect();
            if !present_commits(canonical, &unwalked)?.is_empty() {
                continue;
            }
        }
        let out = rev_list_stdin(canonical, &["--count", head], &not_shared)?;
        return String::from_utf8(out).ok()?.trim().parse().ok();
    }
    None
}

/// Land canonical `refs/heads/main` into the person's source repository according to
/// `DESIGN.md` §25.6.
///
/// # Errors
/// Returns [`LandingError`] if inputs are invalid, either repository is missing/unowned, the
/// source no longer passes the Screen 0 repository checks, `target` is not locally supported
/// (`LandingTarget::Pr`), or git cannot fetch/update refs. [`LandingError::NoAnswer`] when git
/// was asked about the source and gave no answer.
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
    // The person may have changed the folder since Screen 0: its git directory may now reach an
    // orch root through a symlink, where the fetch, update-ref and merge below would write, or it
    // may have turned into a partial clone, which fetches the objects it lacks through a program
    // its config names.
    folder::check_repository(&source, req.guard)?;
    if !is_work_tree(&source)? {
        return Err(LandingError::InvalidRepository(
            "source is not a git work tree",
        ));
    }
    validate_branch_name(&source, req.default_branch)?;

    // Fetch canonical `refs/heads/main` into FETCH_HEAD only; never share object stores.
    let canonical_arg = canonical.to_str().ok_or(LandingError::InvalidRepository(
        "canonical path is not UTF-8",
    ))?;
    let failed = "fetch from canonical failed";
    let fetch = ["fetch", "--no-tags", "--", canonical_arg, "refs/heads/main"];
    ask_git(&source, false, &fetch, None, failed)?.map_err(|_| LandingError::GitFailed(failed))?;
    let sha = ref_commit(&source, "FETCH_HEAD")?
        .ok_or(LandingError::GitFailed("missing fetched commit"))?;

    let branch = req.branch(&goal_id);
    match req.target {
        LandingTarget::Branch => land_branch(
            &source,
            &goal_id,
            &branch,
            &sha,
            req.last_landed_branch_sha,
            None,
        ),
        LandingTarget::Main => land_main(
            &source,
            &goal_id,
            &branch,
            req.default_branch,
            &sha,
            req.last_landed_branch_sha,
            req.guard,
        ),
        _ => Err(LandingError::UnsupportedTarget),
    }
}

fn land_branch(
    source: &Path,
    goal_id: &str,
    branch: &str,
    sha: &str,
    last_landed_sha: Option<&str>,
    fallback_from_main: Option<(FallbackReason, &str)>,
) -> Result<LandingOutcome, LandingError> {
    let ref_name = branch.to_owned();
    let full_ref = format!("refs/heads/{ref_name}");
    if is_symbolic_ref(source, &full_ref)? {
        return Err(LandingError::InvalidRepository(
            "target ref is a symbolic ref",
        ));
    }
    let existing = ref_commit(source, &full_ref)?;

    // Already at `sha`: an earlier landing moved it, but was not recorded.
    let last = if existing.as_deref() == Some(sha) {
        Some(sha)
    } else {
        last_landed_sha
    };
    if !may_move(source, &full_ref, existing.as_deref(), last)? {
        return Ok(LandingOutcome::BranchDiverged {
            ref_name,
            suggested_ref: next_available_branch(source, &format!("orch/{goal_id}")),
            fallback_from_main: fallback_from_main.map(|(r, _)| r),
        });
    }
    let commits = count_commits(source, existing.as_deref(), sha);
    let old_oid = existing.unwrap_or_else(|| ZERO_OID.to_owned());

    let failed = "branch update-ref failed";
    let update = ["update-ref", "--no-deref", "--", &full_ref, sha, &old_oid];
    ask_git(source, false, &update, None, failed)?.map_err(|_| LandingError::GitFailed(failed))?;
    if is_elsewhere(source, &full_ref, sha) {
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
    branch: &str,
    default_branch: &str,
    sha: &str,
    last_landed_branch_sha: Option<&str>,
    guard: &FolderGuard,
) -> Result<LandingOutcome, LandingError> {
    let full_ref = format!("refs/heads/{default_branch}");
    if is_symbolic_ref(source, &full_ref)? {
        return Err(LandingError::InvalidRepository(
            "target ref is a symbolic ref",
        ));
    }
    let checked_out_in = checked_out_worktrees_for(source, &full_ref)?;
    // If the default branch is checked out in another linked worktree, or a rebase of it is not
    // finished, do not move its ref out from under that; fall back to branch landing instead.
    if checked_out_in.iter().any(|p| p != source) || held_by_rebase(source, &full_ref)? {
        return land_branch(
            source,
            goal_id,
            branch,
            sha,
            last_landed_branch_sha,
            Some((FallbackReason::Held, default_branch)),
        );
    }
    let head_ref = symbolic_head(source)?;
    let checked_out = head_ref.as_deref() == Some(full_ref.as_str());
    let existing = ref_commit(source, &full_ref)?;

    if checked_out {
        if worktree_is_dirty(source, guard)? {
            return land_branch(
                source,
                goal_id,
                branch,
                sha,
                last_landed_branch_sha,
                Some((FallbackReason::DirtyWorktree, default_branch)),
            );
        }
        if let Some(current) = &existing
            && !holds(source, current, sha)?
        {
            return land_branch(
                source,
                goal_id,
                branch,
                sha,
                last_landed_branch_sha,
                Some((FallbackReason::NotFastForward, default_branch)),
            );
        }
        // Updating the work tree writes each changed file through the smudge or process filter
        // the source's config gives it, a program the folder names. Such a filter may be the
        // person's own, but the folder may come from someone else, so a source whose config
        // defines any filter driver, or whose drivers cannot be listed, keeps its work tree as
        // it is and gets a branch, as a dirty one does.
        if folder::defines_filter_driver(source) != Ok(false) {
            return land_branch(
                source,
                goal_id,
                branch,
                sha,
                last_landed_branch_sha,
                Some((FallbackReason::Filter, default_branch)),
            );
        }
        let commits = count_commits(source, existing.as_deref(), sha);
        let clear_merge_opts = format!("branch.{default_branch}.mergeOptions=");
        // `--no-verify-signatures`: the folder's `merge.verifySignatures` would check a signed
        // commit with the `gpg.program` its config names.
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
                "--no-verify-signatures",
                "--",
                sha,
            ],
        );
        // A signal can end git after it moved the branch, so only the branch itself says that it
        // did not. Without its answer nothing is written elsewhere.
        if merged.is_none() && ref_commit(source, &full_ref)?.as_deref() != Some(sha) {
            let reason = if existing
                .as_deref()
                .is_some_and(|cur| !is_ancestor(source, cur, sha))
            {
                FallbackReason::NotFastForward
            } else {
                FallbackReason::GitRefused
            };
            return land_branch(
                source,
                goal_id,
                branch,
                sha,
                last_landed_branch_sha,
                Some((reason, default_branch)),
            );
        }
        if is_elsewhere(source, &full_ref, sha) {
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
            if !holds(source, &current, sha)? {
                return land_branch(
                    source,
                    goal_id,
                    branch,
                    sha,
                    last_landed_branch_sha,
                    Some((FallbackReason::NotFastForward, default_branch)),
                );
            }
            let count = count_commits(source, Some(&current), sha);
            (current, count)
        }
    };

    let update = ["update-ref", "--no-deref", "--", &full_ref, sha, &old_oid];
    let failed = "default branch update-ref failed";
    if ask_git(source, false, &update, None, failed)?.is_err() {
        return land_branch(
            source,
            goal_id,
            branch,
            sha,
            last_landed_branch_sha,
            Some((FallbackReason::NotFastForward, default_branch)),
        );
    }
    if is_elsewhere(source, &full_ref, sha) {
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

/// Whether `full_ref` is not at `sha` although git just said that it moved it there. A look that
/// gets no answer does not take git's word back: the landing is done, and is written down.
fn is_elsewhere(source: &Path, full_ref: &str, sha: &str) -> bool {
    ref_commit(source, full_ref).is_ok_and(|at| at.as_deref() != Some(sha))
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
    let step = "the name of the branch cannot be checked";
    ask_git(
        source,
        true,
        &["check-ref-format", "--branch", branch],
        None,
        step,
    )?
    .map(|_| ())
    .map_err(|_| LandingError::InvalidDefaultBranch)
}

/// Return canonicalized paths of all worktrees (main or linked) that currently have `full_ref`
/// checked out. Fails closed if `git worktree list` cannot be read.
pub(super) fn checked_out_worktrees_for(
    dir: &Path,
    full_ref: &str,
) -> Result<Vec<PathBuf>, LandingError> {
    let failed = "worktree list failed";
    let out = ask_git(
        dir,
        true,
        &["worktree", "list", "--porcelain"],
        None,
        failed,
    )?
    .map_err(|_| LandingError::GitFailed(failed))?;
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

/// Whether an unfinished rebase in any work tree (main or linked) goes back to `full_ref` or
/// moves it at its end. `HEAD` is detached meanwhile, so [`checked_out_worktrees_for`] does not
/// see it, and `git rebase --abort` puts the branch back to its old commit whatever it holds by
/// then. Fails closed: a state file that cannot be read counts.
pub(super) fn held_by_rebase(dir: &Path, full_ref: &str) -> Result<bool, LandingError> {
    let step = "git directory lookup failed";
    let failed = LandingError::GitFailed(step);
    let args = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    let mut common = ask_git(dir, true, &args, None, step)?.map_err(|_| failed.clone())?;
    if common.pop() != Some(b'\n') {
        return Err(failed);
    }
    let common = PathBuf::from(OsString::from_vec(common));
    let mut git_dirs = Vec::new();
    match fs::read_dir(common.join("worktrees")) {
        Ok(linked) => {
            for entry in linked {
                git_dirs.push(entry.map_err(|_| failed.clone())?.path());
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(_) => return Err(failed),
    }
    git_dirs.push(common);
    Ok(git_dirs.iter().any(|git_dir| {
        REBASE_REFS
            .iter()
            .any(|file| may_name_ref(&git_dir.join(file), full_ref))
    }))
}

/// Where a rebase that stopped keeps, in the git directory of its work tree, the branch it goes
/// back to and, with `--update-refs`, the others it moves.
const REBASE_REFS: [&str; 3] = [
    "rebase-merge/head-name",
    "rebase-merge/update-refs",
    "rebase-apply/head-name",
];
/// Longest file of [`REBASE_REFS`] read.
const MAX_REBASE_REFS_BYTES: u64 = 64 * 1024;

/// Whether `file` has the line `full_ref`, or is there but cannot be read whole.
fn may_name_ref(file: &Path, full_ref: &str) -> bool {
    let mut text = Vec::new();
    // Non-blocking, so a FIFO in its place cannot hold the open.
    let opened = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(file);
    let read = opened.and_then(|f| {
        if !f.metadata()?.is_file() {
            return Err(ErrorKind::InvalidInput.into());
        }
        f.take(MAX_REBASE_REFS_BYTES + 1).read_to_end(&mut text)
    });
    match read {
        Ok(len) => {
            len as u64 > MAX_REBASE_REFS_BYTES
                || text
                    .split(|&b| b == b'\n')
                    .any(|line| line == full_ref.as_bytes())
        }
        Err(e) => !matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory),
    }
}

/// Whether `full_ref` is a symbolic ref. One that is not there is none.
///
/// # Errors
/// Nobody knows: git did not answer, or cannot read the ref.
pub(super) fn is_symbolic_ref(dir: &Path, full_ref: &str) -> Result<bool, LandingError> {
    let args = ["symbolic-ref", "--quiet", "--", full_ref];
    Ok(look_up(dir, &args, REF_LOOKUP)?.is_some())
}

/// `-c` options of every landing git, after [`crate::gitops::SAFE_CONFIG`]. A fetch into a
/// repository that borrows objects (`objects/info/alternates`) lists the lender's refs with the
/// `core.alternateRefsCommand` the folder's config names; an empty one names no program, so git
/// starts none and takes no refs from the lender.
const SOURCE_CONFIG: &[&str] = &["core.alternateRefsCommand="];

/// `git -C <dir> <args>` as every landing git runs, in the source or the canonical repository:
/// through [`Git::run`] with [`SOURCE_CONFIG`] and `-c` options that turn off every hook the
/// repository's config names ([`folder::hook_overrides`], listed again for each command), from
/// `/` and in its own session, its process group killed past [`SLOW_TIMEOUT`]. The runner's
/// [`crate::gitops::TRANSPORT_ENV`] keeps the fetch from canonical, a local path, on the `file`
/// transport whatever the folder's config says (its own `protocol.<scheme>.allow` beats
/// `protocol.allow=never`, and its `url.<base>.insteadOf` can turn the canonical path into an
/// `ext::` url), and keeps git from fetching an object it lacks from a promisor remote.
/// `read_only` adds `--no-optional-locks`, so a read never rewrites the index. Its stdout when
/// it exits 0; `None` when the hooks cannot be listed or turned off, or git cannot be found or
/// started, is older than gitops accepts, exits non-zero or runs past its deadline.
pub(super) fn run_git(dir: &Path, read_only: bool, args: &[&str]) -> Option<Vec<u8>> {
    run_git_with(dir, read_only, args, None, &[])
}

/// [`run_git`] with `input` on git's stdin and `env` over its environment.
pub(super) fn run_git_with(
    dir: &Path,
    read_only: bool,
    args: &[&str],
    input: Option<&[u8]>,
    env: &[(&str, &str)],
) -> Option<Vec<u8>> {
    ask_git_with(dir, read_only, args, input, env, "git failed")
        .ok()?
        .ok()
}

/// The step of a question about a ref.
const REF_LOOKUP: &str = "a ref cannot be looked up";

/// Git ended by itself, and what it was asked is still not known.
const fn no_answer(step: &'static str) -> LandingError {
    LandingError::NoAnswer {
        step,
        why: "git ended with an error",
    }
}

/// [`ask_git`] for a read-only question that git answers with exit code 1 for "no", `Ok(None)`:
/// `merge-base --is-ancestor`, and `rev-parse` and `symbolic-ref` with `--quiet`.
///
/// # Errors
/// As [`ask_git`], and for every other exit code (128 for a repository git cannot read, or for
/// a commit it lacks): that is no "no".
fn look_up(dir: &Path, args: &[&str], step: &'static str) -> Result<Option<Vec<u8>>, LandingError> {
    match ask_git(dir, true, args, None, step)? {
        Ok(out) => Ok(Some(out)),
        Err(1) => Ok(None),
        Err(_) => Err(no_answer(step)),
    }
}

/// [`run_git_input`] for a command whose exit code matters: its stdout after exit 0, else the
/// code. What each code means is the caller's to say, as git has no common one for "no".
///
/// # Errors
/// [`LandingError::NoAnswer`] about `step` when git did not run to its own end, and why the
/// hooks of the repository cannot be turned off.
fn ask_git(
    dir: &Path,
    read_only: bool,
    args: &[&str],
    input: Option<&[u8]>,
    step: &'static str,
) -> Result<Result<Vec<u8>, i32>, LandingError> {
    ask_git_with(dir, read_only, args, input, &[], step)
}

/// [`ask_git`] with `env` over git's environment.
fn ask_git_with(
    dir: &Path,
    read_only: bool,
    args: &[&str],
    input: Option<&[u8]>,
    env: &[(&str, &str)],
    step: &'static str,
) -> Result<Result<Vec<u8>, i32>, LandingError> {
    let unended = |unended: Unended| LandingError::NoAnswer {
        step,
        why: unended.why(),
    };
    #[cfg(test)]
    if let Some(code) = crate::phase0::git::testing::exit_of(args).map_err(unended)? {
        return Ok(Err(code));
    }
    let (git, argv, config) = landing_git(dir, read_only, args)?;
    let config: Vec<&str> = config.iter().map(String::as_str).collect();
    let run = Run {
        config: &config,
        input,
        env,
        ..Run::default()
    };
    match git.run(&argv, &run) {
        #[cfg(test)]
        Ok(_) if crate::phase0::git::testing::killed_after(args) => Ok(Err(-9)),
        Ok(res) => Ok(Ok(res.stdout)),
        Err(e) => Unended::of(&e).map_or(Ok(Err(e.returncode)), |why| Err(unended(why))),
    }
}

/// The runner, the arguments after the safety options and the `-c` options of [`run_git`].
fn landing_git(
    dir: &Path,
    read_only: bool,
    args: &[&str],
) -> Result<(Git, Vec<OsString>, Vec<String>), LandingError> {
    let no_git = LandingError::NoAnswer {
        step: "git cannot be run",
        why: Unended::NotStarted.why(),
    };
    let dir = std::path::absolute(dir).map_err(|_| no_git.clone())?;
    let config: Vec<String> = SOURCE_CONFIG
        .iter()
        .map(|kv| (*kv).to_owned())
        .chain(folder::hook_overrides(&dir)?)
        .collect();
    let opts = GitOptions {
        timeout: SLOW_TIMEOUT,
        ..GitOptions::default()
    };
    let git = Git::new(Path::new("/dev/null"), opts).map_err(|_| no_git)?;
    let mut argv = vec![OsString::from("-C"), dir.into_os_string()];
    if read_only {
        argv.push("--no-optional-locks".into());
    }
    argv.extend(args.iter().map(OsString::from));
    Ok((git, argv, config))
}

/// The git [`run_git`] runs, as a [`std::process::Command`] with the same arguments and
/// environment, so a test can take that environment apart.
#[cfg(test)]
fn run_git_command(dir: &Path, read_only: bool, args: &[&str]) -> std::process::Command {
    let (git, argv, config) = landing_git(dir, read_only, args).expect("landing git");
    let config: Vec<&str> = config.iter().map(String::as_str).collect();
    let argv = git.argv(&argv, None, None, &config);
    let mut cmd = std::process::Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .env_clear()
        .envs(git.env(None, &[]))
        .current_dir("/");
    cmd
}

/// Whether the repository `dir` is in has a work tree there.
///
/// # Errors
/// Nobody knows: git did not answer, or finds no repository it can read.
pub(super) fn is_work_tree(dir: &Path) -> Result<bool, LandingError> {
    let step = "the work tree cannot be looked up";
    let args = ["rev-parse", "--is-inside-work-tree"];
    // Git prints its "no" and exits 0, so no other exit code is an answer.
    let out = ask_git(dir, true, &args, None, step)?.map_err(|_| no_answer(step))?;
    Ok(String::from_utf8_lossy(&out).trim() == "true")
}

pub(super) fn rev_parse_commit(dir: &Path, rev: &str) -> Option<String> {
    ref_commit(dir, rev).ok()?
}

/// The commit that `rev` names, `None` when it names none.
///
/// # Errors
/// Nobody knows: git did not answer, or the ref is there and its commit cannot be read.
pub(super) fn ref_commit(dir: &Path, rev: &str) -> Result<Option<String>, LandingError> {
    let target = format!("{rev}^{{commit}}");
    let args = ["rev-parse", "--verify", "--quiet", &target];
    let out = look_up(dir, &args, REF_LOOKUP)?;
    // Git says 1 as well for a ref it cannot read, which `symbolic-ref` ends with 128, and for
    // one whose commit it lacks, which has a name without `^{commit}`.
    if out.is_none() && rev.starts_with("refs/") {
        let name = ["rev-parse", "--verify", "--quiet", rev];
        if !is_symbolic_ref(dir, rev)? && look_up(dir, &name, REF_LOOKUP)?.is_some() {
            return Err(LandingError::NoAnswer {
                step: REF_LOOKUP,
                why: "git cannot read its commit",
            });
        }
    }
    let sha = out.and_then(|out| Some(String::from_utf8(out).ok()?.trim().to_owned()));
    Ok(sha.filter(|sha| sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())))
}

pub(super) fn resolve_ref_commit(dir: &Path, full_ref: &str) -> Option<String> {
    rev_parse_commit(dir, full_ref)
}

/// The branch `HEAD` is on, `None` when it is detached.
///
/// # Errors
/// Nobody knows: git did not answer, or cannot read `HEAD`.
pub(super) fn symbolic_head(dir: &Path) -> Result<Option<String>, LandingError> {
    let args = ["symbolic-ref", "--quiet", "HEAD"];
    let out = look_up(dir, &args, "HEAD cannot be looked up")?;
    let head = out.and_then(|out| Some(String::from_utf8(out).ok()?.trim().to_owned()));
    Ok(head.filter(|head| !head.is_empty()))
}

/// Whether the work tree at `dir` has changes a merge into it could overwrite, by the Screen 0
/// count ([`folder::dirty_files`]), which runs none of the filters, fsmonitor or submodule
/// statuses the folder names. An unknown count is dirty, so landing leaves the work tree alone
/// and lands a branch. Never `Err`; the `Result` stays for its callers.
pub(super) fn worktree_is_dirty(dir: &Path, guard: &FolderGuard) -> Result<bool, LandingError> {
    Ok(folder::dirty_files(dir, guard).is_none_or(|n| n > 0))
}

pub(super) fn is_ancestor(dir: &Path, ancestor: &str, descendant: &str) -> bool {
    holds(dir, ancestor, descendant).unwrap_or(false)
}

/// Whether the commit `descendant` holds the commit `ancestor`, each a full object id. One that
/// the repository does not have is held by none that it has.
///
/// # Errors
/// Nobody knows: git did not answer, or cannot read the history.
pub(super) fn holds(dir: &Path, ancestor: &str, descendant: &str) -> Result<bool, LandingError> {
    holds_after(dir, ancestor, descendant, None)
}

/// [`holds`] for an `ancestor` that the commit `before` is known not to hold. Where git needs a
/// walk to say no, it leaves out the history of `before`, which may be long or damaged.
///
/// # Errors
/// As [`holds`].
pub(super) fn holds_after(
    dir: &Path,
    ancestor: &str,
    descendant: &str,
    before: Option<&str>,
) -> Result<bool, LandingError> {
    let step = "the history cannot be read";
    let args = ["merge-base", "--is-ancestor", ancestor, descendant];
    match ask_git(dir, true, &args, None, step)? {
        Ok(_) => return Ok(true),
        Err(1) => return Ok(false),
        Err(_) => {}
    }
    // Git ends with 128 for a commit it lacks too, and no lookup of that commit alone tells it
    // from one in a pack git cannot open. A walk through all of `descendant` that ends well and
    // does not meet it does.
    let without = before.map(|before| format!("^{before}"));
    let mut walked = Err(128);
    if let Some(without) = &without {
        walked = ask_git(dir, true, &["rev-list", descendant, without], None, step)?;
    }
    // The repository may lack `before` too.
    if walked.is_err() {
        walked = ask_git(dir, true, &["rev-list", descendant], None, step)?;
    }
    let walked = walked.map_err(|_| no_answer(step))?;
    let met = walked
        .split(|&b| b == b'\n')
        .any(|sha| sha == ancestor.as_bytes());
    if met { Err(no_answer(step)) } else { Ok(false) }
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
pub(super) mod tests {
    use super::lures::{Folder, Lure, git};
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    pub(in crate::manager) struct Repos {
        _tmp: tempfile::TempDir,
        pub source: PathBuf,
        pub canonical: PathBuf,
        hook_marker: PathBuf,
        /// Orch roots and a home elsewhere: an ordinary source passes it.
        pub guard: FolderGuard,
    }

    impl Repos {
        pub(in crate::manager) fn new(default_branch: &str) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let source = root.join("source");
            let canonical = root.join("canonical.git");
            let hook_marker = root.join("hook-ran");
            let home = root.join("home");
            fs::create_dir_all(&source).unwrap();
            fs::create_dir_all(&canonical).unwrap();
            fs::create_dir_all(&home).unwrap();
            let guard = FolderGuard::new(
                home.join(".local/state/agent-orchestrator"),
                home.join(".config/agent-orchestrator"),
                Some(home),
            );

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
                guard,
            }
        }

        /// Add a new commit on canonical `refs/heads/main` using a temporary scratch clone.
        pub(in crate::manager) fn add_canonical_commit(
            &self,
            file: &str,
            body: &str,
            msg: &str,
        ) -> String {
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
            branch: None,
            last_landed_branch_sha: None,
            guard: &repos.guard,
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
            branch: None,
            last_landed_branch_sha: Some(&sha1),
            guard: &repos.guard,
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
            branch: None,
            last_landed_branch_sha: Some(&sha2),
            guard: &repos.guard,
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
    fn a_file_the_person_ignores_everywhere_does_not_keep_a_landing_off_main() {
        let repos = Repos::new("main");
        let home = repos.guard.home.as_deref().unwrap();
        fs::write(
            home.join(".gitconfig"),
            "[core]\n\texcludesFile = ~/ignored\n",
        )
        .unwrap();
        fs::write(home.join("ignored"), ".DS_Store\n").unwrap();
        fs::write(repos.source.join(".DS_Store"), "mine\n").unwrap();
        let land_main = || {
            land(&LandingRequest {
                goal_id: "G3",
                canonical_repo: &repos.canonical,
                source_repo: &repos.source,
                default_branch: "main",
                target: LandingTarget::Main,
                branch: None,
                last_landed_branch_sha: None,
                guard: &repos.guard,
            })
            .unwrap()
        };
        let sha = repos.add_canonical_commit("app.txt", "v2\n", "ship");
        assert!(matches!(land_main(), LandingOutcome::Landed { .. }));
        assert_eq!(git(&repos.source, &["rev-parse", "main"]), sha);

        // A landing never writes over it.
        repos.add_canonical_commit(".DS_Store", "theirs\n", "ship");
        let out = land_main();
        assert!(matches!(out, LandingOutcome::FellBackToBranch { .. }));
        assert_eq!(
            fs::read_to_string(repos.source.join(".DS_Store")).unwrap(),
            "mine\n"
        );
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
            branch: None,
            last_landed_branch_sha: None,
            guard: &repos.guard,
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
            branch: None,
            last_landed_branch_sha: None,
            guard: &repos.guard,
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
            branch: None,
            last_landed_branch_sha: None,
            guard: &repos2.guard,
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
            branch: None,
            last_landed_branch_sha: None,
            guard: &repos.guard,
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
            symbolic_head(&repos.source).unwrap().as_deref(),
            Some("refs/heads/feature/wip")
        );
        assert_eq!(
            fs::read_to_string(repos.source.join("wip.txt")).unwrap(),
            "dirty\n"
        );
    }

    /// The branch moved, but orch stopped before it recorded the landing.
    #[test]
    fn a_landing_that_was_not_recorded_can_be_done_again() {
        let repos = Repos::new("main");
        let sha = repos.add_canonical_commit("app.txt", "v2\n", "card 1");
        let request = LandingRequest {
            goal_id: "G6",
            canonical_repo: &repos.canonical,
            source_repo: &repos.source,
            default_branch: "main",
            target: LandingTarget::Branch,
            branch: None,
            last_landed_branch_sha: None,
            guard: &repos.guard,
        };
        assert!(matches!(
            land(&request).unwrap(),
            LandingOutcome::Landed { .. }
        ));
        assert_eq!(
            land(&request).unwrap(),
            LandingOutcome::Landed {
                ref_name: "orch/G6".into(),
                sha,
                commits: 0,
            }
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
            branch: None,
            last_landed_branch_sha: None,
            guard: &repos.guard,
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
            branch: None,
            last_landed_branch_sha: Some(&sha1),
            guard: &repos.guard,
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
            branch: None,
            last_landed_branch_sha: None,
            guard: &repos2.guard,
        })
        .unwrap();
        assert_eq!(
            out,
            LandingOutcome::FellBackToBranch {
                reason: FallbackReason::Held,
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

    /// Start a rebase of the branch checked out in `dir` that stops at once, with a clean tree.
    fn stop_in_a_rebase(dir: &Path) {
        git(
            dir,
            &["-c", "sequence.editor=echo break >", "rebase", "-i", "HEAD"],
        );
        assert_eq!(symbolic_head(dir), Ok(None), "HEAD is detached meanwhile");
    }

    /// `git rebase --abort` puts the branch back to its old commit, whatever it holds by then.
    #[test]
    fn a_branch_in_the_middle_of_a_rebase_is_not_moved() {
        let repos = Repos::new("main");
        let source = &repos.source;
        let tip = |branch: &str| resolve_ref_commit(source, &format!("refs/heads/{branch}"));
        let land_on = |target, last: Option<&str>| {
            land(&LandingRequest {
                goal_id: "G3",
                canonical_repo: &repos.canonical,
                source_repo: source,
                default_branch: "main",
                target,
                branch: None,
                last_landed_branch_sha: last,
                guard: &repos.guard,
            })
            .unwrap()
        };
        let base = tip("main").unwrap();
        let sha1 = repos.add_canonical_commit("app.txt", "v2\n", "card 1");

        // The default branch: the goal goes to its own branch.
        stop_in_a_rebase(source);
        let out = land_on(LandingTarget::Main, None);
        assert!(
            matches!(&out, LandingOutcome::FellBackToBranch { ref_name, .. } if ref_name == "orch/G3"),
            "{out:?}"
        );
        assert_eq!(tip("main"), Some(base));
        assert_eq!(tip("orch/G3"), Some(sha1.clone()));
        git(source, &["rebase", "--abort"]);

        // The goal's branch, in a linked work tree: nothing takes its place.
        let linked = repos._tmp.path().join("linked");
        git(
            source,
            &["worktree", "add", "-q", linked.to_str().unwrap(), "orch/G3"],
        );
        stop_in_a_rebase(&linked);
        repos.add_canonical_commit("app.txt", "v3\n", "card 2");
        let out = land_on(LandingTarget::Branch, Some(&sha1));
        assert!(
            matches!(out, LandingOutcome::BranchDiverged { .. }),
            "{out:?}"
        );
        assert_eq!(tip("orch/G3"), Some(sha1.clone()));

        // Once the rebase is over and the branch let go, the same landing works.
        git(&linked, &["rebase", "--abort"]);
        git(&linked, &["checkout", "-q", "--detach"]);
        let out = land_on(LandingTarget::Branch, Some(&sha1));
        assert!(matches!(out, LandingOutcome::Landed { .. }), "{out:?}");
    }

    /// A folder that came from somebody else can hold a FIFO there, and no writer ever comes.
    #[test]
    fn a_fifo_in_place_of_a_rebase_file_holds_the_branch_and_not_the_manager() {
        let repos = Repos::new("main");
        let state = repos.source.join(".git/rebase-merge");
        fs::create_dir(&state).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(state.join("head-name"))
            .status()
            .unwrap();
        assert!(made.success());
        let (tx, rx) = std::sync::mpsc::channel();
        let source = repos.source.clone();
        std::thread::spawn(move || tx.send(held_by_rebase(&source, "refs/heads/main")));
        let held = rx.recv_timeout(std::time::Duration::from_secs(20));
        assert!(matches!(held, Ok(Ok(true))), "{held:?}");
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
        assert!(!worktree_is_dirty(&repos.source, &repos.guard).unwrap());

        let out = land(&LandingRequest {
            goal_id: "G8",
            canonical_repo: &repos.canonical,
            source_repo: &repos.source,
            default_branch: "main",
            target: LandingTarget::Main,
            branch: None,
            last_landed_branch_sha: None,
            guard: &repos.guard,
        })
        .unwrap();
        assert_eq!(
            out,
            LandingOutcome::FellBackToBranch {
                reason: FallbackReason::GitRefused,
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
        assert!(!worktree_is_dirty(&repos.source, &repos.guard).unwrap());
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
            branch: None,
            last_landed_branch_sha: None,
            guard: &repos.guard,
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
        assert!(!worktree_is_dirty(&repos.source, &repos.guard).unwrap());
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
            branch: None,
            last_landed_branch_sha: Some(&base),
            guard: &repos.guard,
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
        assert_eq!(
            is_symbolic_ref(&repos.source, "refs/heads/orch/G10"),
            Ok(true)
        );
        assert!(!worktree_is_dirty(&repos.source, &repos.guard).unwrap());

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
            branch: None,
            last_landed_branch_sha: None,
            guard: &repos.guard,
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
        assert_eq!(
            is_symbolic_ref(&repos.source, "refs/heads/main-alias"),
            Ok(true)
        );
        assert!(!worktree_is_dirty(&repos.source, &repos.guard).unwrap());
    }

    #[test]
    fn a_landing_that_git_did_not_answer_says_so_and_moves_nothing() {
        use crate::phase0::git::testing::{leave_one_unanswered, leave_unanswered};
        let repos = Repos::new("main");
        let sha = repos.add_canonical_commit("app.txt", "v2\n", "card 1");
        let refs = git(&repos.source, &["for-each-ref"]);
        let to = |target| {
            land(&LandingRequest {
                goal_id: "G3",
                canonical_repo: &repos.canonical,
                source_repo: &repos.source,
                default_branch: "main",
                target,
                branch: None,
                last_landed_branch_sha: None,
                guard: &repos.guard,
            })
        };
        for (words, step) in [
            (
                "--is-shallow",
                "git cannot say whether it is a shallow clone",
            ),
            (
                "check-ref-format",
                "the name of the branch cannot be checked",
            ),
            ("fetch", "fetch from canonical failed"),
            ("FETCH_HEAD^{commit}", "a ref cannot be looked up"),
            ("symbolic-ref --quiet HEAD", "HEAD cannot be looked up"),
            ("refs/heads/main^{commit}", "a ref cannot be looked up"),
            ("worktree list", "worktree list failed"),
            ("merge-base --is-ancestor", "the history cannot be read"),
        ] {
            leave_unanswered(Some(words));
            let error = to(LandingTarget::Main).unwrap_err();
            leave_unanswered(None);
            let why = "git ran past its time";
            assert_eq!(error, LandingError::NoAnswer { step, why }, "{words}");
            let said = ("no_answer", Some(format!("{step}: {why}")));
            assert_eq!(error.reason(), said);
            assert_eq!(git(&repos.source, &["for-each-ref"]), refs, "{words}");
        }
        leave_unanswered(Some("update-ref"));
        let error = to(LandingTarget::Branch).unwrap_err();
        leave_unanswered(None);
        assert_eq!(error.reason().0, "no_answer");

        // Git has moved each of them, and only the look at it after that got no answer.
        for (target, look) in [
            (LandingTarget::Branch, "refs/heads/orch/G3^{commit}"),
            (LandingTarget::Main, "refs/heads/main^{commit}"),
        ] {
            leave_one_unanswered(look, 1);
            let landed = to(target);
            leave_unanswered(None);
            assert!(
                matches!(&landed, Ok(LandingOutcome::Landed { sha: at, .. }) if *at == sha),
                "{landed:?}"
            );
        }
        assert_eq!(git(&repos.source, &["rev-parse", "main"]), sha);
        assert_eq!(git(&repos.source, &["rev-parse", "orch/G3"]), sha);
    }

    /// An exit code that is no answer to the question moves nothing either.
    #[test]
    fn a_landing_that_git_ended_with_an_error_says_so_and_moves_nothing() {
        use crate::phase0::git::testing::{end_one_with, end_with, leave_unanswered};
        let repos = Repos::new("main");
        let sha = repos.add_canonical_commit("app.txt", "v2\n", "card 1");
        let refs = git(&repos.source, &["for-each-ref"]);
        let to = |target| {
            land(&LandingRequest {
                goal_id: "G3",
                canonical_repo: &repos.canonical,
                source_repo: &repos.source,
                default_branch: "main",
                target,
                branch: None,
                last_landed_branch_sha: None,
                guard: &repos.guard,
            })
        };
        for (words, step) in [
            ("FETCH_HEAD^{commit}", "a ref cannot be looked up"),
            ("symbolic-ref --quiet HEAD", "HEAD cannot be looked up"),
            (
                "symbolic-ref --quiet -- refs/heads/main",
                "a ref cannot be looked up",
            ),
            ("refs/heads/main^{commit}", "a ref cannot be looked up"),
            ("merge-base --is-ancestor", "the history cannot be read"),
        ] {
            end_with(words, 128);
            let ended = to(LandingTarget::Main);
            leave_unanswered(None);
            let why = "git ended with an error";
            let unknown = Err(LandingError::NoAnswer { step, why });
            assert_eq!(ended, unknown, "{words}");
            assert_eq!(git(&repos.source, &["for-each-ref"]), refs, "{words}");
        }

        // Git has moved it, and only the look at it after that failed.
        end_one_with("refs/heads/main^{commit}", 1, 128);
        let landed = to(LandingTarget::Main);
        leave_unanswered(None);
        assert!(
            matches!(&landed, Ok(LandingOutcome::Landed { sha: at, .. }) if *at == sha),
            "{landed:?}"
        );
    }

    #[test]
    fn a_landing_whose_git_was_killed_after_it_moved_main_lands_nowhere_else() {
        use crate::phase0::git::testing::{kill_after, leave_unanswered};
        let repos = Repos::new("main");
        let sha = repos.add_canonical_commit("app.txt", "v2\n", "card 1");
        kill_after("merge --ff-only");
        let landed = land(&LandingRequest {
            goal_id: "G3",
            canonical_repo: &repos.canonical,
            source_repo: &repos.source,
            default_branch: "main",
            target: LandingTarget::Main,
            branch: None,
            last_landed_branch_sha: None,
            guard: &repos.guard,
        });
        leave_unanswered(None);
        assert!(
            matches!(&landed, Ok(LandingOutcome::Landed { ref_name, sha: at, .. })
                if ref_name == "main" && *at == sha),
            "{landed:?}"
        );
        let refs = git(&repos.source, &["for-each-ref", "refs/heads/orch"]);
        assert_eq!(refs, "");
    }

    /// The exit codes of the real git: only the one that means "no" is taken for it.
    #[test]
    fn a_question_git_could_not_answer_is_no_no() {
        let repos = Repos::new("main");
        let dir = &repos.source;
        let first = git(dir, &["rev-parse", "HEAD"]);
        git(dir, &["commit", "-q", "--allow-empty", "-m", "second"]);
        let second = git(dir, &["rev-parse", "HEAD"]);
        git(dir, &["branch", "topic", &first]);
        let absent = "1".repeat(40);
        let unknown = |step| {
            let why = "git ended with an error";
            LandingError::NoAnswer { step, why }
        };
        let history = unknown("the history cannot be read");
        let a_ref = unknown("a ref cannot be looked up");

        assert_eq!(holds(dir, &first, &second), Ok(true));
        assert_eq!(holds(dir, &second, &first), Ok(false));
        // Git ends with 128 for a commit it lacks, which no commit it has can hold.
        assert_eq!(holds(dir, &absent, &second), Ok(false));
        assert_eq!(holds(dir, &first, &absent), Err(history.clone()));

        assert_eq!(ref_commit(dir, "refs/heads/topic"), Ok(Some(first.clone())));
        assert_eq!(ref_commit(dir, "refs/heads/gone"), Ok(None));
        assert_eq!(symbolic_head(dir), Ok(Some("refs/heads/main".to_owned())));
        assert_eq!(is_symbolic_ref(dir, "refs/heads/topic"), Ok(false));
        // For each of these git ends the lookup of the commit with 1, as for a ref that is gone.
        let topic = dir.join(".git/refs/heads/topic");
        for broken in [absent.as_str(), "no commit"] {
            fs::write(&topic, format!("{broken}\n")).unwrap();
            let found = ref_commit(dir, "refs/heads/topic");
            assert!(
                matches!(found, Err(LandingError::NoAnswer { .. })),
                "{broken}: {found:?}"
            );
        }
        fs::remove_file(&topic).unwrap();

        // A history with a hole says neither yes nor no.
        let object = Path::new("objects").join(&first[..2]).join(&first[2..]);
        let object = dir.join(".git").join(object);
        let moved = dir.join("away");
        fs::rename(&object, &moved).unwrap();
        assert_eq!(holds(dir, &absent, &second), Err(history.clone()));
        assert_eq!(holds(dir, &first, &second), Err(history.clone()));
        fs::rename(&moved, &object).unwrap();
        assert_eq!(holds(dir, &first, &second), Ok(true));

        // Nor does a repository whose refs git cannot read say that it has none.
        fs::write(dir.join(".git/packed-refs"), "junk\n").unwrap();
        assert_eq!(ref_commit(dir, "refs/heads/gone"), Err(a_ref.clone()));
        assert_eq!(is_symbolic_ref(dir, "refs/heads/gone"), Err(a_ref));
        fs::write(dir.join(".git/HEAD"), "junk\n").unwrap();
        let head = unknown("HEAD cannot be looked up");
        assert_eq!(symbolic_head(dir), Err(head));
        assert_eq!(holds(dir, &second, &first), Err(history));
        let work_tree = unknown("the work tree cannot be looked up");
        assert_eq!(is_work_tree(dir), Err(work_tree));
    }

    #[test]
    fn a_landing_on_a_main_not_checked_out_needs_no_answer_after_git_moved_it() {
        use crate::phase0::git::testing::{leave_one_unanswered, leave_unanswered};
        let repos = Repos::new("main");
        let sha = repos.add_canonical_commit("app.txt", "v2\n", "card 1");
        git(&repos.source, &["switch", "-q", "-c", "theirs"]);
        let request = LandingRequest {
            goal_id: "G3",
            canonical_repo: &repos.canonical,
            source_repo: &repos.source,
            default_branch: "main",
            target: LandingTarget::Main,
            branch: None,
            last_landed_branch_sha: None,
            guard: &repos.guard,
        };
        // Without an answer it is no other branch that gets the landing.
        for words in ["merge-base --is-ancestor", "update-ref"] {
            leave_unanswered(Some(words));
            let error = land(&request).unwrap_err();
            leave_unanswered(None);
            assert_eq!(error.reason().0, "no_answer", "{words}");
            assert_eq!(resolve_ref_commit(&repos.source, "orch/G3"), None);
        }
        leave_one_unanswered("refs/heads/main^{commit}", 1);
        let landed = land(&request);
        leave_unanswered(None);
        assert!(
            matches!(&landed, Ok(LandingOutcome::Landed { ref_name, .. }) if ref_name == "main"),
            "{landed:?}"
        );
        assert_eq!(git(&repos.source, &["rev-parse", "main"]), sha);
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
                    // The count fails on the missing HEAD commit: unknown, so dirty.
                    assert_eq!(
                        worktree_is_dirty(&l.repo, &FolderGuard::default()),
                        Ok(true),
                        "{lure:?}"
                    );
                },
                || run_git_command(&l.repo, true, &read),
            );
        }
    }

    /// How a landing of a lured folder ended.
    #[derive(Debug, PartialEq, Eq)]
    enum Ends {
        Landed(String),
        FellBack(String),
        Refused(&'static str),
        FetchFailed,
        Other(String),
    }

    fn land_lured(folder: &Folder, target: LandingTarget) -> Ends {
        let out = land(&LandingRequest {
            goal_id: "G1",
            canonical_repo: &folder.canonical,
            source_repo: &folder.source,
            default_branch: "main",
            target,
            branch: None,
            last_landed_branch_sha: None,
            guard: &folder.guard,
        });
        match out {
            Ok(LandingOutcome::Landed { ref_name, .. }) => Ends::Landed(ref_name),
            Ok(LandingOutcome::FellBackToBranch {
                reason: FallbackReason::DirtyWorktree | FallbackReason::Filter,
                ref_name,
                ..
            }) => Ends::FellBack(ref_name),
            Err(LandingError::InvalidRepository(why)) => Ends::Refused(why),
            Err(LandingError::GitFailed("fetch from canonical failed")) => Ends::FetchFailed,
            other => Ends::Other(format!("{other:?}")),
        }
    }

    /// For a lured folder: whether its stale work tree counts as dirty, and how a branch and a
    /// main landing end.
    fn expected(lure: Lure) -> (bool, Ends, Ends) {
        let branch = || Ends::Landed("orch/G1".to_owned());
        let refused = || Ends::Refused(lure.refused_for().unwrap());
        match lure {
            Lure::Fsmonitor | Lure::Submodule | Lure::AlternateRefs | Lure::SignedTip => {
                (false, branch(), Ends::Landed("main".to_owned()))
            }
            // Only the filter could tell whether `a.txt` changed, and the merge would run it.
            Lure::Clean | Lure::Process | Lure::Smudge | Lure::Include => {
                (true, branch(), Ends::FellBack("orch/G1".to_owned()))
            }
            Lure::HookReferenceTransaction
            | Lure::HookPostMerge
            | Lure::HookPostCheckout
            | Lure::HookPostIndexChange
            | Lure::HookInclude => (false, branch(), Ends::Landed("main".to_owned())),
            // Its hooks cannot be turned off, so no git runs in it: the count is unknown.
            Lure::LfsSymlink | Lure::PartialClone | Lure::HookBadName | Lure::HookFlood => {
                (true, refused(), refused())
            }
            Lure::FetchHeadSymlink | Lure::FetchHeadHardlink | Lure::ReflogHardlink => {
                (false, refused(), refused())
            }
            Lure::ExtTransport => (false, Ends::FetchFailed, Ends::FetchFailed),
        }
    }

    #[test]
    fn lured_dirty_check_runs_nothing_and_takes_an_unknown_count_for_dirty() {
        let mut wrong = Vec::new();
        for lure in lures::ALL {
            let folder = Folder::new(lure);
            folder.stale();
            let dirty = worktree_is_dirty(&folder.source, &folder.guard);
            wrong.extend(folder.trespasses("dirty check"));
            if dirty != Ok(expected(lure).0) {
                wrong.push(format!("{lure:?} dirty check: {dirty:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn lured_branch_landing_runs_nothing_and_writes_into_no_orch_root() {
        let mut wrong = Vec::new();
        for lure in lures::ALL {
            let folder = Folder::new(lure);
            let ends = land_lured(&folder, LandingTarget::Branch);
            wrong.extend(folder.trespasses("branch landing"));
            if ends != expected(lure).1 {
                wrong.push(format!("{lure:?} branch landing: {ends:?}"));
            } else if let Ends::Landed(branch) = ends {
                let canonical_main = lures::rev(&folder.canonical, "refs/heads/main");
                let landed = lures::rev(&folder.source, &format!("refs/heads/{branch}"));
                if landed != canonical_main {
                    wrong.push(format!("{lure:?} branch landing: {branch} at {landed:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn lured_main_landing_runs_nothing_and_writes_into_no_orch_root() {
        let mut wrong = Vec::new();
        for lure in lures::ALL {
            let folder = Folder::new(lure);
            let before = lures::rev(&folder.source, "refs/heads/main");
            let ends = land_lured(&folder, LandingTarget::Main);
            wrong.extend(folder.trespasses("main landing"));
            if ends != expected(lure).2 {
                wrong.push(format!("{lure:?} main landing: {ends:?}"));
                continue;
            }
            let main = lures::rev(&folder.source, "refs/heads/main");
            let a = fs::read_to_string(folder.source.join("a.txt")).ok();
            let want = if ends != Ends::Landed("main".to_owned()) {
                // The checked-out branch and its work tree stay as they were.
                (before, "a\n")
            } else if lure == Lure::Submodule {
                (lures::rev(&folder.canonical, "refs/heads/main"), "a\n")
            } else {
                (lures::rev(&folder.canonical, "refs/heads/main"), "a2\n")
            };
            if (&main, a.as_deref()) != (&want.0, Some(want.1)) {
                wrong.push(format!("{lure:?} main landing: main {main:?}, a.txt {a:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn lured_partial_clone_git_fetches_no_missing_object() {
        // Landing refuses a partial clone first; its git would not fetch either.
        let folder = Folder::new(Lure::PartialClone);
        assert_eq!(run_git(&folder.source, true, &["ls-tree", "HEAD"]), None);
        assert_eq!(folder.trespasses("ls-tree"), Vec::<String>::new());
    }

    #[test]
    fn preview_commit_count_tracks_branch_default_and_reland_without_mutating_source() {
        let repos = Repos::new("trunk");
        let sha1 = repos.add_canonical_commit("a.txt", "1\n", "first");
        let _sha2 = repos.add_canonical_commit("b.txt", "2\n", "second");

        // Before landing, both Branch and Main targets report 2 commits ahead of `trunk`.
        let branch_req = LandingRequest {
            goal_id: "G3",
            canonical_repo: &repos.canonical,
            source_repo: &repos.source,
            default_branch: "trunk",
            target: LandingTarget::Branch,
            branch: None,
            last_landed_branch_sha: None,
            guard: &repos.guard,
        };
        assert_eq!(preview_commit_count(&branch_req), Some(2));
        let main_req = LandingRequest {
            target: LandingTarget::Main,
            ..branch_req
        };
        assert_eq!(preview_commit_count(&main_req), Some(2));
        // Preview never creates refs or runs hooks in the source repository.
        assert!(resolve_ref_commit(&repos.source, "refs/heads/orch/G3").is_none());
        assert!(!repos.hook_marker.exists());

        // Land onto `orch/G3`, then add 1 more commit in canonical: incremental preview reports 1.
        let landed = land(&branch_req).unwrap();
        let landed_sha = match landed {
            LandingOutcome::Landed { sha, .. } => sha,
            other => panic!("expected Landed, got {other:?}"),
        };
        assert_ne!(landed_sha, sha1);
        let _sha3 = repos.add_canonical_commit("c.txt", "3\n", "third");
        let reland_req = LandingRequest {
            branch: None,
            last_landed_branch_sha: Some(&landed_sha),
            ..branch_req
        };
        assert_eq!(preview_commit_count(&reland_req), Some(1));
        assert_eq!(preview_commit_count(&main_req), Some(3));

        // Add a local commit ONLY on source `trunk` (not in canonical): preview must still find
        // the exact common ancestor and report 3 commits for a fresh goal branch and for `trunk`.
        git(
            &repos.source,
            &["commit", "-q", "--allow-empty", "-m", "local trunk work"],
        );
        let diverged_branch_req = LandingRequest {
            goal_id: "G4",
            ..branch_req
        };
        assert_eq!(preview_commit_count(&diverged_branch_req), Some(3));
        assert_eq!(preview_commit_count(&main_req), Some(3));

        // Completely unrelated orphan history on source `trunk` has no common ancestor: fail closed.
        git(&repos.source, &["checkout", "-q", "--orphan", "orphan-tmp"]);
        git(
            &repos.source,
            &["commit", "-q", "--allow-empty", "-m", "unrelated root"],
        );
        git(&repos.source, &["branch", "-M", "trunk"]);
        assert_eq!(preview_commit_count(&diverged_branch_req), None);
        assert_eq!(preview_commit_count(&main_req), None);
    }

    #[test]
    fn preview_commit_count_excludes_every_common_ancestor_of_a_source_merge() {
        // A, then L and R on top of it. Canonical main is M1 = merge(L, R) plus T; the source
        // `trunk` merged the same two by itself (M2 = merge(R, L)), which canonical lacks.
        let repos = Repos::new("trunk");
        let src = &repos.source;
        // Fixture setup only: the source's hostile hooks would refuse these merges.
        let g = |args: &[&str]| {
            let mut argv = vec!["-c", "core.hooksPath=/dev/null"];
            argv.extend_from_slice(args);
            git(src, &argv)
        };
        for (branch, file) in [("l", "l.txt"), ("r", "r.txt")] {
            g(&["checkout", "-q", "-b", branch, "trunk"]);
            fs::write(src.join(file), "x\n").unwrap();
            g(&["add", file]);
            g(&["commit", "-q", "-m", branch]);
        }
        g(&["checkout", "-q", "-b", "m1", "l"]);
        g(&["merge", "-q", "--no-ff", "-m", "m1", "r"]);
        fs::write(src.join("t.txt"), "t\n").unwrap();
        g(&["add", "t.txt"]);
        g(&["commit", "-q", "-m", "t"]);
        let t = g(&["rev-parse", "HEAD"]);
        git(
            &repos.canonical,
            &[
                "fetch",
                "-q",
                "--no-tags",
                src.to_str().unwrap(),
                &format!("+{t}:refs/heads/main"),
            ],
        );
        g(&["checkout", "-q", "-B", "trunk", "r"]);
        g(&["merge", "-q", "--no-ff", "-m", "m2", "l"]);
        g(&["branch", "-q", "-D", "l", "r", "m1"]);
        let m2 = git(src, &["rev-parse", "trunk"]);
        assert!(rev_parse_commit(&repos.canonical, &m2).is_none());
        // `git rev-list --count trunk..main` on a repository holding both histories: M1, T.
        let main_req = LandingRequest {
            goal_id: "G5",
            canonical_repo: &repos.canonical,
            source_repo: &repos.source,
            default_branch: "trunk",
            target: LandingTarget::Main,
            branch: None,
            last_landed_branch_sha: None,
            guard: &repos.guard,
        };
        assert_eq!(preview_commit_count(&main_req), Some(2));
        let branch_req = LandingRequest {
            target: LandingTarget::Branch,
            ..main_req
        };
        assert_eq!(preview_commit_count(&branch_req), Some(2));
    }

    /// `git fast-import` of `stream` in `dir`, as a test makes many commits at once.
    fn fast_import(dir: &Path, stream: &str) {
        let git = Git::new(Path::new("/dev/null"), GitOptions::default()).unwrap();
        let run = Run {
            input: Some(stream.as_bytes()),
            ..Run::default()
        };
        git.run(
            &["-C", dir.to_str().unwrap(), "fast-import", "--quiet"],
            &run,
        )
        .unwrap_or_else(|e| panic!("{e}"));
    }

    /// A `git fast-import` commit on `branch` at Unix time `date` that changes no file. Its
    /// parent is `from`, else the branch's last commit in the same stream, else none; `merge`
    /// adds a second parent.
    fn stream_commit(branch: &str, date: u64, from: Option<&str>, merge: Option<&str>) -> String {
        let msg = format!("{branch} {date}\n");
        let mut commit = format!(
            "commit {branch}\ncommitter Up <up@example.com> {date} +0000\ndata {}\n{msg}",
            msg.len()
        );
        for (cmd, parent) in [("from", from), ("merge", merge)] {
            if let Some(parent) = parent {
                commit.push_str(&format!("{cmd} {parent}\n"));
            }
        }
        commit.push('\n');
        commit
    }

    /// `n` commits on `branch` at `date + 1`, `date + 2`, ..., the first on top of `from`.
    fn stream_commits(branch: &str, from: Option<&str>, n: u64, date: u64) -> String {
        (1..=n)
            .map(|i| stream_commit(branch, date + i, from.filter(|_| i == 1), None))
            .collect()
    }

    #[test]
    fn preview_commit_count_counts_past_many_source_only_commits() {
        // A source with a long history that canonical took, then two canonical commits; then
        // the person pulls upstream work into `trunk`, which canonical never fetches.
        let repos = Repos::new("trunk");
        let src = &repos.source;
        let b = git(src, &["rev-parse", "refs/heads/trunk"]);
        fast_import(
            src,
            &stream_commits("refs/heads/trunk", Some(&b), 5_000, 1_900_000_000),
        );
        git(
            &repos.canonical,
            &[
                "fetch",
                "-q",
                "--no-tags",
                src.to_str().unwrap(),
                "+refs/heads/trunk:refs/heads/main",
            ],
        );
        repos.add_canonical_commit("a.txt", "1\n", "first");
        repos.add_canonical_commit("b.txt", "2\n", "second");
        let branch_req = LandingRequest {
            goal_id: "G3",
            canonical_repo: &repos.canonical,
            source_repo: src,
            default_branch: "trunk",
            target: LandingTarget::Branch,
            branch: None,
            last_landed_branch_sha: None,
            guard: &repos.guard,
        };
        let main_req = LandingRequest {
            target: LandingTarget::Main,
            ..branch_req
        };
        // 600 source-only commits are past a 512-commit walk, 4 600 past a 4 096 one.
        for (n, date) in [(600, 2_000_000_000), (4_000, 2_100_000_000)] {
            let tip = git(src, &["rev-parse", "refs/heads/trunk"]);
            fast_import(
                src,
                &stream_commits("refs/heads/trunk", Some(&tip), n, date),
            );
            assert_eq!(preview_commit_count(&branch_req), Some(2), "{n} more");
            assert_eq!(preview_commit_count(&main_req), Some(2), "{n} more");
        }
        assert!(resolve_ref_commit(src, "refs/heads/orch/G3").is_none());
        assert!(!repos.hook_marker.exists());
    }

    #[test]
    fn preview_commit_count_reaches_a_shared_ancestor_older_than_the_first_walk() {
        // B, then Old and a line of `news` commits ending in New on top of it; canonical main
        // is M1 = merge(New, Old) plus T. The source `trunk` is M2 = merge(New, U), where `ups`
        // source-only commits ending in U sit on Old, dated between Old and New's line: the
        // newest 512 ancestors of M2 hold New, not Old, and every ancestor of Old is also one
        // of New. With one New the source-only part alone is past 512 commits; with 600 it is
        // not, but Old lies beyond the walk.
        for (news, ups) in [(1, 600), (600, 100)] {
            let repos = Repos::new("trunk");
            let src = &repos.source;
            let b = git(src, &["rev-parse", "refs/heads/trunk"]);
            fast_import(
                src,
                &[
                    stream_commit("refs/heads/old", 2_000_000_000, Some(&b), None),
                    stream_commits("refs/heads/new", Some(&b), news, 2_200_000_000),
                ]
                .concat(),
            );
            let old = git(src, &["rev-parse", "refs/heads/old"]);
            let new = git(src, &["rev-parse", "refs/heads/new"]);
            fast_import(
                src,
                &[
                    stream_commit("refs/heads/m1", 2_300_000_000, Some(&new), Some(&old)),
                    stream_commit("refs/heads/m1", 2_300_000_001, None, None),
                    stream_commits("refs/heads/up", Some(&old), ups, 2_100_000_000),
                ]
                .concat(),
            );
            let t = git(src, &["rev-parse", "refs/heads/m1"]);
            let u = git(src, &["rev-parse", "refs/heads/up"]);
            git(
                &repos.canonical,
                &[
                    "fetch",
                    "-q",
                    "--no-tags",
                    src.to_str().unwrap(),
                    &format!("+{t}:refs/heads/main"),
                ],
            );
            fast_import(
                src,
                &stream_commit("refs/heads/trunk", 2_400_000_000, Some(&new), Some(&u)),
            );
            git(src, &["branch", "-q", "-D", "old", "new", "m1", "up"]);
            let first_walk = git(src, &["rev-list", "--max-count=512", "refs/heads/trunk"]);
            assert!(first_walk.contains(&new) && !first_walk.contains(&old));
            // `git rev-list --count trunk..main` on a repository holding both histories: M1,
            // T. Leaving Old out of the exclusions would count it too.
            let main_req = LandingRequest {
                goal_id: "G5",
                canonical_repo: &repos.canonical,
                source_repo: src,
                default_branch: "trunk",
                target: LandingTarget::Main,
                branch: None,
                last_landed_branch_sha: None,
                guard: &repos.guard,
            };
            assert_eq!(
                preview_commit_count(&main_req),
                Some(2),
                "{news} new, {ups} up"
            );
            let branch_req = LandingRequest {
                target: LandingTarget::Branch,
                ..main_req
            };
            assert_eq!(
                preview_commit_count(&branch_req),
                Some(2),
                "{news} new, {ups} up"
            );
        }
    }

    #[test]
    fn preview_commit_count_still_refuses_long_unrelated_history() {
        // 600 commits that share nothing with canonical, past a 512-commit walk.
        let repos = Repos::new("trunk");
        repos.add_canonical_commit("a.txt", "1\n", "first");
        let src = &repos.source;
        fast_import(
            src,
            &stream_commits("refs/heads/unrelated", None, 600, 2_000_000_000),
        );
        let tip = git(src, &["rev-parse", "refs/heads/unrelated"]);
        git(src, &["update-ref", "refs/heads/trunk", &tip]);
        let branch_req = LandingRequest {
            goal_id: "G6",
            canonical_repo: &repos.canonical,
            source_repo: src,
            default_branch: "trunk",
            target: LandingTarget::Branch,
            branch: None,
            last_landed_branch_sha: None,
            guard: &repos.guard,
        };
        assert_eq!(preview_commit_count(&branch_req), None);
        let main_req = LandingRequest {
            target: LandingTarget::Main,
            ..branch_req
        };
        assert_eq!(preview_commit_count(&main_req), None);
    }

    #[test]
    fn diverged_commit_count_gives_up_past_its_last_window() {
        let repos = Repos::new("trunk");
        repos.add_canonical_commit("a.txt", "1\n", "first");
        let src = &repos.source;
        let b = git(src, &["rev-parse", "refs/heads/trunk"]);
        fast_import(
            src,
            &stream_commits("refs/heads/trunk", Some(&b), 40, 2_000_000_000),
        );
        let base = git(src, &["rev-parse", "refs/heads/trunk"]);
        let head = git(&repos.canonical, &["rev-parse", "refs/heads/main"]);
        let count =
            |walks: &[usize]| diverged_commit_count(src, &repos.canonical, &base, &head, walks);
        // 40 source-only commits on B: a 64-commit window reaches B, a 32-commit one does not.
        assert_eq!(count(&[8, 64]), Some(1));
        assert_eq!(count(&[8, 32]), None);
    }

    #[test]
    fn diverged_commit_count_reuses_the_whole_source_only_list_for_the_same_shared_commits() {
        // trunk = merge(Xc, Y) with dates in walk order: trunk, Xc, Y6..Y1, Old, B. Canonical
        // holds Xc and Old, and its main is M1 = merge(B, Old), so landing brings only M1.
        // Y1..Y6 sit on Old, which only a 9-commit walk reaches.
        let repos = Repos::new("trunk");
        let src = &repos.source;
        let b = git(src, &["rev-parse", "refs/heads/trunk"]);
        fast_import(
            src,
            &[
                stream_commit("refs/heads/old", 2_000_000_000, Some(&b), None),
                stream_commit("refs/heads/xc", 2_500_000_000, Some(&b), None),
            ]
            .concat(),
        );
        let old = git(src, &["rev-parse", "refs/heads/old"]);
        let xc = git(src, &["rev-parse", "refs/heads/xc"]);
        fast_import(
            src,
            &[
                stream_commit("refs/heads/m1", 2_300_000_000, Some(&b), Some(&old)),
                stream_commits("refs/heads/y", Some(&old), 6, 2_100_000_000),
            ]
            .concat(),
        );
        let y = git(src, &["rev-parse", "refs/heads/y"]);
        fast_import(
            src,
            &stream_commit("refs/heads/trunk", 2_600_000_000, Some(&xc), Some(&y)),
        );
        git(
            &repos.canonical,
            &[
                "fetch",
                "-q",
                "--no-tags",
                src.to_str().unwrap(),
                "+refs/heads/m1:refs/heads/main",
                "refs/heads/xc:refs/keep/xc",
            ],
        );
        let base = git(src, &["rev-parse", "refs/heads/trunk"]);
        let head = git(&repos.canonical, &["rev-parse", "refs/heads/main"]);
        let count =
            |walks: &[usize]| diverged_commit_count(src, &repos.canonical, &base, &head, walks);
        // Both windows hold only Xc of canonical. The 8-commit one takes the list made for the
        // 2-commit one: trunk, Y6..Y1 and Old, which canonical holds outside the walk. Cut at
        // 3 commits, as a 2-commit window alone would cut it, that list would leave Old out
        // and count it.
        assert_eq!(count(&[2, 8]), None);
        // The same for a last window of 7, whose list of 8 must not be cut to 7 either.
        assert_eq!(count(&[2, 7]), None);
        // The 9-commit window reaches Old, so it lists the source-only commits again.
        assert_eq!(count(&[2, 9]), Some(1));
        assert_eq!(count(&[2, 16]), Some(1));
    }
}

/// Person's folders whose repository names programs ("lures"), for the tests of the git that
/// landing and the dirty count run in them. Every program a lure names appends a line to the
/// folder's marker if it ever runs, and the orch roots must not change.
#[cfg(test)]
pub(crate) mod lures {
    use std::fs;
    use std::os::unix::fs::{MetadataExt as _, symlink};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    use crate::gitops::{Git, GitOptions, Run};
    use crate::phase0::folder::FolderGuard;

    /// `git -C <dir> <args>` with a commit identity, as a test sets repositories up; its
    /// stdout, trimmed. Panics with git's stderr when it fails.
    pub(crate) fn git(dir: &Path, args: &[&str]) -> String {
        let git = Git::new(Path::new("/dev/null"), GitOptions::default()).unwrap();
        let mut argv = vec![
            "-C",
            dir.to_str().unwrap(),
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
        ];
        argv.extend_from_slice(args);
        let res = git
            .run(&argv, &Run::default())
            .unwrap_or_else(|e| panic!("{e}"));
        String::from_utf8(res.stdout).unwrap().trim().to_owned()
    }

    /// The commit `rev` names in `dir`, read as a test reads it, with a git that runs in every
    /// lured folder; `None` when there is none.
    pub(crate) fn rev(dir: &Path, rev: &str) -> Option<String> {
        let git = Git::new(Path::new("/dev/null"), GitOptions::default()).unwrap();
        let commit = format!("{rev}^{{commit}}");
        let argv = [
            "-C",
            dir.to_str().unwrap(),
            "rev-parse",
            "--verify",
            "--quiet",
            &commit,
        ];
        let res = git.run(&argv, &Run::default()).ok()?;
        Some(String::from_utf8(res.stdout).unwrap().trim().to_owned())
    }

    /// What the source's repository names.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Lure {
        /// `core.fsmonitor`, with `a.txt`'s stat data stale.
        Fsmonitor,
        /// A clean filter that `.gitattributes` gives `*.txt`.
        Clean,
        /// A process filter (`required`).
        Process,
        /// A smudge filter.
        Smudge,
        /// A clean and smudge filter in a file `include.path` names.
        Include,
        /// A populated submodule whose own config names a clean and smudge filter and the
        /// upload-pack of its remote. The superproject's config asks for submodule recursion and
        /// the canonical commit moves the submodule to a commit it holds.
        Submodule,
        /// A clean and smudge filter that writes into `.git/lfs/objects`, as git-lfs does, a
        /// symlink into the state root.
        LfsSymlink,
        /// A partial clone that lacks `HEAD`'s tree, whose promisor remote's upload-pack is the
        /// program.
        PartialClone,
        /// `.git/FETCH_HEAD`, a symlink into the state root.
        FetchHeadSymlink,
        /// An `insteadOf` that turns the canonical path into an `ext::` url of the program, a
        /// transport the folder's config allows.
        ExtTransport,
        /// Objects borrowed from another repository, whose refs `core.alternateRefsCommand`
        /// lists.
        AlternateRefs,
        /// `merge.verifySignatures` with the program as `gpg.program`; the canonical commit is
        /// signed.
        SignedTip,
        /// A config hook (`hook.<name>.command`) on `reference-transaction`, which every ref
        /// update and fetch runs.
        HookReferenceTransaction,
        /// A config hook on `post-merge`.
        HookPostMerge,
        /// A config hook on `post-checkout`.
        HookPostCheckout,
        /// A config hook on `post-index-change`, which every index write runs.
        HookPostIndexChange,
        /// A config hook on `reference-transaction` and `post-merge`, in a file `include.path`
        /// names.
        HookInclude,
        /// A config hook on `reference-transaction` whose name has a `=`, which no `-c` option
        /// can carry.
        HookBadName,
        /// A config hook on `reference-transaction` among more hook names than a Screen 0
        /// listing may print.
        HookFlood,
        /// `.git/FETCH_HEAD`, a hardlink of a file in the state root.
        FetchHeadHardlink,
        /// `.git/logs/refs/heads/main`, a hardlink of a file in the state root.
        ReflogHardlink,
    }

    pub(crate) const ALL: [Lure; 21] = [
        Lure::Fsmonitor,
        Lure::Clean,
        Lure::Process,
        Lure::Smudge,
        Lure::Include,
        Lure::Submodule,
        Lure::LfsSymlink,
        Lure::PartialClone,
        Lure::FetchHeadSymlink,
        Lure::ExtTransport,
        Lure::AlternateRefs,
        Lure::SignedTip,
        Lure::HookReferenceTransaction,
        Lure::HookPostMerge,
        Lure::HookPostCheckout,
        Lure::HookPostIndexChange,
        Lure::HookInclude,
        Lure::HookBadName,
        Lure::HookFlood,
        Lure::FetchHeadHardlink,
        Lure::ReflogHardlink,
    ];

    impl Lure {
        /// Why the check of the person's repository refuses the source, if it does.
        pub(crate) fn refused_for(self) -> Option<&'static str> {
            match self {
                Self::LfsSymlink | Self::FetchHeadSymlink => {
                    Some("a symlink in the git directory leads into a folder of orch")
                }
                Self::PartialClone => Some("it is a partial clone"),
                Self::HookBadName => Some("its config names hooks that cannot be turned off"),
                Self::HookFlood => Some("the output of git was too long or could not be read"),
                Self::FetchHeadHardlink | Self::ReflogHardlink => {
                    Some("a file git writes in place is hardlinked elsewhere")
                }
                _ => None,
            }
        }

        fn filters_txt(self) -> bool {
            matches!(
                self,
                Self::Clean | Self::Process | Self::Smudge | Self::Include | Self::LfsSymlink
            )
        }
    }

    /// A source on `main` with a lure, and a canonical repository in the state root whose `main`
    /// is one commit ahead of it (changing `a.txt`, or the submodule), or, made by
    /// [`Folder::landed`], whose `main` the source's `main` already is. The work tree is clean,
    /// and its stat data match the index.
    pub(crate) struct Folder {
        _tmp: tempfile::TempDir,
        pub(crate) source: PathBuf,
        pub(crate) canonical: PathBuf,
        pub(crate) guard: FolderGuard,
        lure: Lure,
        marker: PathBuf,
        roots: Vec<PathBuf>,
        roots_before: Vec<String>,
    }

    /// `<dir>/<name>.sh`: appends its arguments to `marker`, then runs `then`.
    fn program(dir: &Path, name: &str, marker: &Path, then: &str) -> String {
        let path = dir.join(format!("{name}.sh"));
        crate::test_program::install(
            &path,
            &format!(
                "#!/bin/sh\necho \"$0 $*\" >> '{}'\n{then}\n",
                marker.display()
            ),
        );
        path.to_str().unwrap().to_owned()
    }

    /// Appends `text` to the file at `path`.
    fn append(path: &Path, text: &str) {
        use std::io::Write as _;

        let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(text.as_bytes()).unwrap();
    }

    /// Moves the mtime of `path` back by `secs`.
    fn age(path: &Path, secs: u64) {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(secs))
            .unwrap();
    }

    /// `repo` on `main` with `files` committed and their stat data recorded an hour back, so
    /// that no index entry is racy and `git status` reads no file until its stat data change.
    fn committed(repo: &Path, files: &[(&str, &str)]) {
        fs::create_dir_all(repo).unwrap();
        git(repo, &["init", "-q", "-b", "main"]);
        for (name, body) in files {
            fs::write(repo.join(name), body).unwrap();
        }
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-q", "-m", "init"]);
        for (name, _) in files {
            age(&repo.join(name), 3600);
        }
        git(repo, &["update-index", "-q", "--refresh"]);
    }

    /// Every path under `roots`, symlinks not followed, with its size and mtime.
    pub(crate) fn listing(roots: &[PathBuf]) -> Vec<String> {
        let mut out = Vec::new();
        let mut pending = roots.to_vec();
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = fs::symlink_metadata(&path).unwrap();
                out.push(format!(
                    "{} {} {}.{}",
                    path.display(),
                    meta.len(),
                    meta.mtime(),
                    meta.mtime_nsec()
                ));
                if meta.is_dir() {
                    pending.push(path);
                }
            }
        }
        out.sort();
        out
    }

    impl Folder {
        pub(crate) fn new(lure: Lure) -> Self {
            Self::build(lure, false)
        }

        /// A folder whose `main` an earlier main landing moved to the canonical commit, before
        /// the person set the lure.
        pub(crate) fn landed(lure: Lure) -> Self {
            Self::build(lure, true)
        }

        fn build(lure: Lure, landed: bool) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let home = root.join("home");
            let state = home.join(".local/state/agent-orchestrator");
            let config = home.join(".config/agent-orchestrator");
            fs::create_dir_all(&state).unwrap();
            fs::create_dir_all(&config).unwrap();
            let bin = root.join("bin");
            fs::create_dir_all(&bin).unwrap();
            let marker = root.join("ran.log");
            let failing = program(&bin, "lure", &marker, "exit 1");
            // A filter that passes its input through, so a git that runs it still answers.
            let filter = program(&bin, "filter", &marker, "exec cat");
            // A hook that lets git go on.
            let hook = program(&bin, "hook", &marker, "exit 0");
            let source = root.join("src");
            let canonical = state.join("repos/R1/canonical.git");

            let mut files = vec![("a.txt", "a\n"), ("README.md", "r\n")];
            if lure.filters_txt() {
                files.push((".gitattributes", "*.txt filter=lure\n"));
            }
            committed(&source, &files);
            let sub = source.join("sub");
            let mut moved_sub = None;
            if lure == Lure::Submodule {
                let upstream = root.join("sub-upstream");
                committed(
                    &upstream,
                    &[(".gitattributes", "*.txt filter=lure\n"), ("s.txt", "s1\n")],
                );
                let upstream_arg = upstream.to_str().unwrap();
                git(&source, &["submodule", "add", "-q", upstream_arg, "sub"]);
                git(&source, &["commit", "-q", "-m", "add sub"]);
                // A second commit upstream, which the submodule fetches but does not check out.
                fs::write(upstream.join("s.txt"), "s2\n").unwrap();
                git(&upstream, &["commit", "-q", "-a", "-m", "s2"]);
                git(&sub, &["fetch", "-q", "origin"]);
                moved_sub = Some(git(&upstream, &["rev-parse", "HEAD"]));
            }

            fs::create_dir_all(&canonical).unwrap();
            git(&canonical, &["init", "-q", "--bare", "-b", "main"]);
            let source_arg = source.to_str().unwrap();
            git(
                &canonical,
                &["fetch", "-q", source_arg, "main:refs/heads/main"],
            );
            // The canonical commit, made in a scratch clone.
            let work = root.join("work");
            fs::create_dir_all(&work).unwrap();
            git(&work, &["init", "-q", "-b", "main"]);
            git(&work, &["fetch", "-q", canonical.to_str().unwrap(), "main"]);
            git(&work, &["checkout", "-q", "-B", "main", "FETCH_HEAD"]);
            match &moved_sub {
                Some(commit) => {
                    let info = format!("160000,{commit},sub");
                    git(&work, &["update-index", "--cacheinfo", &info]);
                }
                None => {
                    fs::write(work.join("a.txt"), "a2\n").unwrap();
                    git(&work, &["add", "a.txt"]);
                }
            }
            if lure == Lure::SignedTip {
                let signer = bin.join("signer.sh");
                crate::test_program::install(
                    &signer,
                    "#!/bin/sh\ncat > /dev/null\n\
                     printf '\\n[GNUPG:] SIG_CREATED D 1 8 00 1700000000 X\\n' >&2\n\
                     printf -- '-----BEGIN PGP SIGNATURE-----\\n\\nZmFrZQ==\\n\
                     -----END PGP SIGNATURE-----\\n'\n",
                );
                let gpg = format!("gpg.program={}", signer.display());
                git(&work, &["-c", &gpg, "commit", "-q", "-S", "-m", "signed"]);
            } else {
                git(&work, &["commit", "-q", "-m", "canonical"]);
            }
            git(
                &canonical,
                &[
                    "fetch",
                    "-q",
                    work.to_str().unwrap(),
                    "main:refs/heads/main",
                ],
            );
            let dot_git = source.join(".git");
            if landed {
                git(
                    &source,
                    &["fetch", "-q", canonical.to_str().unwrap(), "main"],
                );
                git(&source, &["merge", "-q", "--ff-only", "FETCH_HEAD"]);
                fs::remove_file(dot_git.join("FETCH_HEAD")).unwrap();
                if let Some(commit) = &moved_sub {
                    git(&sub, &["checkout", "-q", commit]);
                    age(&sub.join("s.txt"), 3600);
                    git(&sub, &["update-index", "-q", "--refresh"]);
                }
                age(&source.join("a.txt"), 3600);
                git(&source, &["update-index", "-q", "--refresh"]);
            }

            let set = |dir: &Path, pairs: &[(&str, &str)]| {
                for (key, value) in pairs {
                    git(dir, &["config", key, value]);
                }
            };
            match lure {
                Lure::Fsmonitor => {
                    set(&source, &[("core.fsmonitor", &failing)]);
                    age(&source.join("a.txt"), 7200);
                }
                Lure::Clean => set(&source, &[("filter.lure.clean", &filter)]),
                Lure::Process => set(
                    &source,
                    &[
                        ("filter.lure.process", &filter),
                        ("filter.lure.required", "true"),
                    ],
                ),
                Lure::Smudge => set(&source, &[("filter.lure.smudge", &filter)]),
                Lure::Include => {
                    fs::write(
                        dot_git.join("lure.inc"),
                        format!("[filter \"lure\"]\n\tclean = {filter}\n\tsmudge = {filter}\n"),
                    )
                    .unwrap();
                    set(&source, &[("include.path", "lure.inc")]);
                }
                Lure::Submodule => {
                    set(
                        &sub,
                        &[
                            ("filter.lure.clean", &filter),
                            ("filter.lure.smudge", &filter),
                            ("remote.origin.uploadpack", &failing),
                        ],
                    );
                    set(
                        &source,
                        &[
                            ("submodule.sub.ignore", "none"),
                            ("submodule.recurse", "true"),
                            ("fetch.recurseSubmodules", "true"),
                        ],
                    );
                }
                Lure::LfsSymlink => {
                    let objects = state.join("lfs-objects");
                    fs::create_dir_all(&objects).unwrap();
                    fs::create_dir_all(dot_git.join("lfs")).unwrap();
                    symlink(&objects, dot_git.join("lfs/objects")).unwrap();
                    let then = format!(
                        "echo object > '{}'\nexec cat",
                        dot_git.join("lfs/objects/lure").display()
                    );
                    let lfs = program(&bin, "lfs", &marker, &then);
                    set(
                        &source,
                        &[("filter.lure.clean", &lfs), ("filter.lure.smudge", &lfs)],
                    );
                }
                Lure::PartialClone => {
                    let promisor = root.join("promisor.git");
                    git(&root, &["init", "-q", "--bare", promisor.to_str().unwrap()]);
                    set(
                        &source,
                        &[
                            ("core.repositoryformatversion", "1"),
                            ("extensions.partialClone", "lure"),
                            ("remote.lure.promisor", "true"),
                            ("remote.lure.url", promisor.to_str().unwrap()),
                            ("remote.lure.uploadpack", &failing),
                        ],
                    );
                    let tree = git(&source, &["rev-parse", "HEAD^{tree}"]);
                    let (dir, file) = tree.split_at(2);
                    fs::remove_file(dot_git.join("objects").join(dir).join(file)).unwrap();
                }
                Lure::FetchHeadSymlink => {
                    symlink(state.join("FETCH_HEAD"), dot_git.join("FETCH_HEAD")).unwrap();
                }
                Lure::ExtTransport => {
                    let key = format!("url.ext::{failing} %S x.insteadOf");
                    set(
                        &source,
                        &[
                            (&key, canonical.to_str().unwrap()),
                            ("protocol.ext.allow", "always"),
                        ],
                    );
                }
                Lure::AlternateRefs => {
                    let lender = root.join("lender.git");
                    git(&root, &["init", "-q", "--bare", lender.to_str().unwrap()]);
                    let alternates = format!("{}\n", lender.join("objects").display());
                    fs::write(dot_git.join("objects/info/alternates"), alternates).unwrap();
                    set(&source, &[("core.alternateRefsCommand", &failing)]);
                }
                Lure::SignedTip => set(
                    &source,
                    &[
                        ("merge.verifySignatures", "true"),
                        ("gpg.program", &failing),
                    ],
                ),
                Lure::HookReferenceTransaction
                | Lure::HookPostMerge
                | Lure::HookPostCheckout
                | Lure::HookPostIndexChange => {
                    let event = match lure {
                        Lure::HookReferenceTransaction => "reference-transaction",
                        Lure::HookPostMerge => "post-merge",
                        Lure::HookPostCheckout => "post-checkout",
                        _ => "post-index-change",
                    };
                    set(
                        &source,
                        &[("hook.lure.command", &hook), ("hook.lure.event", event)],
                    );
                }
                Lure::HookInclude => {
                    fs::write(
                        dot_git.join("hooks.inc"),
                        format!(
                            "[hook \"lure\"]\n\tcommand = {hook}\n\
                             \tevent = reference-transaction\n\tevent = post-merge\n"
                        ),
                    )
                    .unwrap();
                    set(&source, &[("include.path", "hooks.inc")]);
                }
                Lure::HookBadName => append(
                    &dot_git.join("config"),
                    &format!(
                        "[hook \"a=b\"]\n\tcommand = {hook}\n\tevent = reference-transaction\n"
                    ),
                ),
                Lure::HookFlood => {
                    // Past the 64 KiB a Screen 0 config listing may print.
                    let mut flood = String::new();
                    for i in 0..1200 {
                        flood.push_str(&format!(
                            "[hook \"flood-{i:04}-{}\"]\n\tcommand = true\n",
                            "x".repeat(48)
                        ));
                    }
                    flood.push_str(&format!(
                        "[hook \"lure\"]\n\tcommand = {hook}\n\tevent = reference-transaction\n"
                    ));
                    fs::write(dot_git.join("flood.inc"), flood).unwrap();
                    set(&source, &[("include.path", "flood.inc")]);
                }
                Lure::FetchHeadHardlink => {
                    let shared = state.join("fetch-head");
                    fs::write(&shared, "").unwrap();
                    fs::hard_link(&shared, dot_git.join("FETCH_HEAD")).unwrap();
                }
                Lure::ReflogHardlink => {
                    let reflog = dot_git.join("logs/refs/heads/main");
                    let shared = state.join("reflog");
                    fs::rename(&reflog, &shared).unwrap();
                    fs::hard_link(&shared, &reflog).unwrap();
                }
            }
            let roots = vec![state, config];
            let roots_before = listing(&roots);
            Self {
                _tmp: tmp,
                source,
                canonical,
                guard: FolderGuard::new(roots[0].clone(), roots[1].clone(), Some(home)),
                lure,
                marker,
                roots,
                roots_before,
            }
        }

        /// Moves the stat data of `a.txt` (and the submodule's `s.txt`) away from the index,
        /// so that a status reads them again, through the filter their attributes name.
        pub(crate) fn stale(&self) {
            age(&self.source.join("a.txt"), 7200);
            if self.lure == Lure::Submodule {
                age(&self.source.join("sub/s.txt"), 7200);
            }
        }

        /// What `what` did that it must not: run a program the folder names, or change an orch
        /// root. Empty when it did neither.
        pub(crate) fn trespasses(&self, what: &str) -> Vec<String> {
            self.trespasses_but(what, None)
        }

        /// As [`Folder::trespasses`], for an undo, which reverts the canonical repository: its
        /// changes there are not the folder's doing.
        pub(crate) fn trespasses_but_canonical(&self, what: &str) -> Vec<String> {
            self.trespasses_but(what, Some(&self.canonical))
        }

        fn trespasses_but(&self, what: &str, allowed: Option<&Path>) -> Vec<String> {
            let lure = self.lure;
            let mut out = Vec::new();
            if let Ok(ran) = fs::read_to_string(&self.marker) {
                out.push(format!("{lure:?} {what}: ran {}", ran.trim()));
            }
            let outside = |lines: &[String]| -> Vec<String> {
                let allowed = allowed.map(|dir| dir.display().to_string());
                lines
                    .iter()
                    .filter(|line| allowed.as_ref().is_none_or(|dir| !line.starts_with(dir)))
                    .cloned()
                    .collect()
            };
            if outside(&listing(&self.roots)) != outside(&self.roots_before) {
                out.push(format!("{lure:?} {what}: changed an orch root"));
            }
            out
        }
    }
}
