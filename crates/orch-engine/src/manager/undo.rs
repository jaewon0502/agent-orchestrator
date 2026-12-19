//! Reversible goal and single-merge undo on canonical `main` (DESIGN.md §25.6, §27.5, §27.14,
//! U32).
//!
//! - `undo_last_merge` reverts the single newest landed ordinary merge of a goal (matching
//!   `expect.merge_id`), places only that card in `held` with `hold_kind = "human_undo"` and
//!   zero strikes, and rejects a second undo of the same merge as `Stale`.
//! - `undo_goal` reverts all un-reverted landed ordinary merges of a goal in reverse merge order
//!   on canonical `main`, holds all reverted cards as `human_undo` with zero strikes, moves the
//!   goal back to `running`, and fast-forwards any previously landed `orch/<goal_id>` branch with
//!   the same revert commits (never resetting or force-updating) while recording a new `reverted`
//!   row in `landings`.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};

use orch_contract::ids::{Kind, parse_canonical_id};
use orch_store::v4::{self, NewLanding, NewRevertMerge};
use orch_store::work::issue_id;
use orch_store::write::IdKind;
use orch_store::{Connection, StoreError};

/// One landed ordinary merge eligible to be reverted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoTarget {
    pub merge_id: String,
    pub repo_id: String,
    pub goal_id: String,
    pub card_id: String,
    pub commit_sha: String,
}

/// Result of planning `undo_last_merge` before asking for confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UndoLastPlan {
    Ready(UndoTarget),
    Stale,
}

/// Result of planning `undo_goal` before asking for confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UndoGoalPlan {
    Ready(Vec<UndoTarget>),
    Stale,
    Conflict,
}

/// Outcome of executing `undo_last_merge`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UndoLastOutcome {
    Undone {
        revert_merge_id: String,
        undone_merge_id: String,
        card_id: String,
        old_main_sha: String,
        new_main_sha: String,
    },
    Stale,
    Conflict {
        merge_id: String,
        card_id: String,
    },
}

/// Outcome of executing `undo_goal`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UndoGoalOutcome {
    Undone {
        revert_merge_ids: Vec<String>,
        undone_merge_ids: Vec<String>,
        held_card_ids: Vec<String>,
        old_main_sha: String,
        new_main_sha: String,
        reverted_branch: Option<String>,
    },
    Stale,
    Conflict {
        merge_id: Option<String>,
        card_id: Option<String>,
    },
}

/// Errors that prevent undo from running.
#[derive(Debug)]
pub enum UndoError {
    Invalid(&'static str),
    Store(StoreError),
    GitFailed(&'static str),
    Io(std::io::Error),
}

impl From<StoreError> for UndoError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<std::io::Error> for UndoError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// Plan `undo_last_merge` for `goal_id` expecting `expected_merge_id` to be the newest landed
/// ordinary merge that has not already been reverted.
///
/// # Errors
/// Returns [`UndoError::Invalid`] on malformed IDs or schema < 4, or [`UndoError::Store`] on
/// SQLite errors.
pub fn plan_undo_last_merge(
    conn: &Connection,
    goal_id: &str,
    expected_merge_id: &str,
) -> Result<UndoLastPlan, UndoError> {
    parse_canonical_id(goal_id, Some(Kind::Goal))
        .map_err(|_| UndoError::Invalid("invalid goal_id"))?;
    parse_canonical_id(expected_merge_id, Some(Kind::Merge))
        .map_err(|_| UndoError::Invalid("invalid expected merge_id"))?;
    if orch_store::user_version(conn)? < 4 {
        return Err(UndoError::Invalid("undo requires schema version 4"));
    }
    let landed = v4::list_landed_merges_for_undo(conn, goal_id)?;
    let Some(latest_id) = landed.first() else {
        return Ok(UndoLastPlan::Stale);
    };
    if has_any_revert(conn, latest_id)? || latest_id != expected_merge_id {
        return Ok(UndoLastPlan::Stale);
    }
    let Some(target) = load_merge_target(conn, latest_id, goal_id)? else {
        return Ok(UndoLastPlan::Stale);
    };
    Ok(UndoLastPlan::Ready(target))
}

/// Plan `undo_goal` for `goal_id`, returning all un-reverted landed ordinary merges in reverse
/// merge order.
///
/// # Errors
/// Returns [`UndoError::Invalid`] on malformed ID or schema < 4, or [`UndoError::Store`] on
/// SQLite errors.
pub fn plan_undo_goal(conn: &Connection, goal_id: &str) -> Result<UndoGoalPlan, UndoError> {
    parse_canonical_id(goal_id, Some(Kind::Goal))
        .map_err(|_| UndoError::Invalid("invalid goal_id"))?;
    if orch_store::user_version(conn)? < 4 {
        return Err(UndoError::Invalid("undo requires schema version 4"));
    }
    if has_open_revert_for_goal(conn, goal_id)? {
        return Ok(UndoGoalPlan::Conflict);
    }
    let landed = v4::list_landed_merges_for_undo(conn, goal_id)?;
    let mut targets = Vec::new();
    for merge_id in landed {
        if has_merged_revert(conn, &merge_id)? {
            continue;
        }
        let Some(target) = load_merge_target(conn, &merge_id, goal_id)? else {
            return Ok(UndoGoalPlan::Stale);
        };
        targets.push(target);
    }
    if targets.is_empty() {
        return Ok(UndoGoalPlan::Stale);
    }
    Ok(UndoGoalPlan::Ready(targets))
}

/// Execute `undo_last_merge` against `canonical_repo` and update the database atomically.
///
/// # Errors
/// Returns [`UndoError`] on invalid inputs, schema < 4, git failure, or SQLite failure.
pub fn execute_undo_last_merge(
    conn: &mut Connection,
    canonical_repo: &Path,
    goal_id: &str,
    expected_merge_id: &str,
    now: f64,
) -> Result<UndoLastOutcome, UndoError> {
    if !now.is_finite() {
        return Err(UndoError::Invalid("now must be finite"));
    }
    let target = match plan_undo_last_merge(conn, goal_id, expected_merge_id)? {
        UndoLastPlan::Ready(t) => t,
        UndoLastPlan::Stale => return Ok(UndoLastOutcome::Stale),
    };

    let reverted = match revert_commits_on_canonical(canonical_repo, std::slice::from_ref(&target))?
    {
        CanonicalRevert::Applied(applied) => applied,
        CanonicalRevert::Conflict { merge_id, card_id } => {
            return Ok(UndoLastOutcome::Conflict { merge_id, card_id });
        }
        CanonicalRevert::CasMismatch => return Ok(UndoLastOutcome::Stale),
    };
    let step = &reverted.steps[0];
    let revert_merge_id = orch_store::write(conn, |tx| {
        let rev_id = next_revert_merge_id(tx)?;
        v4::insert_revert_merge(
            tx,
            &NewRevertMerge {
                id: &rev_id,
                repo_id: &target.repo_id,
                goal_id: &target.goal_id,
                card_id: &target.card_id,
                status: "committing",
                revert_of: &target.merge_id,
                now,
            },
        )?;
        tx.execute(
            "UPDATE merges \
             SET status = 'merged', expected_old_sha = ?1, candidate_sha = ?2, \
                 merged_at = ?3, updated_at = ?3 \
             WHERE id = ?4",
            (&step.old_sha, &step.new_sha, now, &rev_id),
        )?;
        tx.execute(
            "UPDATE cards \
             SET state = 'held', hold_kind = 'human_undo', hold_reason = 'human_undo', \
                 hold_fingerprint = NULL, hold_facts = NULL, updated_at = ?1 \
             WHERE id = ?2",
            (now, &target.card_id),
        )?;
        Ok(rev_id)
    })?;

    Ok(UndoLastOutcome::Undone {
        revert_merge_id,
        undone_merge_id: target.merge_id,
        card_id: target.card_id,
        old_main_sha: reverted.initial_main,
        new_main_sha: reverted.final_main,
    })
}

/// Execute `undo_goal` against `canonical_repo`, optionally fast-forwarding a previously landed
/// `orch/<goal_id>` branch in `source_repo` without resetting or force-updating, and record all
/// revert merges, `human_undo` holds, goal phase reset, and `reverted` landing row in SQLite.
///
/// # Errors
/// Returns [`UndoError`] on invalid inputs, schema < 4, git failure, or SQLite failure.
pub fn execute_undo_goal(
    conn: &mut Connection,
    canonical_repo: &Path,
    source_repo: Option<&Path>,
    goal_id: &str,
    now: f64,
) -> Result<UndoGoalOutcome, UndoError> {
    if !now.is_finite() {
        return Err(UndoError::Invalid("now must be finite"));
    }
    let targets = match plan_undo_goal(conn, goal_id)? {
        UndoGoalPlan::Ready(t) => t,
        UndoGoalPlan::Stale => return Ok(UndoGoalOutcome::Stale),
        UndoGoalPlan::Conflict => {
            return Ok(UndoGoalOutcome::Conflict {
                merge_id: None,
                card_id: None,
            });
        }
    };

    let reverted = match revert_commits_on_canonical(canonical_repo, &targets)? {
        CanonicalRevert::Applied(applied) => applied,
        CanonicalRevert::Conflict { merge_id, card_id } => {
            return Ok(UndoGoalOutcome::Conflict {
                merge_id: Some(merge_id),
                card_id: Some(card_id),
            });
        }
        CanonicalRevert::CasMismatch => return Ok(UndoGoalOutcome::Stale),
    };

    let landed_branch = active_landed_branch(conn, goal_id)?;
    let reverted_branch = match (source_repo, landed_branch.as_deref()) {
        (Some(src), Some(branch)) => {
            if fast_forward_landed_branch(src, canonical_repo, branch, &reverted.final_main) {
                Some(branch.to_owned())
            } else {
                None
            }
        }
        _ => None,
    };

    let first_undone_merge = targets[0].merge_id.clone();
    let repo_id = targets[0].repo_id.clone();
    let (revert_merge_ids, held_card_ids) = orch_store::write(conn, |tx| {
        let mut rev_ids = Vec::with_capacity(targets.len());
        let mut held_seen = HashSet::new();
        let mut held_cards = Vec::new();
        for (target, step) in targets.iter().zip(&reverted.steps) {
            let rev_id = next_revert_merge_id(tx)?;
            v4::insert_revert_merge(
                tx,
                &NewRevertMerge {
                    id: &rev_id,
                    repo_id: &target.repo_id,
                    goal_id: &target.goal_id,
                    card_id: &target.card_id,
                    status: "committing",
                    revert_of: &target.merge_id,
                    now,
                },
            )?;
            tx.execute(
                "UPDATE merges \
                 SET status = 'merged', expected_old_sha = ?1, candidate_sha = ?2, \
                     merged_at = ?3, updated_at = ?3 \
                 WHERE id = ?4",
                (&step.old_sha, &step.new_sha, now, &rev_id),
            )?;
            if held_seen.insert(target.card_id.clone()) {
                tx.execute(
                    "UPDATE cards \
                     SET state = 'held', hold_kind = 'human_undo', hold_reason = 'human_undo', \
                         hold_fingerprint = NULL, hold_facts = NULL, updated_at = ?1 \
                     WHERE id = ?2",
                    (now, &target.card_id),
                )?;
                held_cards.push(target.card_id.clone());
            }
            rev_ids.push(rev_id);
        }
        tx.execute(
            "UPDATE goals SET state = 'active', updated_at = ?1 WHERE id = ?2 AND state = 'done'",
            (now, goal_id),
        )?;
        v4::set_goal_phase(tx, goal_id, "running", now)?;
        if let Some(branch) = &reverted_branch {
            v4::insert_landing(
                tx,
                &NewLanding {
                    goal_id,
                    repo_id: &repo_id,
                    target: "branch",
                    branch,
                    remote: None,
                    sha: Some(&reverted.final_main),
                    state: "reverted",
                    undo_of_merge_id: Some(&first_undone_merge),
                    now,
                },
            )?;
        }
        Ok((rev_ids, held_cards))
    })?;

    Ok(UndoGoalOutcome::Undone {
        revert_merge_ids,
        undone_merge_ids: targets.into_iter().map(|t| t.merge_id).collect(),
        held_card_ids,
        old_main_sha: reverted.initial_main,
        new_main_sha: reverted.final_main,
        reverted_branch,
    })
}

fn next_revert_merge_id(tx: &orch_store::Transaction<'_>) -> Result<String, StoreError> {
    loop {
        let candidate = issue_id(tx, IdKind::Merge)?;
        let exists = tx
            .prepare("SELECT 1 FROM merges WHERE id = ?1 LIMIT 1")?
            .query([&candidate])?
            .next()?
            .is_some();
        if !exists {
            return Ok(candidate);
        }
    }
}

fn has_any_revert(conn: &Connection, merge_id: &str) -> Result<bool, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT 1 FROM merges \
         WHERE revert_of = ?1 AND status IN ('queued', 'committing', 'merged') \
         LIMIT 1",
    )?;
    let mut rows = stmt.query([merge_id])?;
    Ok(rows.next()?.is_some())
}

fn has_merged_revert(conn: &Connection, merge_id: &str) -> Result<bool, StoreError> {
    let mut stmt =
        conn.prepare("SELECT 1 FROM merges WHERE revert_of = ?1 AND status = 'merged' LIMIT 1")?;
    let mut rows = stmt.query([merge_id])?;
    Ok(rows.next()?.is_some())
}

fn has_open_revert_for_goal(conn: &Connection, goal_id: &str) -> Result<bool, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT 1 FROM merges m \
         JOIN cards c ON c.id = m.card_id \
         WHERE c.goal_id = ?1 AND m.revert_of IS NOT NULL \
           AND m.status IN ('queued', 'committing') \
         LIMIT 1",
    )?;
    let mut rows = stmt.query([goal_id])?;
    Ok(rows.next()?.is_some())
}

fn load_merge_target(
    conn: &Connection,
    merge_id: &str,
    expected_goal_id: &str,
) -> Result<Option<UndoTarget>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT m.repo_id, c.goal_id, m.card_id, m.candidate_sha \
         FROM merges m \
         JOIN cards c ON c.id = m.card_id \
         WHERE m.id = ?1 AND m.status = 'merged'",
    )?;
    let mut rows = stmt.query([merge_id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let repo_id: String = row.get(0)?;
    let goal_id: String = row.get(1)?;
    let card_id: String = row.get(2)?;
    let candidate_sha: Option<String> = row.get(3)?;
    let Some(sha) = candidate_sha.filter(|s| is_hex_sha(s)) else {
        return Ok(None);
    };
    if goal_id != expected_goal_id {
        return Ok(None);
    }
    Ok(Some(UndoTarget {
        merge_id: merge_id.to_owned(),
        repo_id,
        goal_id,
        card_id,
        commit_sha: sha,
    }))
}

fn active_landed_branch(conn: &Connection, goal_id: &str) -> Result<Option<String>, StoreError> {
    let landings = v4::list_landings(conn, goal_id)?;
    let Some(last) = landings
        .iter()
        .rev()
        .find(|row| row.target == "branch" && matches!(row.state.as_str(), "landed" | "reverted"))
    else {
        return Ok(None);
    };
    Ok((last.state == "landed").then(|| last.branch.clone()))
}

struct RevertStep {
    old_sha: String,
    new_sha: String,
}

struct AppliedRevert {
    initial_main: String,
    final_main: String,
    steps: Vec<RevertStep>,
}

enum CanonicalRevert {
    Applied(AppliedRevert),
    Conflict { merge_id: String, card_id: String },
    CasMismatch,
}

fn revert_commits_on_canonical(
    canonical_repo: &Path,
    targets: &[UndoTarget],
) -> Result<CanonicalRevert, UndoError> {
    let initial_main = rev_parse_commit(canonical_repo, "refs/heads/main")
        .ok_or(UndoError::GitFailed("canonical refs/heads/main missing"))?;

    let tmp = tempfile::tempdir()?;
    let scratch = tmp.path().join("revert");
    std::fs::create_dir_all(&scratch)?;

    if run_git(&scratch, false, &["init", "-q"]).is_none() {
        return Err(UndoError::GitFailed("git init scratch failed"));
    }
    let canonical_str = canonical_repo
        .to_str()
        .ok_or(UndoError::Invalid("canonical repo path is not valid UTF-8"))?;
    if run_git(
        &scratch,
        false,
        &["fetch", "--no-tags", "-q", canonical_str, "refs/heads/main"],
    )
    .is_none()
    {
        return Err(UndoError::GitFailed("git fetch canonical main failed"));
    }
    if run_git(
        &scratch,
        false,
        &["checkout", "-q", "--detach", "FETCH_HEAD"],
    )
    .is_none()
    {
        return Err(UndoError::GitFailed("git checkout FETCH_HEAD failed"));
    }

    let mut cur_sha =
        rev_parse_commit(&scratch, "HEAD").ok_or(UndoError::GitFailed("scratch HEAD missing"))?;
    if cur_sha != initial_main {
        return Ok(CanonicalRevert::CasMismatch);
    }

    let mut steps = Vec::with_capacity(targets.len());
    for target in targets {
        let ok = build_git_cmd(
            &scratch,
            false,
            &["revert", "--no-edit", &target.commit_sha],
        )
        .env("GIT_AUTHOR_NAME", "orch")
        .env("GIT_AUTHOR_EMAIL", "orch@local")
        .env("GIT_COMMITTER_NAME", "orch")
        .env("GIT_COMMITTER_EMAIL", "orch@local")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
        if !ok {
            return Ok(CanonicalRevert::Conflict {
                merge_id: target.merge_id.clone(),
                card_id: target.card_id.clone(),
            });
        }
        let next_sha = rev_parse_commit(&scratch, "HEAD")
            .ok_or(UndoError::GitFailed("reverted HEAD missing"))?;
        steps.push(RevertStep {
            old_sha: cur_sha,
            new_sha: next_sha.clone(),
        });
        cur_sha = next_sha;
    }

    let scratch_str = scratch
        .to_str()
        .ok_or(UndoError::Invalid("scratch path is not valid UTF-8"))?;
    if run_git(
        canonical_repo,
        false,
        &["fetch", "--no-tags", "-q", scratch_str, "HEAD"],
    )
    .is_none()
    {
        return Err(UndoError::GitFailed("fetch revert into canonical failed"));
    }

    // Atomic CAS on refs/heads/main so concurrent merges are never overwritten.
    if run_git(
        canonical_repo,
        false,
        &["update-ref", "refs/heads/main", &cur_sha, &initial_main],
    )
    .is_none()
    {
        return Ok(CanonicalRevert::CasMismatch);
    }

    Ok(CanonicalRevert::Applied(AppliedRevert {
        initial_main,
        final_main: cur_sha,
        steps,
    }))
}

fn fast_forward_landed_branch(
    source_repo: &Path,
    canonical_repo: &Path,
    branch: &str,
    expected_new_sha: &str,
) -> bool {
    let full_ref = format!("refs/heads/{branch}");
    // Never touch a branch currently checked out in the source repository or any worktree.
    if is_branch_checked_out(source_repo, &full_ref) {
        return false;
    }
    let Some(old_sha) = rev_parse_commit(source_repo, &full_ref) else {
        return false;
    };
    let Some(canonical_str) = canonical_repo.to_str() else {
        return false;
    };
    if run_git(
        source_repo,
        false,
        &["fetch", "--no-tags", "-q", canonical_str, "refs/heads/main"],
    )
    .is_none()
    {
        return false;
    }
    if !is_ancestor(source_repo, &old_sha, expected_new_sha) {
        return false;
    }
    run_git(
        source_repo,
        false,
        &["update-ref", &full_ref, expected_new_sha, &old_sha],
    )
    .is_some()
}

fn is_branch_checked_out(dir: &Path, full_ref: &str) -> bool {
    let Some(out) = run_git(dir, true, &["worktree", "list", "--porcelain"]) else {
        return true;
    };
    let text = String::from_utf8_lossy(&out);
    text.lines()
        .any(|line| line.strip_prefix("branch ") == Some(full_ref))
}

fn is_ancestor(dir: &Path, ancestor: &str, descendant: &str) -> bool {
    run_git(
        dir,
        true,
        &["merge-base", "--is-ancestor", ancestor, descendant],
    )
    .is_some()
}

fn rev_parse_commit(dir: &Path, rev: &str) -> Option<String> {
    let target = format!("{rev}^{{commit}}");
    let out = run_git(dir, true, &["rev-parse", "--verify", "--quiet", &target])?;
    let sha = String::from_utf8(out).ok()?.trim().to_owned();
    is_hex_sha(&sha).then_some(sha)
}

fn is_hex_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn build_git_cmd(dir: &Path, read_only: bool, args: &[&str]) -> Command {
    let path_env = std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
    let mut cmd = Command::new("git");
    cmd.env_clear()
        .env("PATH", path_env)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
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

fn run_git(dir: &Path, read_only: bool, args: &[&str]) -> Option<Vec<u8>> {
    let out = build_git_cmd(dir, read_only, args).output().ok()?;
    out.status.success().then_some(out.stdout)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use orch_contract::LandingTarget;

    use super::*;
    use crate::manager::landing::{LandingOutcome, LandingRequest, land};

    const NOW: f64 = 1_765_400_000.0;

    fn git_ok(dir: &Path, args: &[&str]) -> String {
        let out = build_git_cmd(dir, false, args)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@local")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@local")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    struct RepoFixture {
        _tmp: tempfile::TempDir,
        source: PathBuf,
        canonical: PathBuf,
        conn: Connection,
        c1_sha: String,
        c2_sha: String,
    }

    impl RepoFixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let source = tmp.path().join("source");
            let canonical = tmp.path().join("canonical.git");
            fs::create_dir_all(&source).unwrap();

            git_ok(&source, &["init", "-q", "-b", "main"]);
            fs::write(source.join("README.md"), "base\n").unwrap();
            git_ok(&source, &["add", "."]);
            git_ok(&source, &["commit", "-q", "-m", "base"]);
            let c0 = git_ok(&source, &["rev-parse", "HEAD"]);

            // Clone canonical bare repo from base, then create two goal commits on canonical.
            let work = tmp.path().join("work");
            git_ok(
                tmp.path(),
                &[
                    "clone",
                    "--bare",
                    "-q",
                    source.to_str().unwrap(),
                    canonical.to_str().unwrap(),
                ],
            );
            git_ok(
                tmp.path(),
                &[
                    "clone",
                    "-q",
                    canonical.to_str().unwrap(),
                    work.to_str().unwrap(),
                ],
            );
            fs::write(work.join("feature_a.txt"), "alpha\n").unwrap();
            git_ok(&work, &["add", "."]);
            git_ok(&work, &["commit", "-q", "-m", "card 1"]);
            let c1 = git_ok(&work, &["rev-parse", "HEAD"]);

            fs::write(work.join("feature_b.txt"), "beta\n").unwrap();
            git_ok(&work, &["add", "."]);
            git_ok(&work, &["commit", "-q", "-m", "card 2"]);
            let c2 = git_ok(&work, &["rev-parse", "HEAD"]);

            git_ok(&work, &["push", "-q", "origin", "main"]);

            let mut conn = orch_store::open(tmp.path().join("orch.db")).unwrap();
            orch_store::migrate(&mut conn).unwrap();
            orch_store::write(&mut conn, |tx| {
                tx.execute(
                    "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                     VALUES ('R1', ?1, ?2, 'main', ?3)",
                    (
                        source.to_str().unwrap(),
                        canonical.to_str().unwrap(),
                        NOW - 500.0,
                    ),
                )?;
                orch_store::work::insert_goal(
                    tx,
                    &orch_store::work::NewGoal {
                        id: "G3",
                        repo_id: "R1",
                        prompt: "undo demo",
                        state: "done",
                        milestone: None,
                        allowed_effects: &[],
                        created_at: Some(NOW - 400.0),
                    },
                    NOW - 400.0,
                )?;
                v4::set_goal_phase(tx, "G3", "briefing", NOW - 10.0)?;
                for lid in ["L1", "L2"] {
                    orch_store::work::insert_lineage(tx, lid, "R1", &[], &[], NOW - 400.0)?;
                }
                let spec = serde_json::json!({});
                orch_store::work::insert_cards(
                    tx,
                    &[
                        orch_store::work::NewCard {
                            id: "C00001",
                            goal_id: "G3",
                            repo_id: "R1",
                            lineage_id: "L1",
                            slug: "card-1",
                            kind: "build",
                            spec: &spec,
                            depends_on: &[],
                            state: "merged",
                            acceptance_ref: None,
                            acceptance_hashes: &[],
                            hold_reason: None,
                            hold_kind: None,
                            created_at: Some(NOW - 300.0),
                        },
                        orch_store::work::NewCard {
                            id: "C00002",
                            goal_id: "G3",
                            repo_id: "R1",
                            lineage_id: "L2",
                            slug: "card-2",
                            kind: "build",
                            spec: &spec,
                            depends_on: &[],
                            state: "merged",
                            acceptance_ref: None,
                            acceptance_hashes: &[],
                            hold_reason: None,
                            hold_kind: None,
                            created_at: Some(NOW - 200.0),
                        },
                    ],
                    NOW - 300.0,
                )?;
                tx.execute(
                    "INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, expected_old_sha, \
                     enqueued_at, updated_at, merged_at) \
                     VALUES ('M1', 'R1', 'C00001', 'merged', ?1, ?2, ?3, ?3, ?3)",
                    (&c1, &c0, NOW - 200.0),
                )?;
                tx.execute(
                    "INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, expected_old_sha, \
                     enqueued_at, updated_at, merged_at) \
                     VALUES ('M2', 'R1', 'C00002', 'merged', ?1, ?2, ?3, ?3, ?3)",
                    (&c2, &c1, NOW - 100.0),
                )?;
                Ok(())
            })
            .unwrap();

            Self {
                _tmp: tmp,
                source,
                canonical,
                conn,
                c1_sha: c1,
                c2_sha: c2,
            }
        }
    }

    #[test]
    fn undo_last_merge_reverts_latest_holds_with_zero_strikes_and_rejects_second_undo() {
        let mut f = RepoFixture::new();

        // Wrong expected_merge_id is Stale.
        assert_eq!(
            execute_undo_last_merge(&mut f.conn, &f.canonical, "G3", "M1", NOW).unwrap(),
            UndoLastOutcome::Stale
        );

        // Correct expected_merge_id reverts M2 cleanly on canonical main.
        let out =
            execute_undo_last_merge(&mut f.conn, &f.canonical, "G3", "M2", NOW + 1.0).unwrap();
        let UndoLastOutcome::Undone {
            revert_merge_id,
            undone_merge_id,
            card_id,
            old_main_sha,
            new_main_sha,
        } = out
        else {
            panic!("expected Undone, got {out:?}");
        };
        assert_eq!(undone_merge_id, "M2");
        assert_eq!(card_id, "C00002");
        assert_eq!(old_main_sha, f.c2_sha);
        assert_ne!(new_main_sha, f.c2_sha);
        assert_eq!(
            rev_parse_commit(&f.canonical, "refs/heads/main").as_deref(),
            Some(new_main_sha.as_str())
        );
        // feature_b.txt is gone while feature_a.txt remains.
        assert!(
            run_git(
                &f.canonical,
                true,
                &["cat-file", "-e", "refs/heads/main:feature_a.txt"]
            )
            .is_some()
        );
        assert!(
            run_git(
                &f.canonical,
                true,
                &["cat-file", "-e", "refs/heads/main:feature_b.txt"]
            )
            .is_none()
        );

        // C00002 is held with human_undo and 0 strikes; C00001 stays merged; lineage L2 is NOT held.
        let c2 = orch_store::read::get_card(&f.conn, "C00002")
            .unwrap()
            .unwrap();
        assert_eq!(c2.state, "held");
        assert_eq!(c2.hold_kind.as_deref(), Some("human_undo"));
        let l2 = orch_store::read::list_lineages(&f.conn, "R1", None)
            .unwrap()
            .into_iter()
            .find(|l| l.id == "L2")
            .unwrap();
        assert!(!l2.held);
        assert_eq!(l2.strikes, 0);

        // Revert merge row references M2.
        let revert_of: Option<String> = f
            .conn
            .query_row(
                "SELECT revert_of FROM merges WHERE id = ?1",
                [&revert_merge_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(revert_of.as_deref(), Some("M2"));

        // A second undo_last_merge on G3 (even naming M2 or M1) is Stale because only one step
        // can be undone via undo_last_merge.
        assert_eq!(
            execute_undo_last_merge(&mut f.conn, &f.canonical, "G3", "M2", NOW + 2.0).unwrap(),
            UndoLastOutcome::Stale
        );
        assert_eq!(
            execute_undo_last_merge(&mut f.conn, &f.canonical, "G3", "M1", NOW + 3.0).unwrap(),
            UndoLastOutcome::Stale
        );
    }

    #[test]
    fn undo_goal_reverts_all_merges_fast_forwards_landed_branch_and_resets_goal_phase() {
        let mut f = RepoFixture::new();

        // Land G3 on orch/G3 first and record the landing row.
        let landed = land(&LandingRequest {
            goal_id: "G3",
            canonical_repo: &f.canonical,
            source_repo: &f.source,
            default_branch: "main",
            target: LandingTarget::Branch,
            last_landed_branch_sha: None,
        })
        .unwrap();
        let LandingOutcome::Landed { ref_name, sha, .. } = landed else {
            panic!("expected branch landing, got {landed:?}");
        };
        assert_eq!(ref_name, "orch/G3");
        assert_eq!(sha, f.c2_sha);
        orch_store::write(&mut f.conn, |tx| {
            v4::insert_landing(
                tx,
                &NewLanding {
                    goal_id: "G3",
                    repo_id: "R1",
                    target: "branch",
                    branch: "orch/G3",
                    remote: None,
                    sha: Some(&sha),
                    state: "landed",
                    undo_of_merge_id: None,
                    now: NOW - 5.0,
                },
            )?;
            v4::set_goal_phase(tx, "G3", "landed", NOW - 5.0)
        })
        .unwrap();

        let out =
            execute_undo_goal(&mut f.conn, &f.canonical, Some(&f.source), "G3", NOW + 5.0).unwrap();
        let UndoGoalOutcome::Undone {
            revert_merge_ids,
            undone_merge_ids,
            held_card_ids,
            new_main_sha,
            reverted_branch,
            ..
        } = out
        else {
            panic!("expected Undone, got {out:?}");
        };
        assert_eq!(undone_merge_ids, vec!["M2", "M1"]);
        assert_eq!(revert_merge_ids.len(), 2);
        assert_eq!(held_card_ids, vec!["C00002", "C00001"]);
        assert_eq!(reverted_branch.as_deref(), Some("orch/G3"));

        // Both feature files are reverted on canonical main AND fast-forwarded onto source orch/G3.
        assert!(
            run_git(
                &f.canonical,
                true,
                &["cat-file", "-e", "refs/heads/main:feature_a.txt"]
            )
            .is_none()
        );
        assert!(
            run_git(
                &f.canonical,
                true,
                &["cat-file", "-e", "refs/heads/main:feature_b.txt"]
            )
            .is_none()
        );
        assert_eq!(
            rev_parse_commit(&f.source, "refs/heads/orch/G3").as_deref(),
            Some(new_main_sha.as_str())
        );
        // Fast-forward preserved the original landed commit in orch/G3 history (no reset).
        assert!(is_ancestor(&f.source, &f.c2_sha, &new_main_sha));
        assert!(is_ancestor(&f.source, &f.c1_sha, &new_main_sha));

        // Goal phase moved back to running and state back to active.
        let goal = orch_store::read::get_goal(&f.conn, "G3").unwrap().unwrap();
        assert_eq!(goal.state, "active");
        let meta = v4::get_goal_v4_meta(&f.conn, "G3").unwrap().unwrap();
        assert_eq!(meta.phase, "running");

        // Landings table kept the original 'landed' row and appended a new 'reverted' row.
        let landings = v4::list_landings(&f.conn, "G3").unwrap();
        assert_eq!(landings.len(), 2);
        assert_eq!(landings[0].state, "landed");
        assert_eq!(landings[1].state, "reverted");
        assert_eq!(landings[1].branch, "orch/G3");
        assert_eq!(landings[1].sha.as_deref(), Some(new_main_sha.as_str()));
        assert_eq!(landings[1].undo_of_merge_id.as_deref(), Some("M2"));

        // Running undo_goal again is Stale.
        assert_eq!(
            execute_undo_goal(&mut f.conn, &f.canonical, Some(&f.source), "G3", NOW + 6.0).unwrap(),
            UndoGoalOutcome::Stale
        );
    }

    #[test]
    fn undo_reports_conflict_cleanly_without_mutating_canonical_or_db() {
        let mut f = RepoFixture::new();

        // Add a conflicting commit on top of canonical main touching feature_b.txt.
        let work = f._tmp.path().join("conflict_work");
        git_ok(
            f._tmp.path(),
            &[
                "clone",
                "-q",
                f.canonical.to_str().unwrap(),
                work.to_str().unwrap(),
            ],
        );
        fs::write(work.join("feature_b.txt"), "conflict edit\n").unwrap();
        git_ok(&work, &["add", "."]);
        git_ok(&work, &["commit", "-q", "-m", "conflict"]);
        let head_before = git_ok(&work, &["rev-parse", "HEAD"]);
        git_ok(&work, &["push", "-q", "origin", "main"]);

        let out =
            execute_undo_last_merge(&mut f.conn, &f.canonical, "G3", "M2", NOW + 10.0).unwrap();
        assert_eq!(
            out,
            UndoLastOutcome::Conflict {
                merge_id: "M2".to_owned(),
                card_id: "C00002".to_owned(),
            }
        );
        // Canonical main and card state are untouched.
        assert_eq!(
            rev_parse_commit(&f.canonical, "refs/heads/main").as_deref(),
            Some(head_before.as_str())
        );
        let c2 = orch_store::read::get_card(&f.conn, "C00002")
            .unwrap()
            .unwrap();
        assert_eq!(c2.state, "merged");
    }
}
