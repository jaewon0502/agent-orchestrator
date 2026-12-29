//! Reversible goal and single-merge undo on canonical `main` (DESIGN.md §25.0, §25.6, §27.5,
//! §27.14, U32, U58).
//!
//! - `undo_last_merge` reverts the single newest landed ordinary merge of a goal (matching
//!   `expect.merge_id`), places only that card in `held` with `hold_kind = "human_undo"` and
//!   zero strikes, and rejects a second undo of the same merge as `Stale`. The landed target
//!   gets the revert commit only while it is exactly at canonical `main`; else it stays.
//! - `undo_goal` is only allowed for goals with `state == "done"` and `phase IN ("briefing",
//!   "landed")` (U58 / §25.0). It reverts all un-reverted landed ordinary merges of the goal in
//!   reverse merge order on canonical `main`, holds all reverted cards as `human_undo` with zero
//!   strikes, moves the goal back to `active`/`running`, and fast-forwards any previously landed
//!   target (`orch/<goal_id>` branch or default branch) with the same revert commits (never
//!   resetting or force-updating) while recording a new `reverted` row in `landings`.
//! - Write-ahead durability (§25.6): revert commits are prepared and checked in an isolated
//!   scratch tree, durable `status = 'committing'` merge rows carrying `(expected_old_sha,
//!   candidate_sha)` are committed to SQLite BEFORE updating canonical `refs/heads/main`, and
//!   `recover_pending_reverts` reconciles any interrupted `committing` row against canonical
//!   `main` on restart without producing duplicate reverts.
//! - The person's source repository gets the same care as in landing: undo reruns the Screen 0
//!   repository checks before each step that runs git in it, runs that git through landing's
//!   hardened runner, and never merges into a checked-out branch of a source whose config defines
//!   a filter driver, which the merge's checkout would run. The scratch tree and canonical are
//!   repositories the manager made, so undo's own runner serves them.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use orch_contract::ids::{Kind, parse_canonical_id};
use orch_contract::{
    Check, CheckScope, CommandSpec, EnvVar, MockBoundary, TOP_FOLDER, VerificationSpec,
};
use orch_store::v4::{self, NewLanding, NewRevertMerge};
use orch_store::work::issue_id;
use orch_store::write::{IdKind, kv_set};
use orch_store::{Connection, StoreError, read};
use serde::{Deserialize, Serialize};

use super::envcache::{Cache, Project};
use super::landing::{self, LandingError, rev_parse_commit, run_git};
use super::local;
use crate::criteria::{self, DoneCriterion};
use crate::events::Level;
use crate::gitops::CommitIdentity;
use crate::junit::{self, MAX_JUNIT_BYTES, PYTEST};
use crate::loopback::Stubs;
use crate::phase0::folder::{self, FolderGuard, Unfit};
use crate::phase0::seed;
use crate::stacks::{Stack, toolchain_env};
use crate::state::StatePaths;
use crate::uxview::briefing::refresh_landing;

const PENDING_GOAL_UNDO_KV_PREFIX: &str = "undo_goal_pending:";

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PendingGoalUndo {
    goal_id: String,
    repo_id: String,
    first_undone_merge_id: String,
    final_main_sha: String,
    landing_target: Option<String>,
    landing_branch: Option<String>,
    landing_full_ref: Option<String>,
    landing_source_repo: Option<String>,
    #[serde(default)]
    landing_old_sha: Option<String>,
    #[serde(default)]
    goal_restored: bool,
    /// Only the last merge is undone: the rest of the goal stays landed.
    #[serde(default)]
    last_merge_only: bool,
}

impl PendingGoalUndo {
    /// What is to be done once the reverts of `targets` are on canonical `main` as `final_main`.
    fn new(
        targets: &[UndoTarget],
        final_main: &str,
        landed: Option<&PreparedSourceLanding>,
    ) -> Self {
        Self {
            goal_id: targets[0].goal_id.clone(),
            repo_id: targets[0].repo_id.clone(),
            first_undone_merge_id: targets[0].merge_id.clone(),
            final_main_sha: final_main.to_owned(),
            landing_target: landed.map(|p| p.target.clone()),
            landing_branch: landed.map(|p| p.branch.clone()),
            landing_full_ref: landed.map(|p| p.full_ref.clone()),
            landing_source_repo: landed.and_then(|p| p.source_canon.to_str().map(str::to_owned)),
            landing_old_sha: landed.map(|p| p.old_sha.clone()),
            goal_restored: false,
            last_merge_only: false,
        }
    }

    /// The state of the landing row that names the undone merge.
    fn landing_state(&self) -> &'static str {
        if self.last_merge_only {
            "landed"
        } else {
            "reverted"
        }
    }

    /// Record that the landed target is on the reverts now.
    fn record_landing(&self, tx: &orch_store::Transaction<'_>, now: f64) -> Result<(), StoreError> {
        let (Some(target), Some(branch)) = (&self.landing_target, &self.landing_branch) else {
            return Ok(());
        };
        v4::insert_landing(
            tx,
            &NewLanding {
                goal_id: &self.goal_id,
                repo_id: &self.repo_id,
                target,
                branch,
                remote: None,
                sha: Some(&self.final_main_sha),
                state: self.landing_state(),
                undo_of_merge_id: Some(&self.first_undone_merge_id),
                now,
            },
        )?;
        refresh_landing(tx, &self.goal_id)?;
        Ok(())
    }
}

fn pending_goal_undo_key(goal_id: &str) -> String {
    format!("{PENDING_GOAL_UNDO_KV_PREFIX}{goal_id}")
}

/// One landed ordinary merge eligible to be reverted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoTarget {
    pub merge_id: String,
    pub repo_id: String,
    pub goal_id: String,
    pub card_id: String,
    pub commit_sha: String,
}

/// Scope of deterministic checks to run on a prepared revert tree (DESIGN.md §25.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevertCheckScope {
    /// Reverting restored the exact tree from before the reverted merge(s).
    TreeUnchanged,
    /// Subsequent merges changed the tree, so full deterministic checks apply.
    TreeChanged,
}

#[derive(Clone, Debug)]
struct UndoCheckItem {
    check_id: String,
    is_full_only: bool,
    kind: UndoCheckKind,
}

#[derive(Clone, Debug)]
enum UndoCheckKind {
    JUnit {
        criterion: DoneCriterion,
        display: String,
    },
    SmokeCli {
        command: CommandSpec,
        stdin: Option<String>,
        expect_exit: i64,
        stdout_contains: Vec<String>,
        stdout_json_keys: Vec<String>,
    },
    Guardrail {
        command: CommandSpec,
    },
    /// Required check kind or malformed specification that cannot be verified locally; always fails
    /// closed rather than silently passing.
    Unsupported,
}

/// Configured deterministic verification commands loaded from `repo_profiles.verification`
/// (DESIGN.md §27.8) or `kv("repo:<id>:full_test")` for verifying revert / human-fix trees.
#[derive(Clone, Debug)]
pub struct ConfiguredUndoChecks {
    checks: Vec<UndoCheckItem>,
    /// Where the packages of the repository are; none for a database in memory.
    cache: Option<Cache>,
    /// The services the checks do not call.
    mocks: Vec<MockBoundary>,
}

impl ConfiguredUndoChecks {
    /// Run the deterministic checks matching `scope` inside `worktree`.
    ///
    /// - `TreeUnchanged`: runs non-`Full` deterministic checks (falling back to all checks if
    ///   every configured check is marked `Full`, so at least one check always executes).
    /// - `TreeChanged`: runs every configured deterministic check (including `Full`).
    ///
    /// # Errors
    /// Returns [`UndoError`] only on I/O or invalid configuration; command failures, unmet check
    /// assertions, unsupported required check kinds, or timeouts return `Ok(false)`.
    pub fn run(&self, worktree: &Path, scope: RevertCheckScope) -> Result<bool, UndoError> {
        Ok(self
            .first_failure(worktree, scope, &AtomicBool::new(false))?
            .is_none())
    }

    /// As [`Self::run`], naming the first check that did not pass. Once `cancel` is set, the
    /// running command and its process group are ended and no further check starts.
    pub(crate) fn first_failure(
        &self,
        worktree: &Path,
        scope: RevertCheckScope,
        cancel: &AtomicBool,
    ) -> Result<Option<String>, UndoError> {
        let selected: Vec<&UndoCheckItem> = match scope {
            RevertCheckScope::TreeChanged => self.checks.iter().collect(),
            RevertCheckScope::TreeUnchanged => {
                let fast: Vec<&UndoCheckItem> =
                    self.checks.iter().filter(|c| !c.is_full_only).collect();
                if fast.is_empty() {
                    self.checks.iter().collect()
                } else {
                    fast
                }
            }
        };
        if selected.is_empty() {
            return Ok(Some(FULL_TEST.to_owned()));
        }
        let project = self.cache.as_ref().map(|c| c.project(worktree));
        let Ok(stubs) = Stubs::start(&self.mocks, worktree) else {
            return Ok(Some(selected[0].check_id.clone()));
        };
        let project = project.unwrap_or_default().with_stubs(&stubs);
        if project.attach(worktree).is_err() {
            return Ok(Some(selected[0].check_id.clone()));
        }
        for item in selected {
            if !run_undo_check_item(worktree, &project, item, cancel)? {
                return Ok(Some(item.check_id.clone()));
            }
        }
        Ok(None)
    }
}

/// The id of the check `kv("repo:<id>:full_test")` defines.
pub(crate) const FULL_TEST: &str = "full_test";

/// Load the repository's configured deterministic checks for undo / human-workspace verification.
///
/// Returns `Ok(None)` when neither `repo_profiles.verification` nor `kv("repo:<id>:full_test")`
/// defines a deterministic check so callers can fail closed (DESIGN.md §25.6).
///
/// # Errors
/// Returns [`UndoError`] on invalid `repo_id` or SQLite errors.
pub fn load_configured_undo_checks(
    conn: &Connection,
    repo_id: &str,
) -> Result<Option<ConfiguredUndoChecks>, UndoError> {
    parse_canonical_id(repo_id, Some(Kind::Repo))
        .map_err(|_| UndoError::Invalid("invalid repo_id"))?;
    let mut checks = Vec::new();
    let mut has_profile_verification = false;
    if orch_store::user_version(conn)? >= 4
        && let Some(profile) = v4::get_repo_profile(conn, repo_id)?
    {
        has_profile_verification = !profile.verification.is_null();
        if let Ok(spec) = serde_json::from_value::<VerificationSpec>(profile.verification) {
            let full_ids: HashSet<&str> = spec.full_test.iter().map(String::as_str).collect();
            let mut seen_ids: HashSet<String> = HashSet::new();
            for check in spec.checks {
                match check {
                    Check::JUnitCheck(j) => {
                        seen_ids.insert(j.check_id.clone());
                        let is_full_only =
                            j.scope == CheckScope::Full || full_ids.contains(j.check_id.as_str());
                        // Undo runs a check at the top.
                        let kind = if j.argv.is_empty() || j.cwd != TOP_FOLDER {
                            UndoCheckKind::Unsupported
                        } else {
                            UndoCheckKind::JUnit {
                                criterion: DoneCriterion {
                                    runner: j.runner,
                                    argv: j.argv,
                                    expect: j.expect,
                                },
                                display: j.check_id.clone(),
                            }
                        };
                        checks.push(UndoCheckItem {
                            check_id: j.check_id,
                            is_full_only,
                            kind,
                        });
                    }
                    Check::SmokeCliCheck(s) => {
                        seen_ids.insert(s.check_id.clone());
                        let is_full_only = full_ids.contains(s.check_id.as_str());
                        let kind = if s.command.argv.is_empty() {
                            UndoCheckKind::Unsupported
                        } else {
                            UndoCheckKind::SmokeCli {
                                command: s.command,
                                stdin: s.stdin,
                                expect_exit: s.expect_exit,
                                stdout_contains: s.stdout_contains,
                                stdout_json_keys: s.stdout_json_keys,
                            }
                        };
                        checks.push(UndoCheckItem {
                            check_id: s.check_id,
                            is_full_only,
                            kind,
                        });
                    }
                    Check::GuardrailCheck(g) => {
                        seen_ids.insert(g.check_id.clone());
                        let is_full_only = full_ids.contains(g.check_id.as_str());
                        let kind = if g.command.argv.is_empty() {
                            UndoCheckKind::Unsupported
                        } else {
                            UndoCheckKind::Guardrail { command: g.command }
                        };
                        checks.push(UndoCheckItem {
                            check_id: g.check_id,
                            is_full_only,
                            kind,
                        });
                    }
                    Check::ArtifactCheck(a) => {
                        seen_ids.insert(a.check_id.clone());
                        let is_full_only = full_ids.contains(a.check_id.as_str());
                        checks.push(UndoCheckItem {
                            check_id: a.check_id,
                            is_full_only,
                            kind: UndoCheckKind::Unsupported,
                        });
                    }
                    Check::SmokeHttpCheck(h) => {
                        seen_ids.insert(h.check_id.clone());
                        let is_full_only = full_ids.contains(h.check_id.as_str());
                        checks.push(UndoCheckItem {
                            check_id: h.check_id,
                            is_full_only,
                            kind: UndoCheckKind::Unsupported,
                        });
                    }
                    // A lower score is what undoing an improvement means, and no fault.
                    Check::MetricCheck(_) => {}
                    _ => {
                        checks.push(UndoCheckItem {
                            check_id: "unknown".to_owned(),
                            is_full_only: false,
                            kind: UndoCheckKind::Unsupported,
                        });
                    }
                }
            }
            for id in &spec.full_test {
                if !id.trim().is_empty() && !seen_ids.contains(id.as_str()) {
                    checks.push(UndoCheckItem {
                        check_id: id.clone(),
                        is_full_only: true,
                        kind: UndoCheckKind::Unsupported,
                    });
                }
            }
            if !spec.seed_check.trim().is_empty() && !seen_ids.contains(spec.seed_check.as_str()) {
                checks.push(UndoCheckItem {
                    check_id: spec.seed_check,
                    is_full_only: false,
                    kind: UndoCheckKind::Unsupported,
                });
            }
            for id in &spec.m1_checks {
                if !id.trim().is_empty() && !seen_ids.contains(id.as_str()) {
                    checks.push(UndoCheckItem {
                        check_id: id.clone(),
                        is_full_only: false,
                        kind: UndoCheckKind::Unsupported,
                    });
                }
            }
        }
    }
    if checks.is_empty()
        && !has_profile_verification
        && let Some(val) = read::kv_get(conn, &format!("repo:{repo_id}:full_test"))?
        && let Ok(criterion) = super::codec::criterion(&val)
        && !criterion.argv.is_empty()
    {
        checks.push(UndoCheckItem {
            check_id: FULL_TEST.to_owned(),
            is_full_only: false,
            kind: UndoCheckKind::JUnit {
                criterion,
                display: FULL_TEST.to_owned(),
            },
        });
    }
    if checks.is_empty() {
        Ok(None)
    } else {
        let root = conn.path().and_then(|db| Path::new(db).parent());
        Ok(Some(ConfiguredUndoChecks {
            checks,
            cache: root.map(|root| Cache::of(&StatePaths::new(root))),
            mocks: crate::loopback::mocks(conn, repo_id)?,
        }))
    }
}

fn safe_worktree_subdir(worktree: &Path, cwd: &str) -> Option<PathBuf> {
    let trimmed = cwd.trim();
    if trimmed.is_empty() || trimmed == "." {
        return Some(worktree.to_path_buf());
    }
    let rel = Path::new(trimmed);
    if rel.is_absolute() {
        return None;
    }
    let mut out = worktree.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => out.push(seg),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    let wt_canon = std::fs::canonicalize(worktree).ok()?;
    let out_canon = std::fs::canonicalize(&out).ok()?;
    if out_canon.starts_with(&wt_canon) && out_canon.is_dir() {
        Some(out_canon)
    } else {
        None
    }
}

const MAX_UNDO_CHECK_CAPTURE_BYTES: usize = 256 * 1024;

#[cfg(unix)]
fn new_check_session(cmd: &mut Command) {
    // SAFETY: `setsid` is async-signal-safe and touches no parent memory.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(unix)]
fn kill_check_group(pid: u32) {
    if let Ok(pgid) = libc::pid_t::try_from(pid) {
        // SAFETY: `cmd` was spawned in its own session via `setsid`, so `pgid == pid`.
        unsafe {
            libc::killpg(pgid, libc::SIGKILL);
        }
    }
}

#[derive(Default)]
struct CapturedPipe {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    truncated: bool,
}

impl CapturedPipe {
    fn push(&mut self, bytes: &[u8], limit: usize, keep_tail: bool) {
        if self.head.len() < limit {
            let keep = (limit - self.head.len()).min(bytes.len());
            self.head.extend_from_slice(&bytes[..keep]);
            if keep < bytes.len() {
                self.truncated = true;
            }
        } else if !bytes.is_empty() {
            self.truncated = true;
        }
        if keep_tail && limit > 0 {
            if bytes.len() >= limit {
                self.tail.clear();
                self.tail.extend(&bytes[bytes.len() - limit..]);
            } else {
                let overflow = self
                    .tail
                    .len()
                    .saturating_add(bytes.len())
                    .saturating_sub(limit);
                if overflow > 0 {
                    self.tail.drain(..overflow);
                }
                self.tail.extend(bytes);
            }
        }
    }

    fn tail_bytes(&self) -> Vec<u8> {
        let (a, b) = self.tail.as_slices();
        let mut out = Vec::with_capacity(a.len() + b.len());
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        out
    }
}

fn read_bounded_into(
    pipe: Option<impl Read>,
    limit: usize,
    keep_tail: bool,
    out: &Mutex<CapturedPipe>,
) {
    let Some(mut reader) = pipe else {
        return;
    };
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if let Ok(mut guard) = out.lock() {
                    guard.push(&chunk[..n], limit, keep_tail);
                }
            }
        }
    }
}

struct UndoCommandOutput {
    exit_code: i64,
    stdout: Vec<u8>,
    stdout_tail: Vec<u8>,
    stdout_truncated: bool,
    stderr_tail: Vec<u8>,
}

fn run_undo_check_command(
    worktree: &Path,
    project: &Project,
    command: &CommandSpec,
    stdin: Option<&str>,
    cancel: &AtomicBool,
) -> Option<UndoCommandOutput> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let (prog, args) = command.argv.split_first()?;
    if prog.trim().is_empty() || command.argv.iter().any(|a| a.contains('\0')) {
        return None;
    }
    let dir = safe_worktree_subdir(worktree, &command.cwd)?;
    let path_env = std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
    let mut process = Command::new(project.program(prog));
    process
        .args(args)
        .current_dir(&dir)
        .env_clear()
        .env("LC_ALL", "C")
        .envs(toolchain_env())
        .envs(project.vars(&path_env))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin.is_some() {
        process.stdin(Stdio::piped());
    } else {
        process.stdin(Stdio::null());
    }
    for env in &command.env {
        if !env.name.is_empty()
            && !env.name.contains('=')
            && !env.name.contains('\0')
            && !env.value.contains('\0')
        {
            process.env(&env.name, &env.value);
        }
    }
    #[cfg(unix)]
    new_check_session(&mut process);

    let mut child = process.spawn().ok()?;
    let child_pid = child.id();
    if let Some(input) = stdin.map(str::to_owned)
        && let Some(mut child_stdin) = child.stdin.take()
    {
        std::thread::spawn(move || {
            let _ = child_stdin.write_all(input.as_bytes());
        });
    } else {
        drop(child.stdin.take());
    }

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_buf = Arc::new(Mutex::new(CapturedPipe::default()));
    let stderr_buf = Arc::new(Mutex::new(CapturedPipe::default()));
    let (out_done_tx, out_done_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let (err_done_tx, err_done_rx) = std::sync::mpsc::sync_channel::<()>(1);
    {
        let buf = Arc::clone(&stdout_buf);
        std::thread::spawn(move || {
            read_bounded_into(stdout_pipe, MAX_UNDO_CHECK_CAPTURE_BYTES, true, &buf);
            let _ = out_done_tx.send(());
        });
    }
    {
        let buf = Arc::clone(&stderr_buf);
        std::thread::spawn(move || {
            read_bounded_into(stderr_pipe, MAX_UNDO_CHECK_CAPTURE_BYTES, true, &buf);
            let _ = err_done_tx.send(());
        });
    }

    let timeout = Duration::from_secs(command.timeout_s.clamp(1, 300));
    let deadline = Instant::now() + timeout;
    // The leader is reaped only at the end: until then its id cannot be another group's.
    let exited = loop {
        match local::child_exited(child_pid) {
            Ok(false) if Instant::now() < deadline && !cancel.load(Ordering::Relaxed) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            found => break found.unwrap_or(false),
        }
    };
    let grace = if exited {
        (Instant::now() + Duration::from_millis(200)).min(deadline)
    } else {
        Instant::now()
    };
    let closed = [&out_done_rx, &err_done_rx].map(|done| {
        done.recv_timeout(grace.saturating_duration_since(Instant::now()))
            .is_ok()
    });
    if !exited || closed != [true; 2] {
        // Also what the command left behind that holds stdout or stderr open.
        #[cfg(unix)]
        kill_check_group(child_pid);
        for (done, closed) in [&out_done_rx, &err_done_rx].into_iter().zip(closed) {
            if !closed {
                let _ = done.recv_timeout(Duration::from_millis(200));
            }
        }
    }
    let status = child.wait().ok().filter(|_| exited);

    let status = status?;
    let code = status.code()?;
    let (stdout, stdout_tail, stdout_truncated) = stdout_buf
        .lock()
        .map(|g| (g.head.clone(), g.tail_bytes(), g.truncated))
        .unwrap_or_default();
    let stderr_tail = stderr_buf
        .lock()
        .map(|g| g.tail_bytes())
        .unwrap_or_default();
    Some(UndoCommandOutput {
        exit_code: i64::from(code),
        stdout,
        stdout_tail,
        stdout_truncated,
        stderr_tail,
    })
}

fn create_junit_temp_dir() -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("orch-undo-junit-");
    #[cfg(unix)]
    builder.permissions(std::fs::Permissions::from_mode(0o700));
    builder.tempdir()
}

fn read_junit_report_file(path: &Path) -> Option<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_JUNIT_BYTES as u64 {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut data = Vec::new();
    let cap = (MAX_JUNIT_BYTES as u64).saturating_add(1);
    file.take(cap).read_to_end(&mut data).ok()?;
    if data.len() > MAX_JUNIT_BYTES {
        return None;
    }
    Some(data)
}

fn run_undo_junit_check(
    worktree: &Path,
    project: &Project,
    criterion: &DoneCriterion,
    display: &str,
    cancel: &AtomicBool,
) -> bool {
    if Stack::of(&criterion.runner).is_some_and(|s| s != Stack::Pytest) {
        let run = local::run_in_worktree(worktree, project, criterion, &|| {
            cancel.load(Ordering::Relaxed)
        });
        return run.is_ok_and(|run| {
            criteria::evaluate(criterion, Some(&run.report), &[], Some(run.exit.into())).passed
        });
    }
    let Ok(junit_dir) = create_junit_temp_dir() else {
        return false;
    };
    let Some(dir_str) = junit_dir.path().to_str() else {
        return false;
    };
    let Some(junit_path) = criteria::random_junit_path(dir_str) else {
        return false;
    };
    let Ok(plan) = criteria::inject_junit(criterion, &junit_path) else {
        return false;
    };
    let command = CommandSpec {
        argv: plan.argv,
        cwd: ".".to_owned(),
        env: plan
            .env
            .into_iter()
            .map(|(name, value)| EnvVar { name, value })
            .collect(),
        timeout_s: 300,
        display: display.to_owned(),
    };
    let Some(out) = run_undo_check_command(worktree, project, &command, None, cancel) else {
        return false;
    };
    let Some(bytes) = read_junit_report_file(Path::new(&plan.junit_path)) else {
        return false;
    };
    let Ok(mut report) = junit::parse_junit(&bytes, Some(plan.runner), MAX_JUNIT_BYTES) else {
        return false;
    };
    if plan.runner == PYTEST {
        let head_text = String::from_utf8_lossy(&out.stdout);
        if junit::pytest_output_problem(&report, &head_text).is_some() {
            return false;
        }
        let mut deselected = junit::pytest_deselected(&head_text);
        if out.stdout_truncated {
            let tail_text = String::from_utf8_lossy(&out.stdout_tail);
            if junit::pytest_output_problem(&report, &tail_text).is_some() {
                return false;
            }
            deselected = deselected.max(junit::pytest_deselected(&tail_text));
        }
        report.deselected = deselected;
    }
    criteria::evaluate(criterion, Some(&report), &[], Some(out.exit_code)).passed
}

/// The seed check of a design that is about to be prepared (§25.3 step 4), run the same way as
/// the checks of a revert, and the lines it printed last. A check of a kind this machine cannot
/// run fails, and so does one that `cancel` ended.
pub(super) fn run_seed_check(
    worktree: &Path,
    project: &Project,
    spec: &VerificationSpec,
    cancel: &AtomicBool,
) -> (bool, Vec<String>) {
    let smoke = spec.checks.iter().find_map(|c| match c {
        Check::SmokeCliCheck(s) if s.check_id == spec.seed_check => Some(s),
        _ => None,
    });
    let ran = smoke.and_then(|s| {
        let stdin = s.stdin.as_deref();
        let out = run_undo_check_command(worktree, project, &s.command, stdin, cancel)?;
        Some((s, out))
    });
    let Some((s, out)) = ran else {
        return (false, Vec::new());
    };
    let passed = smoke_passed(&out, s.expect_exit, &s.stdout_contains, &s.stdout_json_keys);
    let printed = [&out.stdout_tail, &out.stderr_tail]
        .into_iter()
        .flat_map(|t| {
            let text = String::from_utf8_lossy(t);
            text.lines().map(str::to_owned).collect::<Vec<_>>()
        })
        .collect();
    (passed, printed)
}

fn smoke_passed(
    out: &UndoCommandOutput,
    expect_exit: i64,
    stdout_contains: &[String],
    stdout_json_keys: &[String],
) -> bool {
    if out.exit_code != expect_exit {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    if stdout_contains.iter().any(|n| !text.contains(n.as_str())) {
        return false;
    }
    if stdout_json_keys.is_empty() {
        return true;
    }
    if out.stdout_truncated {
        return false;
    }
    match serde_json::from_slice::<serde_json::Value>(&out.stdout) {
        Ok(serde_json::Value::Object(map)) => stdout_json_keys
            .iter()
            .all(|k| map.contains_key(k.as_str())),
        _ => false,
    }
}

fn run_undo_check_item(
    worktree: &Path,
    project: &Project,
    item: &UndoCheckItem,
    cancel: &AtomicBool,
) -> Result<bool, UndoError> {
    match &item.kind {
        UndoCheckKind::JUnit { criterion, display } => Ok(run_undo_junit_check(
            worktree, project, criterion, display, cancel,
        )),
        UndoCheckKind::SmokeCli {
            command,
            stdin,
            expect_exit,
            stdout_contains,
            stdout_json_keys,
        } => {
            let stdin = stdin.as_deref();
            let out = run_undo_check_command(worktree, project, command, stdin, cancel);
            Ok(out.is_some_and(|out| {
                smoke_passed(&out, *expect_exit, stdout_contains, stdout_json_keys)
            }))
        }
        UndoCheckKind::Guardrail { command } => {
            let Some(out) = run_undo_check_command(worktree, project, command, None, cancel) else {
                return Ok(false);
            };
            Ok(out.exit_code == 0)
        }
        UndoCheckKind::Unsupported => Ok(false),
    }
}

/// Why a landed source branch/target cannot be safely updated during `undo_goal`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LandingBlockReason {
    SourceRepoMissing,
    /// orch may not write there, and what exactly is wrong.
    InvalidRepository(&'static str),
    /// `step` got no answer from git or the disk (`why`), or git ended with an error that is none,
    /// so nobody knows whether the target can take the undo. A later try may.
    NoAnswer {
        step: &'static str,
        why: &'static str,
    },
    SymbolicRef,
    BranchCheckedOut,
    DirtyWorktree,
    BranchMissing,
    BranchDiverged,
    NotFastForward,
    GitFailed,
    /// An earlier undo of the goal has yet to reach the landed target.
    EarlierUndoWaits,
    /// Canonical `main` holds work of another goal that the landed target does not have.
    OtherWorkNotLanded,
}

impl LandingBlockReason {
    /// The person deleted the landed branch, or took it somewhere else.
    fn moved_on(self) -> bool {
        matches!(
            self,
            Self::SymbolicRef | Self::BranchMissing | Self::BranchDiverged
        )
    }
}

impl From<Unfit> for LandingBlockReason {
    fn from(unfit: Unfit) -> Self {
        match unfit {
            Unfit::Gone(_) => Self::SourceRepoMissing,
            Unfit::NotAllowed(why) => Self::InvalidRepository(why),
            Unfit::NoAnswer { step, why } => Self::NoAnswer { step, why },
        }
    }
}

impl From<LandingError> for LandingBlockReason {
    fn from(error: LandingError) -> Self {
        match error {
            LandingError::InvalidRepository(why) => Self::InvalidRepository(why),
            LandingError::NoAnswer { step, why } => Self::NoAnswer { step, why },
            LandingError::GitFailed(_) => Self::GitFailed,
            LandingError::InvalidDefaultBranch
            | LandingError::InvalidGoalId
            | LandingError::UnsupportedTarget => {
                Self::InvalidRepository("git does not take the name of the landed branch")
            }
        }
    }
}

/// Summary of pending `committing` revert rows reconciled on restart.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RecoveredReverts {
    /// Revert merge IDs already present on canonical `main`, finalized to `merged`.
    pub finalized_merge_ids: Vec<String>,
    /// Revert merge IDs absent from canonical `main`, marked `failed`.
    pub abandoned_merge_ids: Vec<String>,
    /// The goals of the finalized ones, each with its last revert.
    pub settled_goals: BTreeMap<String, String>,
    /// The goals of the abandoned ones, each with the first merge that was to be undone.
    pub abandoned_goals: BTreeMap<String, String>,
    /// Goal IDs whose previously landed source branch was verified or safely fast-forwarded to the
    /// revert commit and recorded as `reverted` in `landings`.
    pub synced_landing_goals: Vec<String>,
    /// Goal IDs whose undo waits for no landed branch any more: there is none, or the person moved
    /// it on.
    pub unlanded_goals: Vec<String>,
    /// Goal IDs whose canonical revert succeeded but whose previously landed source target could
    /// not yet be synced; their pending recovery intent stays recorded so recovery can retry.
    /// Also those with a revert that nobody could look for on canonical `main`.
    pub blocked_landing_sync_goals: Vec<(String, LandingBlockReason)>,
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
    /// Canonical `main` is on a commit the manager did not put there. A revert on top of it
    /// would take it along, so nothing is undone.
    MainMoved,
    ChecksFailed,
    Conflict {
        merge_id: String,
        card_id: String,
    },
    /// As [`UndoGoalOutcome::LandingBlocked`].
    LandingBlocked {
        branch: String,
        reason: LandingBlockReason,
    },
    /// The merge is undone on canonical `main`, but the landed target did not move; recovery
    /// brings it there.
    LandingSyncFailed {
        revert_merge_id: String,
        card_id: String,
        branch: String,
        reason: LandingBlockReason,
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
    /// As [`UndoLastOutcome::MainMoved`].
    MainMoved,
    ChecksFailed,
    /// Pre-check blocked updating the previously landed target before mutating canonical `main` or
    /// the database; the goal remains untouched and retryable once cleared.
    LandingBlocked {
        branch: String,
        reason: LandingBlockReason,
    },
    /// Canonical `main` and DB revert rows committed, but fast-forwarding the landed source target
    /// failed mid-flight; no `reverted` landing row was recorded so syncing can be retried.
    LandingSyncFailed {
        revert_merge_ids: Vec<String>,
        undone_merge_ids: Vec<String>,
        held_card_ids: Vec<String>,
        old_main_sha: String,
        new_main_sha: String,
        branch: String,
        reason: LandingBlockReason,
    },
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
    /// Nobody knows yet whether canonical `main` has the undo. [`recover_pending_reverts`] finds
    /// out.
    Unsettled,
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

/// Log why undos of `repo_id` wait: each of `waits` that was not among those `told` last, which
/// `waits` then takes the place of.
pub(super) fn tell_waits(
    conn: &mut Connection,
    repo_id: &str,
    told: &mut Vec<(String, LandingBlockReason)>,
    waits: Vec<(String, LandingBlockReason)>,
    now: f64,
) -> Result<(), StoreError> {
    let new: Vec<_> = waits.iter().filter(|wait| !told.contains(wait)).collect();
    if !new.is_empty() {
        orch_store::write(conn, |tx| {
            for (goal_id, reason) in new {
                let state = read::get_goal(tx, goal_id)?.map(|goal| goal.state);
                let reason = format!("an undo waits: {reason:?}");
                super::engine::event(
                    tx,
                    "goal_state",
                    Level::Warn,
                    &[("goal", goal_id), ("repo", repo_id)],
                    serde_json::json!({"state": state, "reason": reason}),
                    now,
                )?;
            }
            Ok(())
        })?;
    }
    *told = waits;
    Ok(())
}

#[derive(Clone, Debug)]
struct ActiveLanding {
    target: String,
    branch: String,
    sha: Option<String>,
}

struct PreparedSourceLanding {
    source_canon: PathBuf,
    target: String,
    branch: String,
    full_ref: String,
    old_sha: String,
    checked_out_main: bool,
}

struct RevertStep {
    old_sha: String,
    new_sha: String,
}

struct PreparedRevert {
    _tmp: tempfile::TempDir,
    scratch: PathBuf,
    initial_main: String,
    final_main: String,
    steps: Vec<RevertStep>,
    check_scope: RevertCheckScope,
}

enum PrepareResult {
    Ready(PreparedRevert),
    Conflict { merge_id: String, card_id: String },
    CasMismatch,
    MainMoved,
}

/// Reconcile any `status = 'committing'` revert rows left by an interrupted process or DB write
/// error against canonical `refs/heads/main`.
///
/// - If a `committing` revert's `candidate_sha` is already reachable from canonical `main`,
///   finalize it to `status = 'merged'` and hold its card as `human_undo` without creating any
///   duplicate revert commit.
/// - If git gives no answer to that, or ends with an error, leave the row `committing` for the
///   next time, and with it the intent of its goal.
/// - Otherwise, mark the `committing` row `status = 'failed'` so undo can be cleanly retried.
///
/// A pending goal undo syncs its landed source target only while the source passes `guard`'s
/// Screen 0 repository checks; otherwise it stays pending, blocked as an invalid repository.
///
/// # Errors
/// Returns [`UndoError`] on invalid `now`, schema < 4, git errors, or SQLite errors.
pub fn recover_pending_reverts(
    conn: &mut Connection,
    repo_id: &str,
    canonical_repo: &Path,
    guard: &FolderGuard,
    now: f64,
) -> Result<RecoveredReverts, UndoError> {
    parse_canonical_id(repo_id, Some(Kind::Repo))
        .map_err(|_| UndoError::Invalid("invalid repo_id"))?;
    if !now.is_finite() {
        return Err(UndoError::Invalid("now must be finite"));
    }
    if orch_store::user_version(conn)? < 4 {
        return Err(UndoError::Invalid("undo requires schema version 4"));
    }
    let stored_canonical: Option<String> = {
        let mut stmt = conn
            .prepare("SELECT canonical_path FROM repos WHERE id = ?1")
            .map_err(StoreError::Sqlite)?;
        let mut rows = stmt.query([repo_id]).map_err(StoreError::Sqlite)?;
        match rows.next().map_err(StoreError::Sqlite)? {
            Some(row) => Some(row.get(0).map_err(StoreError::Sqlite)?),
            None => None,
        }
    };
    let Some(stored_canonical) = stored_canonical else {
        return Err(UndoError::Invalid("unknown repo_id"));
    };
    let expected_path = std::fs::canonicalize(&stored_canonical)
        .unwrap_or_else(|_| PathBuf::from(&stored_canonical));
    let actual_path =
        std::fs::canonicalize(canonical_repo).unwrap_or_else(|_| canonical_repo.to_path_buf());
    if expected_path != actual_path {
        return Err(UndoError::Invalid(
            "canonical_repo does not match repo_id canonical_path",
        ));
    }
    let pending: Vec<(String, String, Option<String>, String, String)> = {
        let mut stmt = conn
            .prepare(
                "SELECT m.id, m.card_id, m.candidate_sha, c.goal_id, m.revert_of \
                 FROM merges m JOIN cards c ON c.id = m.card_id \
                 WHERE m.repo_id = ?1 AND m.revert_of IS NOT NULL AND m.status = 'committing' \
                 ORDER BY m.enqueued_at ASC, m.rowid ASC",
            )
            .map_err(StoreError::Sqlite)?;
        let rows = stmt
            .query_map([repo_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .map_err(StoreError::Sqlite)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::Sqlite)?
    };
    let pending_goal_undos: Vec<(String, PendingGoalUndo)> = {
        let pattern = format!("{PENDING_GOAL_UNDO_KV_PREFIX}%");
        let mut stmt = conn
            .prepare("SELECT key, value FROM kv WHERE key LIKE ?1 ORDER BY key ASC")
            .map_err(StoreError::Sqlite)?;
        let rows = stmt
            .query_map([pattern], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(StoreError::Sqlite)?;
        let mut intents = Vec::new();
        for row in rows {
            let (key, raw) = row.map_err(StoreError::Sqlite)?;
            if let Ok(intent) = serde_json::from_str::<PendingGoalUndo>(&raw)
                && intent.repo_id == repo_id
            {
                intents.push((key, intent));
            }
        }
        intents
    };
    if pending.is_empty() && pending_goal_undos.is_empty() {
        return Ok(RecoveredReverts::default());
    }
    let main_sha = rev_parse_commit(canonical_repo, "refs/heads/main")
        .ok_or(UndoError::GitFailed("canonical refs/heads/main missing"))?;

    let mut to_finalize = Vec::new();
    let mut to_abandon = Vec::new();
    let mut unanswered = BTreeMap::new();
    for (merge_id, card_id, candidate_sha, goal_id, undone) in pending {
        let on_main = match candidate_sha.as_deref().filter(|sha| is_hex_sha(sha)) {
            Some(sha) => landing::holds(canonical_repo, sha, &main_sha),
            None => Ok(false),
        };
        match on_main {
            Ok(true) => to_finalize.push((merge_id, card_id, goal_id)),
            Ok(false) => to_abandon.push((merge_id, goal_id, undone)),
            // Nobody knows yet, and a `failed` row of an undo that main has is never read again.
            Err(error) => {
                unanswered.insert(goal_id, LandingBlockReason::from(error));
            }
        }
    }

    // The rows of one goal are settled together. A card that is held for the undo can be sent back
    // to work, which opens the goal again.
    to_finalize.retain(|(_, _, goal)| !unanswered.contains_key(goal));
    to_abandon.retain(|(_, goal, _)| !unanswered.contains_key(goal));

    enum LandingRecovery {
        NoLanding,
        Synced,
        Blocked(LandingBlockReason),
    }

    let mut goal_undos_to_finalize = Vec::new();
    let mut goal_undo_keys_to_clear = Vec::new();
    let mut recovered = RecoveredReverts::default();
    for (key, intent) in pending_goal_undos {
        // The card of such a row still counts as merged. A goal opened again beside it would be
        // finished again, and without the intent nothing opens it once the row is settled.
        if unanswered.contains_key(&intent.goal_id) {
            continue;
        }
        let on_main = is_hex_sha(&intent.final_main_sha)
            && match landing::holds(canonical_repo, &intent.final_main_sha, &main_sha) {
                Ok(held) => held,
                // Nobody knows yet, and a `no` would drop the intent.
                Err(error) => {
                    let waits = (intent.goal_id, error.into());
                    recovered.blocked_landing_sync_goals.push(waits);
                    continue;
                }
            };
        if on_main {
            // The goal was landed anew on top of the reverts: that is its last landing.
            let landed_since = match active_landing_for_goal(conn, &intent.goal_id)?
                .and_then(|landed| landed.sha)
            {
                Some(sha) => landing::holds(canonical_repo, &intent.final_main_sha, &sha)
                    .map_err(LandingBlockReason::from),
                None => Ok(false),
            };
            let landing_state = match (
                intent.landing_target.as_deref(),
                intent.landing_branch.as_deref(),
                intent.landing_full_ref.as_deref(),
                intent.landing_source_repo.as_deref(),
            ) {
                (Some(target), Some(branch), Some(full_ref), Some(src)) => {
                    let src_path = Path::new(src);
                    let already_synced = || -> Result<bool, LandingBlockReason> {
                        // What to write down about the branch hangs on it.
                        landed_since?;
                        source_still_allowed(src_path, guard)?;
                        let Some(tip) = landing::ref_commit(src_path, full_ref)? else {
                            return Ok(false);
                        };
                        // Where the undo found it, so the repository may lack the new commit.
                        if intent.landing_old_sha.as_ref() == Some(&tip) {
                            return Ok(false);
                        }
                        // That commit is older than the undo, so its history needs no look.
                        let before = intent.landing_old_sha.as_deref();
                        let undo = &intent.final_main_sha;
                        Ok(landing::holds_after(src_path, undo, &tip, before)?)
                    };
                    let active = ActiveLanding {
                        target: target.to_owned(),
                        branch: branch.to_owned(),
                        sha: intent.landing_old_sha.clone(),
                    };
                    match already_synced() {
                        Err(reason) => LandingRecovery::Blocked(reason),
                        Ok(true) => LandingRecovery::Synced,
                        Ok(false) => match precheck_landed_target(
                            canonical_repo,
                            Some(src_path),
                            guard,
                            &active,
                        )
                        .and_then(|prep| {
                            apply_landed_target_revert(
                                &prep,
                                canonical_repo,
                                guard,
                                &intent.final_main_sha,
                            )
                        }) {
                            Ok(()) => LandingRecovery::Synced,
                            Err(reason) if intent.last_merge_only && reason.moved_on() => {
                                LandingRecovery::NoLanding
                            }
                            Err(reason) => LandingRecovery::Blocked(reason),
                        },
                    }
                }
                (None, None, None, None) => LandingRecovery::NoLanding,
                _ => LandingRecovery::Blocked(LandingBlockReason::SourceRepoMissing),
            };
            goal_undos_to_finalize.push((key, intent, landing_state, landed_since));
        } else {
            goal_undo_keys_to_clear.push(key);
        }
    }
    recovered.blocked_landing_sync_goals.extend(unanswered);

    orch_store::write(conn, |tx| {
        for (merge_id, card_id, goal_id) in &to_finalize {
            tx.execute(
                "UPDATE merges SET status = 'merged', merged_at = ?1, updated_at = ?1 \
                 WHERE id = ?2 AND status = 'committing'",
                (now, merge_id),
            )?;
            hold_undone(tx, card_id, now)?;
            recovered.finalized_merge_ids.push(merge_id.clone());
            let settled = &mut recovered.settled_goals;
            settled.insert(goal_id.clone(), merge_id.clone());
        }
        for (merge_id, goal_id, undone) in &to_abandon {
            tx.execute(
                "UPDATE merges SET status = 'failed', updated_at = ?1 \
                 WHERE id = ?2 AND status = 'committing'",
                (now, merge_id),
            )?;
            recovered.abandoned_merge_ids.push(merge_id.clone());
            let abandoned = recovered.abandoned_goals.entry(goal_id.clone());
            abandoned.or_insert_with(|| undone.clone());
        }
        for (key, intent, landing_state, landed_since) in &goal_undos_to_finalize {
            if !intent.goal_restored {
                v4::reopen_goal(tx, &intent.goal_id, now)?;
            }
            match landing_state {
                LandingRecovery::Synced => {
                    let already_recorded = tx
                        .prepare(
                            "SELECT 1 FROM landings \
                             WHERE goal_id = ?1 AND state = ?2 \
                               AND undo_of_merge_id = ?3 AND sha = ?4 \
                             LIMIT 1",
                        )?
                        .query((
                            &intent.goal_id,
                            intent.landing_state(),
                            &intent.first_undone_merge_id,
                            &intent.final_main_sha,
                        ))?
                        .next()?
                        .is_some();
                    if !already_recorded && *landed_since == Ok(false) {
                        intent.record_landing(tx, now)?;
                    }
                    recovered.synced_landing_goals.push(intent.goal_id.clone());
                    tx.execute("DELETE FROM kv WHERE key = ?1", [key])?;
                }
                LandingRecovery::NoLanding => {
                    recovered.unlanded_goals.push(intent.goal_id.clone());
                    tx.execute("DELETE FROM kv WHERE key = ?1", [key])?;
                }
                LandingRecovery::Blocked(reason) => {
                    // Mark the goal as restored once so subsequent landing-sync retries never
                    // overwrite a later goal phase (e.g. `briefing`) while waiting for the block
                    // to clear.
                    if !intent.goal_restored {
                        let mut updated = intent.clone();
                        updated.goal_restored = true;
                        let val = serde_json::to_value(&updated).map_err(|_| {
                            StoreError::Invalid("failed to encode pending goal undo")
                        })?;
                        kv_set(tx, key, &val, now)?;
                    }
                    recovered
                        .blocked_landing_sync_goals
                        .push((intent.goal_id.clone(), *reason));
                }
            }
        }
        for key in &goal_undo_keys_to_clear {
            tx.execute("DELETE FROM kv WHERE key = ?1", [key])?;
        }
        Ok(())
    })?;

    Ok(recovered)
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
/// Per DESIGN.md §25.0 and U58, only goals with `state == "done"` and `phase IN ("briefing",
/// "landed")` are eligible for goal-wide undo; all other goals return [`UndoGoalPlan::Stale`].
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
    if !goal_allows_undo_goal(conn, goal_id)? {
        return Ok(UndoGoalPlan::Stale);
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

/// Test-only helper that runs `undo_last_merge` with a no-op deterministic check.
#[cfg(test)]
fn execute_undo_last_merge(
    conn: &mut Connection,
    canonical_repo: &Path,
    goal_id: &str,
    expected_merge_id: &str,
    now: f64,
) -> Result<UndoLastOutcome, UndoError> {
    execute_undo_last_merge_with_check(
        conn,
        canonical_repo,
        None,
        &FolderGuard::default(),
        goal_id,
        expected_merge_id,
        now,
        |_, _| Ok(true),
    )
}

/// Who the revert commits are by: they reach the person's folder with the merges.
fn reverted_by(source_repo: Option<&Path>, guard: &FolderGuard) -> CommitIdentity {
    source_repo.map_or_else(CommitIdentity::manager, |source| {
        folder::person_identity(source, guard.home.as_deref())
    })
}

/// A reverted tree of `undo_last_merge` in a scratch checkout, before its checks. Neither the
/// database nor canonical `main` has changed, so dropping it leaves nothing behind.
pub(crate) struct ReadyLastUndo {
    target: UndoTarget,
    prepared: PreparedRevert,
}

impl ReadyLastUndo {
    /// The tree the checks run on, and which of them.
    pub(crate) fn tree(&self) -> (&Path, RevertCheckScope) {
        (&self.prepared.scratch, self.prepared.check_scope)
    }

    pub(crate) fn target(&self) -> &UndoTarget {
        &self.target
    }
}

/// Make the reverted tree of `undo_last_merge`, or say why there is none.
///
/// # Errors
/// As [`execute_undo_last_merge_with_check`].
pub(crate) fn prepare_undo_last_merge(
    conn: &Connection,
    canonical_repo: &Path,
    source_repo: Option<&Path>,
    guard: &FolderGuard,
    goal_id: &str,
    expected_merge_id: &str,
) -> Result<Result<ReadyLastUndo, UndoLastOutcome>, UndoError> {
    let target = match plan_undo_last_merge(conn, goal_id, expected_merge_id)? {
        UndoLastPlan::Ready(t) => t,
        UndoLastPlan::Stale => return Ok(Err(UndoLastOutcome::Stale)),
    };
    if let Some((branch, reason)) = earlier_undo_waits(conn, goal_id)? {
        return Ok(Err(UndoLastOutcome::LandingBlocked { branch, reason }));
    }
    if let Err((branch, reason)) =
        precheck_landing_at_main(conn, canonical_repo, source_repo, guard, goal_id)?
    {
        return Ok(Err(UndoLastOutcome::LandingBlocked { branch, reason }));
    }
    let who = reverted_by(source_repo, guard);
    Ok(
        match prepare_revert_commits(conn, canonical_repo, slice::from_ref(&target), &who)? {
            PrepareResult::Ready(prepared) => Ok(ReadyLastUndo { target, prepared }),
            PrepareResult::MainMoved => Err(UndoLastOutcome::MainMoved),
            PrepareResult::Conflict { merge_id, card_id } => {
                Err(UndoLastOutcome::Conflict { merge_id, card_id })
            }
            PrepareResult::CasMismatch => Err(UndoLastOutcome::Stale),
        },
    )
}

/// Execute `undo_last_merge` with a deterministic check callback invoked on the prepared scratch
/// worktree before any database write or canonical `refs/heads/main` mutation (DESIGN.md §25.6).
///
/// A goal that has landed stays landed. Its target in `source_repo` gets the revert commit when
/// it is exactly at canonical `main` now, so that nothing else reaches the person with it, and a
/// checkout or a dirty work tree then refuses the undo as in [`execute_undo_goal_with_check`].
/// Any other target is left alone: canonical `main` is ahead of it with work the person has not
/// landed, or they moved it or deleted it, alone or with its repository. A repository that fails
/// `guard`'s Screen 0 checks, or gives no answer to them, refuses the undo too: nothing has
/// changed then, and the person can press again.
///
/// # Errors
/// Returns [`UndoError`] on invalid inputs, schema < 4, git failure, check error, or SQLite
/// failure.
#[allow(clippy::too_many_arguments)]
pub fn execute_undo_last_merge_with_check<F>(
    conn: &mut Connection,
    canonical_repo: &Path,
    source_repo: Option<&Path>,
    guard: &FolderGuard,
    goal_id: &str,
    expected_merge_id: &str,
    now: f64,
    mut deterministic_check: F,
) -> Result<UndoLastOutcome, UndoError>
where
    F: FnMut(&Path, RevertCheckScope) -> Result<bool, UndoError>,
{
    if !now.is_finite() {
        return Err(UndoError::Invalid("now must be finite"));
    }
    let ready = match prepare_undo_last_merge(
        conn,
        canonical_repo,
        source_repo,
        guard,
        goal_id,
        expected_merge_id,
    )? {
        Ok(ready) => ready,
        Err(outcome) => return Ok(outcome),
    };
    let (tree, scope) = ready.tree();
    if !deterministic_check(tree, scope)? {
        return Ok(UndoLastOutcome::ChecksFailed);
    }
    apply_undo_last_merge(conn, canonical_repo, source_repo, guard, ready, now)
}

/// Apply a reverted tree whose checks passed. The merge must still be the newest one, the landed
/// target of its goal must still take the revert and `main` must be where the checks saw it;
/// otherwise nothing changes.
///
/// # Errors
/// As [`execute_undo_last_merge_with_check`].
pub(crate) fn apply_undo_last_merge(
    conn: &mut Connection,
    canonical_repo: &Path,
    source_repo: Option<&Path>,
    guard: &FolderGuard,
    ready: ReadyLastUndo,
    now: f64,
) -> Result<UndoLastOutcome, UndoError> {
    if !now.is_finite() {
        return Err(UndoError::Invalid("now must be finite"));
    }
    let ReadyLastUndo { target, prepared } = ready;
    if plan_undo_last_merge(conn, &target.goal_id, &target.merge_id)?
        != UndoLastPlan::Ready(target.clone())
    {
        return Ok(UndoLastOutcome::Stale);
    }
    // Before canonical `main` and the store change, as for a whole goal.
    if let Some((branch, reason)) = earlier_undo_waits(conn, &target.goal_id)? {
        return Ok(UndoLastOutcome::LandingBlocked { branch, reason });
    }
    let landed = match precheck_landing_at_main(
        conn,
        canonical_repo,
        source_repo,
        guard,
        &target.goal_id,
    )? {
        Ok(landed) => landed,
        Err((branch, reason)) => {
            return Ok(UndoLastOutcome::LandingBlocked { branch, reason });
        }
    };
    if landed
        .as_ref()
        .is_some_and(|landed| landed.old_sha != prepared.initial_main)
    {
        return Ok(UndoLastOutcome::Stale);
    }

    // Write-ahead durable `committing` record BEFORE mutating canonical refs/heads/main.
    let step = &prepared.steps[0];
    let pending_key = pending_goal_undo_key(&target.goal_id);
    // The goal itself does not go back to `running`, so there is nothing to restore.
    let pending = landed.as_ref().map(|landed| PendingGoalUndo {
        goal_restored: true,
        last_merge_only: true,
        ..PendingGoalUndo::new(
            std::slice::from_ref(&target),
            &prepared.final_main,
            Some(landed),
        )
    });
    let pending_value = pending
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(|_| UndoError::Invalid("failed to encode pending undo"))?;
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
            "UPDATE merges SET expected_old_sha = ?1, candidate_sha = ?2, updated_at = ?3 \
             WHERE id = ?4",
            (&step.old_sha, &step.new_sha, now, &rev_id),
        )?;
        if let Some(value) = &pending_value {
            kv_set(tx, &pending_key, value, now)?;
        }
        Ok(rev_id)
    })?;

    // Apply prepared revert commit to canonical refs/heads/main via atomic CAS.
    match apply_prepared_to_canonical(canonical_repo, &prepared) {
        Ok(Some(true)) => {}
        Ok(None) => return Err(UndoError::Unsettled),
        Ok(Some(false)) => {
            mark_reverts_failed(conn, std::slice::from_ref(&revert_merge_id), now)?;
            if pending.is_some() {
                let _ = clear_pending_goal_undo(conn, &pending_key);
            }
            return Ok(UndoLastOutcome::Stale);
        }
        Err(err) => {
            let _ = mark_reverts_failed(conn, std::slice::from_ref(&revert_merge_id), now);
            if pending.is_some() {
                let _ = clear_pending_goal_undo(conn, &pending_key);
            }
            return Err(err);
        }
    }

    let landing_sync =
        match sync_landing(landed.as_ref(), canonical_repo, guard, &prepared.final_main) {
            // The person took the branch elsewhere during the checks: it is left alone.
            Err((_, reason)) if reason.moved_on() => Ok(None),
            synced => synced,
        };

    // Finalize durable `merged` state and `human_undo` hold.
    orch_store::write(conn, |tx| {
        tx.execute(
            "UPDATE merges SET status = 'merged', merged_at = ?1, updated_at = ?1 \
             WHERE id = ?2",
            (now, &revert_merge_id),
        )?;
        hold_undone(tx, &target.card_id, now)?;
        if let (Some(pending), Ok(synced)) = (&pending, &landing_sync) {
            if synced.is_some() {
                pending.record_landing(tx, now)?;
            }
            tx.execute("DELETE FROM kv WHERE key = ?1", [&pending_key])?;
        }
        Ok(())
    })?;

    if let Err((branch, reason)) = landing_sync {
        return Ok(UndoLastOutcome::LandingSyncFailed {
            revert_merge_id,
            card_id: target.card_id,
            branch,
            reason,
        });
    }

    Ok(UndoLastOutcome::Undone {
        revert_merge_id,
        undone_merge_id: target.merge_id,
        card_id: target.card_id,
        old_main_sha: prepared.initial_main,
        new_main_sha: prepared.final_main,
    })
}

/// Test-only helper that runs `undo_goal` with a no-op deterministic check.
#[cfg(test)]
fn execute_undo_goal(
    conn: &mut Connection,
    canonical_repo: &Path,
    source_repo: Option<&Path>,
    goal_id: &str,
    now: f64,
) -> Result<UndoGoalOutcome, UndoError> {
    execute_undo_goal_with_check(
        conn,
        canonical_repo,
        source_repo,
        &FolderGuard::default(),
        goal_id,
        now,
        |_, _| Ok(true),
    )
}

/// A reverted tree of `undo_goal` in a scratch checkout, before its checks, as
/// [`ReadyLastUndo`].
pub(crate) struct ReadyGoalUndo {
    goal_id: String,
    targets: Vec<UndoTarget>,
    prepared: PreparedRevert,
}

impl ReadyGoalUndo {
    /// The tree the checks run on, and which of them.
    pub(crate) fn tree(&self) -> (&Path, RevertCheckScope) {
        (&self.prepared.scratch, self.prepared.check_scope)
    }

    /// The merges it undoes, newest first. Never empty.
    pub(crate) fn targets(&self) -> &[UndoTarget] {
        &self.targets
    }
}

/// Make the reverted tree of `undo_goal`, or say why there is none.
///
/// # Errors
/// As [`execute_undo_goal_with_check`].
pub(crate) fn prepare_undo_goal(
    conn: &Connection,
    canonical_repo: &Path,
    source_repo: Option<&Path>,
    guard: &FolderGuard,
    goal_id: &str,
) -> Result<Result<ReadyGoalUndo, UndoGoalOutcome>, UndoError> {
    let targets = match plan_undo_goal(conn, goal_id)? {
        UndoGoalPlan::Ready(t) => t,
        UndoGoalPlan::Stale => return Ok(Err(UndoGoalOutcome::Stale)),
        UndoGoalPlan::Conflict => {
            return Ok(Err(UndoGoalOutcome::Conflict {
                merge_id: None,
                card_id: None,
            }));
        }
    };
    if let Some((branch, reason)) = earlier_undo_waits(conn, goal_id)? {
        return Ok(Err(UndoGoalOutcome::LandingBlocked { branch, reason }));
    }
    if let Err((branch, reason)) =
        precheck_landing(conn, canonical_repo, source_repo, guard, goal_id)?
    {
        return Ok(Err(UndoGoalOutcome::LandingBlocked { branch, reason }));
    }
    let who = reverted_by(source_repo, guard);
    let reverted = prepare_revert_commits(conn, canonical_repo, &targets, &who)?;
    Ok(match reverted {
        PrepareResult::Ready(prepared) => Ok(ReadyGoalUndo {
            goal_id: goal_id.to_owned(),
            targets,
            prepared,
        }),
        PrepareResult::MainMoved => Err(UndoGoalOutcome::MainMoved),
        PrepareResult::Conflict { merge_id, card_id } => Err(UndoGoalOutcome::Conflict {
            merge_id: Some(merge_id),
            card_id: Some(card_id),
        }),
        PrepareResult::CasMismatch => Err(UndoGoalOutcome::Stale),
    })
}

/// Execute `undo_goal` with a deterministic check callback invoked on the prepared scratch worktree
/// before any database write or canonical `refs/heads/main` mutation (DESIGN.md §25.6).
///
/// A landed target in `source_repo` is synced only while the source passes `guard`'s Screen 0
/// repository checks.
///
/// # Errors
/// Returns [`UndoError`] on invalid inputs, schema < 4, git failure, check error, or SQLite
/// failure.
pub fn execute_undo_goal_with_check<F>(
    conn: &mut Connection,
    canonical_repo: &Path,
    source_repo: Option<&Path>,
    guard: &FolderGuard,
    goal_id: &str,
    now: f64,
    mut deterministic_check: F,
) -> Result<UndoGoalOutcome, UndoError>
where
    F: FnMut(&Path, RevertCheckScope) -> Result<bool, UndoError>,
{
    if !now.is_finite() {
        return Err(UndoError::Invalid("now must be finite"));
    }
    let ready = match prepare_undo_goal(conn, canonical_repo, source_repo, guard, goal_id)? {
        Ok(ready) => ready,
        Err(outcome) => return Ok(outcome),
    };
    let (tree, scope) = ready.tree();
    if !deterministic_check(tree, scope)? {
        return Ok(UndoGoalOutcome::ChecksFailed);
    }
    apply_undo_goal(conn, canonical_repo, source_repo, guard, ready, now)
}

/// Apply a reverted tree whose checks passed. The goal must still have the same merges to undo,
/// its landed target must still take them and `main` must be where the checks saw it; otherwise
/// nothing changes.
///
/// # Errors
/// As [`execute_undo_goal_with_check`].
pub(crate) fn apply_undo_goal(
    conn: &mut Connection,
    canonical_repo: &Path,
    source_repo: Option<&Path>,
    guard: &FolderGuard,
    ready: ReadyGoalUndo,
    now: f64,
) -> Result<UndoGoalOutcome, UndoError> {
    if !now.is_finite() {
        return Err(UndoError::Invalid("now must be finite"));
    }
    let ReadyGoalUndo {
        goal_id,
        targets,
        prepared,
    } = ready;
    let goal_id = goal_id.as_str();
    if plan_undo_goal(conn, goal_id)? != UndoGoalPlan::Ready(targets.clone()) {
        return Ok(UndoGoalOutcome::Stale);
    }
    if let Some((branch, reason)) = earlier_undo_waits(conn, goal_id)? {
        return Ok(UndoGoalOutcome::LandingBlocked { branch, reason });
    }
    let prepared_landing =
        match precheck_landing(conn, canonical_repo, source_repo, guard, goal_id)? {
            Ok(landing) => landing,
            Err((branch, reason)) => return Ok(UndoGoalOutcome::LandingBlocked { branch, reason }),
        };
    if let Some(prep) = &prepared_landing
        && other_work_not_landed(conn, canonical_repo, goal_id, &prep.old_sha)?
    {
        return Ok(UndoGoalOutcome::LandingBlocked {
            branch: prep.branch.clone(),
            reason: LandingBlockReason::OtherWorkNotLanded,
        });
    }

    // Write-ahead durable `committing` revert rows + goal-undo intent BEFORE mutating canonical
    // refs/heads/main so restart recovery can complete goal restoration and landing history.
    let pending_intent_key = pending_goal_undo_key(goal_id);
    let pending_intent =
        PendingGoalUndo::new(&targets, &prepared.final_main, prepared_landing.as_ref());
    let pending_intent_val = serde_json::to_value(&pending_intent)
        .map_err(|_| UndoError::Invalid("failed to encode pending goal undo"))?;
    let revert_merge_ids = orch_store::write(conn, |tx| {
        let mut rev_ids = Vec::with_capacity(targets.len());
        for (target, step) in targets.iter().zip(&prepared.steps) {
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
                "UPDATE merges SET expected_old_sha = ?1, candidate_sha = ?2, updated_at = ?3 \
                 WHERE id = ?4",
                (&step.old_sha, &step.new_sha, now, &rev_id),
            )?;
            rev_ids.push(rev_id);
        }
        kv_set(tx, &pending_intent_key, &pending_intent_val, now)?;
        Ok(rev_ids)
    })?;

    // Apply prepared revert commit chain to canonical refs/heads/main via atomic CAS.
    match apply_prepared_to_canonical(canonical_repo, &prepared) {
        Ok(Some(true)) => {}
        Ok(None) => return Err(UndoError::Unsettled),
        Ok(Some(false)) => {
            mark_reverts_failed(conn, &revert_merge_ids, now)?;
            let _ = clear_pending_goal_undo(conn, &pending_intent_key);
            return Ok(UndoGoalOutcome::Stale);
        }
        Err(err) => {
            let _ = mark_reverts_failed(conn, &revert_merge_ids, now);
            let _ = clear_pending_goal_undo(conn, &pending_intent_key);
            return Err(err);
        }
    }

    // Fast-forward the same previously landed target in `source_repo`, if any.
    let landing_sync = sync_landing(
        prepared_landing.as_ref(),
        canonical_repo,
        guard,
        &prepared.final_main,
    );

    let held_card_ids = orch_store::write(conn, |tx| {
        let mut held_seen = HashSet::new();
        let mut held_cards = Vec::new();
        for (target, rev_id) in targets.iter().zip(&revert_merge_ids) {
            tx.execute(
                "UPDATE merges SET status = 'merged', merged_at = ?1, updated_at = ?1 \
                 WHERE id = ?2",
                (now, rev_id),
            )?;
            if held_seen.insert(target.card_id.clone()) {
                hold_undone(tx, &target.card_id, now)?;
                held_cards.push(target.card_id.clone());
            }
        }
        v4::reopen_goal(tx, goal_id, now)?;
        if landing_sync.is_ok() {
            pending_intent.record_landing(tx, now)?;
            tx.execute("DELETE FROM kv WHERE key = ?1", [&pending_intent_key])?;
        } else {
            let mut restored = pending_intent.clone();
            restored.goal_restored = true;
            let val = serde_json::to_value(&restored)
                .map_err(|_| StoreError::Invalid("failed to encode pending goal undo"))?;
            kv_set(tx, &pending_intent_key, &val, now)?;
        }
        Ok(held_cards)
    })?;

    let undone_merge_ids: Vec<String> = targets.into_iter().map(|t| t.merge_id).collect();
    match landing_sync {
        Ok(reverted) => Ok(UndoGoalOutcome::Undone {
            revert_merge_ids,
            undone_merge_ids,
            held_card_ids,
            old_main_sha: prepared.initial_main,
            new_main_sha: prepared.final_main,
            reverted_branch: reverted,
        }),
        Err((branch, reason)) => Ok(UndoGoalOutcome::LandingSyncFailed {
            revert_merge_ids,
            undone_merge_ids,
            held_card_ids,
            old_main_sha: prepared.initial_main,
            new_main_sha: prepared.final_main,
            branch,
            reason,
        }),
    }
}

/// Hold the card of an undone merge for the person (`human_undo`, no strike). The tests an
/// end-to-end card had pinned went with its merge, so the pin goes too: a card still pinned
/// merges the same tests again without a worker, and refuses any new ones. Its ref stays until
/// the next pin replaces it.
fn hold_undone(tx: &orch_store::Transaction<'_>, card: &str, now: f64) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE cards \
         SET state = 'held', hold_kind = 'human_undo', hold_reason = 'human_undo', \
             hold_fingerprint = NULL, hold_facts = NULL, \
             acceptance_ref = NULL, acceptance_hashes = '[]', updated_at = ?1 \
         WHERE id = ?2",
        (now, card),
    )?;
    Ok(())
}

fn clear_pending_goal_undo(conn: &mut Connection, key: &str) -> Result<(), UndoError> {
    orch_store::write(conn, |tx| {
        tx.execute("DELETE FROM kv WHERE key = ?1", [key])?;
        Ok(())
    })?;
    Ok(())
}

fn mark_reverts_failed(
    conn: &mut Connection,
    merge_ids: &[String],
    now: f64,
) -> Result<(), UndoError> {
    if merge_ids.is_empty() {
        return Ok(());
    }
    orch_store::write(conn, |tx| {
        for merge_id in merge_ids {
            tx.execute(
                "UPDATE merges SET status = 'failed', updated_at = ?1 \
                 WHERE id = ?2 AND status = 'committing'",
                (now, merge_id),
            )?;
        }
        Ok(())
    })?;
    Ok(())
}

fn goal_allows_undo_goal(conn: &Connection, goal_id: &str) -> Result<bool, StoreError> {
    let mut stmt = conn.prepare("SELECT state, phase FROM goals WHERE id = ?1")?;
    let mut rows = stmt.query([goal_id])?;
    let Some(row) = rows.next()? else {
        return Ok(false);
    };
    let state: String = row.get(0)?;
    let phase: String = row.get(1)?;
    Ok(state == "done" && matches!(phase.as_str(), "briefing" | "landed"))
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

/// Whether an undo of `merge_id` is on main.
pub(crate) fn has_merged_revert(conn: &Connection, merge_id: &str) -> Result<bool, StoreError> {
    let mut stmt =
        conn.prepare("SELECT 1 FROM merges WHERE revert_of = ?1 AND status = 'merged' LIMIT 1")?;
    let mut rows = stmt.query([merge_id])?;
    Ok(rows.next()?.is_some())
}

/// Whether the merge row `merge_id` is the revert of an undo.
pub(super) fn is_revert(conn: &Connection, merge_id: &str) -> Result<bool, StoreError> {
    let mut stmt = conn.prepare("SELECT 1 FROM merges WHERE id = ?1 AND revert_of IS NOT NULL")?;
    Ok(stmt.exists([merge_id])?)
}

pub(super) fn has_open_revert_for_goal(
    conn: &Connection,
    goal_id: &str,
) -> Result<bool, StoreError> {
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

fn active_landing_for_goal(
    conn: &Connection,
    goal_id: &str,
) -> Result<Option<ActiveLanding>, StoreError> {
    let landings = v4::list_landings(conn, goal_id)?;
    let Some(last) = landings.iter().rev().find(|row| {
        matches!(row.target.as_str(), "branch" | "main")
            && matches!(row.state.as_str(), "landed" | "reverted")
    }) else {
        return Ok(None);
    };
    Ok((last.state == "landed").then(|| ActiveLanding {
        target: last.target.clone(),
        branch: last.branch.clone(),
        sha: last.sha.clone(),
    }))
}

/// Why the source at `source` no longer passes the Screen 0 repository checks: the person may
/// have changed it since, so that its git directory reaches an orch root, where the fetch,
/// update-ref and merge would write, or so that it is a partial clone, which fetches the objects
/// it lacks through a program its config names.
fn source_still_allowed(source: &Path, guard: &FolderGuard) -> Result<(), LandingBlockReason> {
    Ok(folder::check_repository(source, guard)?)
}

/// `Err(BranchCheckedOut)` while a rebase of `full_ref` is not finished: the person is as much
/// on that branch as with it checked out.
fn branch_not_in_a_rebase(source: &Path, full_ref: &str) -> Result<(), LandingBlockReason> {
    if landing::held_by_rebase(source, full_ref)? {
        return Err(LandingBlockReason::BranchCheckedOut);
    }
    Ok(())
}

/// Whether a merge may update the work tree of the source at `source`. Not when its config
/// defines any filter driver, or the drivers cannot be listed, as checking files out runs their
/// smudge and process filters: undo has no branch to fall back to, as landing has, and nothing
/// the person saves or puts away helps. Not over changes that are not committed either.
fn checkout_allowed(source: &Path, guard: &FolderGuard) -> Result<(), LandingBlockReason> {
    if folder::defines_filter_driver(source)? {
        return Err(LandingBlockReason::InvalidRepository(
            "its config names filter drivers",
        ));
    }
    if landing::worktree_is_dirty(source, guard)? {
        return Err(LandingBlockReason::DirtyWorktree);
    }
    Ok(())
}

/// The landed target of `goal_id` when it can take a revert, `None` when the goal has none, or
/// the branch and why it cannot. Asked BEFORE canonical main or SQLite change, so that a checkout
/// of it (e.g. `git switch orch/G3`), a symbolic ref or a diverged branch never leaves canonical
/// and source out of sync or turns retries into Stale.
fn precheck_landing(
    conn: &Connection,
    canonical_repo: &Path,
    source_repo: Option<&Path>,
    guard: &FolderGuard,
    goal_id: &str,
) -> Result<Result<Option<PreparedSourceLanding>, (String, LandingBlockReason)>, StoreError> {
    let Some(mut landed) = active_landing_for_goal(conn, goal_id)? else {
        return Ok(Ok(None));
    };
    let mut found = precheck_landed_target(canonical_repo, source_repo, guard, &landed);
    // Another goal may have landed on the same branch since. At canonical `main` the branch
    // takes the reverts as well.
    if matches!(found, Err(LandingBlockReason::BranchDiverged)) {
        landed.sha = rev_parse_commit(canonical_repo, "refs/heads/main");
        if landed.sha.is_some() {
            found = precheck_landed_target(canonical_repo, source_repo, guard, &landed);
        }
    }
    Ok(match found {
        Ok(prep) => Ok(Some(prep)),
        Err(reason) => Err((landed.branch, reason)),
    })
}

/// As [`precheck_landing`], for a revert that must bring nothing else along: `None` as well when
/// the landed target is not exactly at canonical `main`, or its repository is gone. A repository
/// that orch may not change, or that nobody could look at just now, is neither: the target may
/// well hold the merge, and would keep it without a word.
fn precheck_landing_at_main(
    conn: &Connection,
    canonical_repo: &Path,
    source_repo: Option<&Path>,
    guard: &FolderGuard,
    goal_id: &str,
) -> Result<Result<Option<PreparedSourceLanding>, (String, LandingBlockReason)>, UndoError> {
    let Some(mut landed) = active_landing_for_goal(conn, goal_id)? else {
        return Ok(Ok(None));
    };
    let main = rev_parse_commit(canonical_repo, "refs/heads/main")
        .ok_or(UndoError::GitFailed("canonical refs/heads/main missing"))?;
    // Another goal may have landed on the same branch since, so the row's commit does not count.
    landed.sha = Some(main);
    Ok(
        match precheck_landed_target(canonical_repo, source_repo, guard, &landed) {
            Ok(prep) => Ok(Some(prep)),
            Err(LandingBlockReason::SourceRepoMissing) => Ok(None),
            Err(reason) if reason.moved_on() => Ok(None),
            Err(reason) => Err((landed.branch, reason)),
        },
    )
}

/// Whether canonical `main` holds a merge of another goal that `landed_sha` does not. The reverts
/// of an undo go on top of canonical `main`, so they would bring that work to the person too.
fn other_work_not_landed(
    conn: &Connection,
    canonical_repo: &Path,
    goal_id: &str,
    landed_sha: &str,
) -> Result<bool, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT m.candidate_sha FROM merges m JOIN cards c ON c.id = m.card_id \
         WHERE m.status = 'merged' AND m.candidate_sha IS NOT NULL AND c.goal_id <> ?1 \
         AND m.repo_id = (SELECT repo_id FROM goals WHERE id = ?1) \
         ORDER BY m.merged_at DESC",
    )?;
    let commits = stmt
        .query_map([goal_id], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(commits
        .iter()
        .any(|sha| !landing::is_ancestor(canonical_repo, sha, landed_sha)))
}

/// The landed branch that an earlier undo of the goal has yet to reach. Its recorded intent
/// must stay until recovery has finished it, so no other undo of the goal may start.
pub(crate) fn earlier_undo_waits(
    conn: &Connection,
    goal_id: &str,
) -> Result<Option<(String, LandingBlockReason)>, StoreError> {
    let intent = read::kv_get(conn, &pending_goal_undo_key(goal_id))?
        .and_then(|value| serde_json::from_value::<PendingGoalUndo>(value).ok());
    Ok(intent.map(|intent| {
        (
            intent.landing_branch.unwrap_or_default(),
            LandingBlockReason::EarlierUndoWaits,
        )
    }))
}

/// Move the landed target to `new_sha`: its branch, or the branch and why it stayed.
fn sync_landing(
    prepared: Option<&PreparedSourceLanding>,
    canonical_repo: &Path,
    guard: &FolderGuard,
    new_sha: &str,
) -> Result<Option<String>, (String, LandingBlockReason)> {
    let Some(prep) = prepared else {
        return Ok(None);
    };
    match apply_landed_target_revert(prep, canonical_repo, guard, new_sha) {
        Ok(()) => Ok(Some(prep.branch.clone())),
        Err(reason) => Err((prep.branch.clone(), reason)),
    }
}

fn precheck_landed_target(
    canonical_repo: &Path,
    source_repo: Option<&Path>,
    guard: &FolderGuard,
    landed: &ActiveLanding,
) -> Result<PreparedSourceLanding, LandingBlockReason> {
    let Some(source_path) = source_repo else {
        return Err(LandingBlockReason::SourceRepoMissing);
    };
    source_still_allowed(source_path, guard)?;
    let source_canon = landing::validate_owned_dir(source_path)?;
    if source_canon == landing::validate_owned_dir(canonical_repo)? {
        return Err(LandingBlockReason::InvalidRepository(
            "source and canonical repositories match",
        ));
    }
    if !landing::is_work_tree(&source_canon)? {
        return Err(LandingBlockReason::InvalidRepository(
            "source is not a git work tree",
        ));
    }
    landing::validate_branch_name(&source_canon, &landed.branch)?;

    let full_ref = format!("refs/heads/{}", landed.branch);
    if landing::is_symbolic_ref(&source_canon, &full_ref)? {
        return Err(LandingBlockReason::SymbolicRef);
    }

    let Some(current_sha) = landing::ref_commit(&source_canon, &full_ref)? else {
        return Err(LandingBlockReason::BranchMissing);
    };
    if let Some(expected_sha) = landed.sha.as_deref()
        && current_sha != expected_sha
    {
        return Err(LandingBlockReason::BranchDiverged);
    }

    branch_not_in_a_rebase(&source_canon, &full_ref)?;
    let checked_out_in = landing::checked_out_worktrees_for(&source_canon, &full_ref)?;
    let checked_out_main = if landed.target == "main" {
        if checked_out_in.iter().any(|p| p != &source_canon) {
            return Err(LandingBlockReason::BranchCheckedOut);
        }
        let is_head = landing::symbolic_head(&source_canon)?.as_deref() == Some(full_ref.as_str());
        if is_head {
            checkout_allowed(&source_canon, guard)?;
        }
        is_head
    } else {
        if !checked_out_in.is_empty() {
            return Err(LandingBlockReason::BranchCheckedOut);
        }
        false
    };

    Ok(PreparedSourceLanding {
        source_canon,
        target: landed.target.clone(),
        branch: landed.branch.clone(),
        full_ref,
        old_sha: current_sha,
        checked_out_main,
    })
}

fn apply_landed_target_revert(
    prep: &PreparedSourceLanding,
    canonical_repo: &Path,
    guard: &FolderGuard,
    expected_new_sha: &str,
) -> Result<(), LandingBlockReason> {
    // Re-check the repository, symbolic ref and checkout guards right before updating in case a
    // race occurred.
    source_still_allowed(&prep.source_canon, guard)?;
    if landing::is_symbolic_ref(&prep.source_canon, &prep.full_ref)? {
        return Err(LandingBlockReason::SymbolicRef);
    }
    branch_not_in_a_rebase(&prep.source_canon, &prep.full_ref)?;
    let checked_out_in = landing::checked_out_worktrees_for(&prep.source_canon, &prep.full_ref)?;
    if prep.target == "branch" && !checked_out_in.is_empty() {
        return Err(LandingBlockReason::BranchCheckedOut);
    }
    if prep.target == "main" && checked_out_in.iter().any(|p| p != &prep.source_canon) {
        return Err(LandingBlockReason::BranchCheckedOut);
    }
    let Some(current_sha) = landing::ref_commit(&prep.source_canon, &prep.full_ref)? else {
        return Err(LandingBlockReason::BranchMissing);
    };
    if current_sha != prep.old_sha {
        return Err(LandingBlockReason::BranchDiverged);
    }

    let Some(canonical_str) = canonical_repo.to_str() else {
        return Err(LandingBlockReason::InvalidRepository(
            "canonical path is not UTF-8",
        ));
    };
    if run_git(
        &prep.source_canon,
        false,
        &["fetch", "--no-tags", "--", canonical_str, "refs/heads/main"],
    )
    .is_none()
    {
        return Err(LandingBlockReason::GitFailed);
    }
    if !landing::holds(&prep.source_canon, &prep.old_sha, expected_new_sha)? {
        return Err(LandingBlockReason::NotFastForward);
    }

    if prep.checked_out_main {
        checkout_allowed(&prep.source_canon, guard)?;
        let clear_merge_opts = format!("branch.{}.mergeOptions=", prep.branch);
        if run_git(
            &prep.source_canon,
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
                // Reading the folder's `merge.verifySignatures` would refuse orch's unsigned
                // revert commit, or run its `gpg.program` on a signed one.
                "--no-verify-signatures",
                "--",
                expected_new_sha,
            ],
        )
        .is_none()
            && landing::ref_commit(&prep.source_canon, &prep.full_ref)?.as_deref()
                != Some(expected_new_sha)
        {
            return Err(LandingBlockReason::NotFastForward);
        }
    } else if run_git(
        &prep.source_canon,
        false,
        &[
            "update-ref",
            "--no-deref",
            "--",
            &prep.full_ref,
            expected_new_sha,
            &prep.old_sha,
        ],
    )
    .is_none()
    {
        // A lock left on the ref stops the update too, and that can clear. A signal can end git
        // after it moved the ref.
        let current = landing::ref_commit(&prep.source_canon, &prep.full_ref)?;
        match current.as_deref() {
            Some(sha) if sha == expected_new_sha => {}
            Some(sha) if sha == prep.old_sha => return Err(LandingBlockReason::GitFailed),
            _ => return Err(LandingBlockReason::BranchDiverged),
        }
    }

    if landing::resolve_ref_commit(&prep.source_canon, &prep.full_ref).as_deref()
        != Some(expected_new_sha)
    {
        return Err(LandingBlockReason::GitFailed);
    }
    Ok(())
}

/// Revert `targets`, all of one repository, on top of canonical `main` in a scratch checkout.
/// `main` moves to the result only from the very commit asked about here, so it needs no second
/// look later.
fn prepare_revert_commits(
    conn: &Connection,
    canonical_repo: &Path,
    targets: &[UndoTarget],
    who: &CommitIdentity,
) -> Result<PrepareResult, UndoError> {
    let initial_main = rev_parse_commit(canonical_repo, "refs/heads/main")
        .ok_or(UndoError::GitFailed("canonical refs/heads/main missing"))?;
    if let Some(target) = targets.first()
        && !seed::is_known_main(conn, &target.repo_id, Some(&initial_main))?
    {
        return Ok(PrepareResult::MainMoved);
    }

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
        return Ok(PrepareResult::CasMismatch);
    }

    let oldest_target_parent_tree = targets
        .last()
        .and_then(|oldest| rev_parse_tree(&scratch, &format!("{}^", oldest.commit_sha)));

    let who = who.env(None);
    let env: Vec<_> = who.iter().map(|(key, value)| (*key, &**value)).collect();
    let mut steps = Vec::with_capacity(targets.len());
    for target in targets {
        let revert = ["revert", "--no-edit", &target.commit_sha];
        let failed = "git revert failed";
        match landing::ask_git_with(&scratch, false, &revert, None, &env, failed) {
            Ok(Ok(_)) => {}
            // git's word for changes that overlap, which leave paths unmerged, and for a revert
            // with nothing left to commit. It ends with 128 when it failed.
            Ok(Err(1)) if has_unmerged_paths(&scratch) => {
                return Ok(PrepareResult::Conflict {
                    merge_id: target.merge_id.clone(),
                    card_id: target.card_id.clone(),
                });
            }
            Ok(Err(_)) | Err(_) => return Err(UndoError::GitFailed(failed)),
        }
        let next_sha = rev_parse_commit(&scratch, "HEAD")
            .ok_or(UndoError::GitFailed("reverted HEAD missing"))?;
        steps.push(RevertStep {
            old_sha: cur_sha,
            new_sha: next_sha.clone(),
        });
        cur_sha = next_sha;
    }

    let final_tree = rev_parse_tree(&scratch, "HEAD");
    let check_scope = match (oldest_target_parent_tree, final_tree) {
        (Some(before), Some(after)) if before == after => RevertCheckScope::TreeUnchanged,
        _ => RevertCheckScope::TreeChanged,
    };

    Ok(PrepareResult::Ready(PreparedRevert {
        _tmp: tmp,
        scratch,
        initial_main,
        final_main: cur_sha,
        steps,
        check_scope,
    }))
}

/// Move canonical `main` to the prepared reverts. Whether it is there now, `None` when nobody
/// knows: the undo is recovery's then, and nothing of it may be written off.
fn apply_prepared_to_canonical(
    canonical_repo: &Path,
    prepared: &PreparedRevert,
) -> Result<Option<bool>, UndoError> {
    let scratch_str = prepared
        .scratch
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
    let args = [
        "update-ref",
        "refs/heads/main",
        &prepared.final_main,
        &prepared.initial_main,
    ];
    if run_git(canonical_repo, false, &args).is_some() {
        return Ok(Some(true));
    }
    // A signal can end git after it moved main, so only main itself says that it did not.
    let main = landing::ref_commit(canonical_repo, "refs/heads/main");
    Ok(main
        .ok()
        .map(|main| main.as_ref() == Some(&prepared.final_main)))
}

/// Whether git says so. No answer is no.
fn has_unmerged_paths(dir: &Path) -> bool {
    run_git(dir, true, &["ls-files", "--unmerged", "-z"]).is_some_and(|out| !out.is_empty())
}

fn rev_parse_tree(dir: &Path, rev: &str) -> Option<String> {
    let target = format!("{rev}^{{tree}}");
    let out = run_git(dir, true, &["rev-parse", "--verify", "--quiet", &target])?;
    let sha = String::from_utf8(out).ok()?.trim().to_owned();
    is_hex_sha(&sha).then_some(sha)
}

fn is_hex_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
pub(super) mod tests {
    use std::fs;
    use std::path::PathBuf;

    use orch_contract::LandingTarget;

    use super::*;
    use crate::manager::landing::lures::{self, ALL, Folder, Lure, git as git_ok};
    use crate::manager::landing::{LandingOutcome, LandingRequest, land};
    use crate::phase0::git::testing::{
        end_one_with, end_with, kill_after, kill_after_moving, leave_one_unanswered,
        leave_unanswered,
    };

    const NOW: f64 = 1_765_400_000.0;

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

        fn land_to_branch(&mut self) -> String {
            self.land_to_branch_after(None, NOW - 5.0)
        }

        /// Land on `orch/G3`, which a landing left on `last`.
        fn land_to_branch_after(&mut self, last: Option<&str>, now: f64) -> String {
            let landed = land(&LandingRequest {
                goal_id: "G3",
                canonical_repo: &self.canonical,
                source_repo: &self.source,
                default_branch: "main",
                target: LandingTarget::Branch,
                branch: None,
                last_landed_branch_sha: last,
                guard: &FolderGuard::default(),
            })
            .unwrap();
            let LandingOutcome::Landed { ref_name, sha, .. } = landed else {
                panic!("expected branch landing, got {landed:?}");
            };
            assert_eq!(ref_name, "orch/G3");
            orch_store::write(&mut self.conn, |tx| {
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
                        now,
                    },
                )?;
                v4::set_goal_phase(tx, "G3", "landed", now)
            })
            .unwrap();
            sha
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
        let mut observed_scope = None;
        let out = execute_undo_last_merge_with_check(
            &mut f.conn,
            &f.canonical,
            None,
            &FolderGuard::default(),
            "G3",
            "M2",
            NOW + 1.0,
            |_, scope| {
                observed_scope = Some(scope);
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(observed_scope, Some(RevertCheckScope::TreeUnchanged));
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

    fn undo_last(f: &mut RepoFixture, now: f64) -> Result<UndoLastOutcome, UndoError> {
        execute_undo_last_merge_with_check(
            &mut f.conn,
            &f.canonical,
            Some(&f.source),
            &FolderGuard::default(),
            "G3",
            "M2",
            now,
            |_, _| Ok(true),
        )
    }

    /// The commit the person's `orch/G3` is on.
    fn landed_branch(f: &RepoFixture) -> String {
        rev_parse_commit(&f.source, "refs/heads/orch/G3").unwrap()
    }

    #[test]
    fn undo_last_merge_adds_the_revert_to_the_landed_branch_and_keeps_the_goal_landed() {
        let mut f = RepoFixture::new();
        f.land_to_branch();

        let out = undo_last(&mut f, NOW + 5.0).unwrap();
        let UndoLastOutcome::Undone { new_main_sha, .. } = out else {
            panic!("expected Undone, got {out:?}");
        };
        assert_eq!(landed_branch(&f), new_main_sha);
        let show = |path: &str| {
            run_git(
                &f.source,
                true,
                &["cat-file", "-e", &format!("refs/heads/orch/G3:{path}")],
            )
        };
        assert!(show("feature_a.txt").is_some());
        assert!(show("feature_b.txt").is_none());

        // The other card is still landed there, and the goal still done.
        let goal = orch_store::read::get_goal(&f.conn, "G3").unwrap().unwrap();
        assert_eq!(goal.state, "done");
        let meta = v4::get_goal_v4_meta(&f.conn, "G3").unwrap().unwrap();
        assert_eq!(meta.phase, "landed");
        let landings = v4::list_landings(&f.conn, "G3").unwrap();
        assert_eq!(landings.len(), 2);
        assert_eq!(landings[1].state, "landed");
        assert_eq!(landings[1].branch, "orch/G3");
        assert_eq!(landings[1].sha.as_deref(), Some(new_main_sha.as_str()));
        assert_eq!(landings[1].undo_of_merge_id.as_deref(), Some("M2"));

        // Undoing the rest of the goal then goes on from there.
        let rest =
            execute_undo_goal(&mut f.conn, &f.canonical, Some(&f.source), "G3", NOW + 6.0).unwrap();
        let UndoGoalOutcome::Undone { new_main_sha, .. } = rest else {
            panic!("expected Undone, got {rest:?}");
        };
        assert_eq!(landed_branch(&f), new_main_sha);
    }

    #[test]
    fn undo_last_merge_changes_nothing_while_the_landed_branch_is_checked_out() {
        let mut f = RepoFixture::new();
        let landed = f.land_to_branch();
        git_ok(&f.source, &["switch", "-q", "orch/G3"]);

        assert_eq!(
            undo_last(&mut f, NOW + 5.0).unwrap(),
            UndoLastOutcome::LandingBlocked {
                branch: "orch/G3".to_owned(),
                reason: LandingBlockReason::BranchCheckedOut,
            }
        );
        assert_eq!(landed_branch(&f), landed);
        assert_eq!(
            rev_parse_commit(&f.canonical, "refs/heads/main"),
            Some(landed)
        );
        let card = orch_store::read::get_card(&f.conn, "C00002")
            .unwrap()
            .unwrap();
        assert_eq!(card.state, "merged");

        // Back on their own branch the same undo works.
        git_ok(&f.source, &["switch", "-q", "main"]);
        assert!(matches!(
            undo_last(&mut f, NOW + 6.0).unwrap(),
            UndoLastOutcome::Undone { .. }
        ));
    }

    #[test]
    fn an_undo_changes_nothing_while_the_landed_branch_is_being_rebased() {
        let mut f = RepoFixture::new();
        let landed = land_to_main(&mut f);
        git_ok(
            &f.source,
            &["-c", "sequence.editor=echo break >", "rebase", "-i", "HEAD"],
        );

        let out =
            execute_undo_goal(&mut f.conn, &f.canonical, Some(&f.source), "G3", NOW + 5.0).unwrap();
        assert_eq!(
            out,
            UndoGoalOutcome::LandingBlocked {
                branch: "main".to_owned(),
                reason: LandingBlockReason::BranchCheckedOut,
            }
        );
        assert_eq!(canonical_main(&f), landed);

        git_ok(&f.source, &["rebase", "--abort"]);
        let out =
            execute_undo_goal(&mut f.conn, &f.canonical, Some(&f.source), "G3", NOW + 6.0).unwrap();
        assert!(matches!(out, UndoGoalOutcome::Undone { .. }), "{out:?}");
    }

    #[test]
    fn recovery_brings_an_interrupted_undo_of_the_last_merge_to_the_landed_branch() {
        let mut f = RepoFixture::new();
        let landed = f.land_to_branch();
        f.conn
            .execute_batch(
                "CREATE TRIGGER fail_hold BEFORE UPDATE ON cards WHEN NEW.state = 'held' \
                 BEGIN SELECT RAISE(ABORT, 'injected'); END",
            )
            .unwrap();
        let lock = f.source.join(".git/refs/heads/orch/G3.lock");
        let lock_in_check = lock.clone();
        let out = execute_undo_last_merge_with_check(
            &mut f.conn,
            &f.canonical,
            Some(&f.source),
            &FolderGuard::default(),
            "G3",
            "M2",
            NOW + 5.0,
            move |_, _| {
                fs::write(&lock_in_check, b"locked").unwrap();
                Ok(true)
            },
        );
        assert!(matches!(out, Err(UndoError::Store(_))));
        assert_eq!(landed_branch(&f), landed);
        f.conn.execute_batch("DROP TRIGGER fail_hold").unwrap();

        let recover = |f: &mut RepoFixture, now| {
            recover_pending_reverts(
                &mut f.conn,
                "R1",
                &f.canonical,
                &FolderGuard::default(),
                now,
            )
            .unwrap()
        };
        // Still locked: the card is held, the branch waits.
        let first = recover(&mut f, NOW + 10.0);
        assert_eq!(first.finalized_merge_ids.len(), 1);
        assert_eq!(first.blocked_landing_sync_goals.len(), 1);
        fs::remove_file(&lock).unwrap();
        assert_eq!(recover(&mut f, NOW + 20.0).synced_landing_goals, ["G3"]);

        let main = rev_parse_commit(&f.canonical, "refs/heads/main").unwrap();
        assert_ne!(main, landed);
        assert_eq!(landed_branch(&f), main);
        let goal = orch_store::read::get_goal(&f.conn, "G3").unwrap().unwrap();
        assert_eq!(goal.state, "done");
        let landings = v4::list_landings(&f.conn, "G3").unwrap();
        assert_eq!(landings.len(), 2);
        assert_eq!(landings[1].state, "landed");
        assert_eq!(landings[1].sha.as_deref(), Some(main.as_str()));
        assert_eq!(recover(&mut f, NOW + 30.0), RecoveredReverts::default());
    }

    /// Land the goal on the person's default branch, which is checked out.
    fn land_to_main(f: &mut RepoFixture) -> String {
        let landed = land(&LandingRequest {
            goal_id: "G3",
            canonical_repo: &f.canonical,
            source_repo: &f.source,
            default_branch: "main",
            target: LandingTarget::Main,
            branch: None,
            last_landed_branch_sha: None,
            guard: &FolderGuard::default(),
        })
        .unwrap();
        let LandingOutcome::Landed { sha, .. } = landed else {
            panic!("expected main landing, got {landed:?}");
        };
        orch_store::write(&mut f.conn, |tx| {
            v4::insert_landing(
                tx,
                &NewLanding {
                    goal_id: "G3",
                    repo_id: "R1",
                    target: "main",
                    branch: "main",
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
        sha
    }

    /// Another commit on canonical main that adds `file`, as a merge of some card leaves it.
    fn merge_on_canonical(f: &RepoFixture, file: &str) -> String {
        merge_editing(f, file, |_| {})
    }

    /// As [`merge_on_canonical`], with what `edit` does to the work tree as well.
    fn merge_editing(f: &RepoFixture, file: &str, edit: impl FnOnce(&Path)) -> String {
        let work = f.source.parent().unwrap().join(format!("work-{file}"));
        git_ok(
            f.source.parent().unwrap(),
            &[
                "clone",
                "-q",
                f.canonical.to_str().unwrap(),
                work.to_str().unwrap(),
            ],
        );
        fs::write(work.join(file), "other\n").unwrap();
        edit(&work);
        git_ok(&work, &["add", "."]);
        git_ok(&work, &["commit", "-q", "-m", file]);
        git_ok(&work, &["push", "-q", "origin", "main"]);
        git_ok(&work, &["rev-parse", "HEAD"])
    }

    fn canonical_main(f: &RepoFixture) -> String {
        rev_parse_commit(&f.canonical, "refs/heads/main").unwrap()
    }

    /// The undo is on canonical main, and no landing row says that the person's branch moved.
    fn undone_on_canonical_only(f: &RepoFixture, out: &UndoLastOutcome) {
        let UndoLastOutcome::Undone { new_main_sha, .. } = out else {
            panic!("expected Undone, got {out:?}");
        };
        assert_eq!(&canonical_main(f), new_main_sha);
        let card = orch_store::read::get_card(&f.conn, "C00002")
            .unwrap()
            .unwrap();
        assert_eq!(card.state, "held");
        assert_eq!(v4::list_landings(&f.conn, "G3").unwrap().len(), 1);
        assert!(pending_undo(f).is_none());
    }

    fn pending_undo(f: &RepoFixture) -> Option<serde_json::Value> {
        orch_store::read::kv_get(&f.conn, &pending_goal_undo_key("G3")).unwrap()
    }

    #[test]
    fn undo_last_merge_never_brings_unlanded_work_of_another_goal_to_the_person() {
        let mut f = RepoFixture::new();
        let landed = land_to_main(&mut f);
        merge_on_canonical(&f, "unfinished.txt");
        // Their branch is not moved, so what they have in the folder is no reason to refuse.
        fs::write(f.source.join("dirty.txt"), "mine\n").unwrap();

        let out = undo_last(&mut f, NOW + 5.0).unwrap();
        undone_on_canonical_only(&f, &out);
        assert_eq!(rev_parse_commit(&f.source, "refs/heads/main"), Some(landed));
        assert!(!f.source.join("unfinished.txt").exists());
        assert!(f.source.join("feature_b.txt").exists());
    }

    #[test]
    fn undo_goal_never_brings_unlanded_work_of_another_goal_to_the_person() {
        let mut f = RepoFixture::new();
        let landed = land_to_main(&mut f);
        let theirs = merge_on_canonical(&f, "unfinished.txt");
        f.conn
            .execute_batch(&format!(
                "CREATE TEMP TABLE g AS SELECT * FROM goals WHERE id = 'G3';
                 UPDATE g SET id = 'G4', state = 'active', phase = 'running';
                 INSERT INTO goals SELECT * FROM g;
                 CREATE TEMP TABLE c AS SELECT * FROM cards WHERE id = 'C00002';
                 UPDATE c SET id = 'C00009', goal_id = 'G4', state = 'merged';
                 INSERT INTO cards SELECT * FROM c;
                 INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, enqueued_at, \
                 updated_at, merged_at) VALUES ('M9', 'R1', 'C00009', 'merged', '{theirs}', 1, 1, 1);"
            ))
            .unwrap();

        let out =
            execute_undo_goal(&mut f.conn, &f.canonical, Some(&f.source), "G3", NOW + 5.0).unwrap();
        assert!(
            matches!(&out, UndoGoalOutcome::LandingBlocked { branch, .. } if branch == "main"),
            "{out:?}"
        );
        assert_eq!(canonical_main(&f), theirs, "nothing is undone");
        assert_eq!(rev_parse_commit(&f.source, "refs/heads/main"), Some(landed));
        assert!(!f.source.join("unfinished.txt").exists());
    }

    #[test]
    fn undo_last_merge_follows_a_later_landing_of_another_goal_on_the_same_branch() {
        let mut f = RepoFixture::new();
        land_to_main(&mut f);
        let later = merge_on_canonical(&f, "other_goal.txt");
        // The other goal landed on the default branch too.
        git_ok(
            &f.source,
            &[
                "pull",
                "-q",
                "--ff-only",
                f.canonical.to_str().unwrap(),
                "main",
            ],
        );
        assert_eq!(rev_parse_commit(&f.source, "HEAD"), Some(later));

        let out = undo_last(&mut f, NOW + 5.0).unwrap();
        let UndoLastOutcome::Undone { new_main_sha, .. } = out else {
            panic!("expected Undone, got {out:?}");
        };
        assert_eq!(
            rev_parse_commit(&f.source, "refs/heads/main").as_deref(),
            Some(new_main_sha.as_str())
        );
        assert!(f.source.join("other_goal.txt").exists());
        assert!(!f.source.join("feature_b.txt").exists());
        let landings = v4::list_landings(&f.conn, "G3").unwrap();
        assert_eq!(landings.len(), 2);
        assert_eq!(landings[1].sha.as_deref(), Some(new_main_sha.as_str()));
    }

    #[test]
    fn undo_goal_follows_a_later_landing_of_another_goal_on_the_same_branch() {
        let mut f = RepoFixture::new();
        land_to_main(&mut f);
        merge_on_canonical(&f, "other_goal.txt");
        let canonical = f.canonical.to_str().unwrap().to_owned();
        git_ok(&f.source, &["pull", "-q", "--ff-only", &canonical, "main"]);

        let undo = |f: &mut RepoFixture, now| {
            execute_undo_goal(&mut f.conn, &f.canonical, Some(&f.source), "G3", now).unwrap()
        };
        // Something the person has not got yet would come along.
        merge_on_canonical(&f, "unfinished.txt");
        let out = undo(&mut f, NOW + 5.0);
        assert!(
            matches!(out, UndoGoalOutcome::LandingBlocked { .. }),
            "{out:?}"
        );
        git_ok(&f.source, &["pull", "-q", "--ff-only", &canonical, "main"]);

        let out = undo(&mut f, NOW + 6.0);
        assert!(matches!(out, UndoGoalOutcome::Undone { .. }), "{out:?}");
        assert_eq!(
            rev_parse_commit(&f.source, "refs/heads/main"),
            Some(canonical_main(&f))
        );
        assert!(f.source.join("other_goal.txt").exists());
        assert!(!f.source.join("feature_a.txt").exists());
    }

    /// A worker can reach the canonical repository. Nobody checked a commit it puts on main
    /// there, and a revert on top would both pass it off as known and bring it to the person.
    #[test]
    fn nothing_is_undone_on_a_main_that_somebody_else_moved() {
        let mut f = RepoFixture::new();
        let landed = land_to_main(&mut f);
        orch_store::write(&mut f.conn, |tx| {
            seed::remember_main(tx, "R1", &[Some(landed.clone())], NOW)
        })
        .unwrap();
        let theirs = merge_on_canonical(&f, "theirs.txt");

        let last = undo_last(&mut f, NOW + 5.0).unwrap();
        assert_eq!(last, UndoLastOutcome::MainMoved);
        let goal =
            execute_undo_goal(&mut f.conn, &f.canonical, Some(&f.source), "G3", NOW + 6.0).unwrap();
        assert_eq!(goal, UndoGoalOutcome::MainMoved);
        assert_eq!(canonical_main(&f), theirs);
        let source_main = rev_parse_commit(&f.source, "refs/heads/main");
        assert_eq!(source_main.as_ref(), Some(&landed));
        let reverts: i64 = f
            .conn
            .query_row(
                "SELECT COUNT(*) FROM merges WHERE revert_of IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(reverts, 0);

        // Put back, the undo goes on.
        git_ok(&f.canonical, &["update-ref", "refs/heads/main", &landed]);
        let last = undo_last(&mut f, NOW + 7.0).unwrap();
        assert!(matches!(last, UndoLastOutcome::Undone { .. }), "{last:?}");
    }

    #[test]
    fn undo_last_merge_leaves_a_deleted_or_moved_landed_branch_alone() {
        let mut deleted = RepoFixture::new();
        deleted.land_to_branch();
        git_ok(&deleted.source, &["branch", "-q", "-D", "orch/G3"]);
        let out = undo_last(&mut deleted, NOW + 5.0).unwrap();
        undone_on_canonical_only(&deleted, &out);
        assert_eq!(
            rev_parse_commit(&deleted.source, "refs/heads/orch/G3"),
            None
        );

        // Moved on, and checked out while they work there.
        let mut moved = RepoFixture::new();
        moved.land_to_branch();
        git_ok(&moved.source, &["switch", "-q", "orch/G3"]);
        fs::write(moved.source.join("human.txt"), "extra\n").unwrap();
        git_ok(&moved.source, &["add", "."]);
        git_ok(&moved.source, &["commit", "-q", "-m", "human commit"]);
        let theirs = landed_branch(&moved);
        let out = undo_last(&mut moved, NOW + 5.0).unwrap();
        undone_on_canonical_only(&moved, &out);
        assert_eq!(landed_branch(&moved), theirs);
    }

    /// The questions about the person's repository that decide whether an undo reaches it: of the
    /// Screen 0 check, and of the undo itself.
    const QUESTIONS: [&str; 7] = [
        "--show-toplevel",
        "--is-shallow",
        "--is-inside-work-tree",
        "check-ref-format",
        "symbolic-ref --quiet -- refs/heads/orch/G3",
        "refs/heads/orch/G3^{commit}",
        "worktree list",
    ];

    #[test]
    fn an_undo_of_the_last_merge_does_not_go_on_without_a_branch_git_did_not_answer_for() {
        let mut wrong = Vec::new();
        for words in QUESTIONS {
            for during_the_checks in [false, true] {
                let mut f = RepoFixture::new();
                f.land_to_branch();
                let before = (canonical_main(&f), landed_branch(&f));
                if !during_the_checks {
                    leave_unanswered(Some(words));
                }
                let out = undo_last_while(&mut f, move |_| leave_unanswered(Some(words)));
                leave_unanswered(None);
                let refused = matches!(
                    &out,
                    UndoLastOutcome::LandingBlocked {
                        branch,
                        reason: LandingBlockReason::NoAnswer { .. },
                    } if branch == "orch/G3"
                );
                let same = (canonical_main(&f), landed_branch(&f)) == before;
                if !refused || !same || pending_undo(&f).is_some() {
                    wrong.push(format!("{words}, late {during_the_checks}: {out:?}"));
                    continue;
                }
                // Pressed again, it does all of it.
                let out = undo_last(&mut f, NOW + 6.0).unwrap();
                assert!(matches!(out, UndoLastOutcome::Undone { .. }), "{out:?}");
                assert_ne!(canonical_main(&f), before.0);
                assert_eq!(landed_branch(&f), canonical_main(&f));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn an_undo_of_the_last_merge_tells_a_repository_it_may_not_change_from_one_that_is_gone() {
        let mut f = RepoFixture::new();
        f.land_to_branch();
        let before = (canonical_main(&f), landed_branch(&f));
        git_ok(&f.source, &["config", "remote.origin.promisor", "true"]);
        let out = undo_last(&mut f, NOW + 5.0).unwrap();
        let blocked = UndoLastOutcome::LandingBlocked {
            branch: "orch/G3".to_owned(),
            reason: LandingBlockReason::InvalidRepository("it is a partial clone"),
        };
        assert_eq!(out, blocked);
        assert_eq!((canonical_main(&f), landed_branch(&f)), before);
        assert!(pending_undo(&f).is_none());
        git_ok(&f.source, &["config", "--unset", "remote.origin.promisor"]);

        // Nor is a folder gone that nobody can look into.
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            let source = f.source.clone();
            fs::set_permissions(&source, fs::Permissions::from_mode(0o000)).unwrap();
            let out = undo_last(&mut f, NOW + 5.0);
            fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();
            let closed = LandingBlockReason::InvalidRepository("the folder cannot be looked into");
            assert!(
                matches!(&out, Ok(UndoLastOutcome::LandingBlocked { reason, .. }) if *reason == closed),
                "{out:?}"
            );
            assert_eq!((canonical_main(&f), landed_branch(&f)), before);
        }
        let out = undo_last(&mut f, NOW + 6.0).unwrap();
        assert!(matches!(out, UndoLastOutcome::Undone { .. }), "{out:?}");
        assert_eq!(landed_branch(&f), canonical_main(&f));

        for whole_folder in [true, false] {
            let mut f = RepoFixture::new();
            f.land_to_branch();
            let gone = if whole_folder { "" } else { ".git" };
            fs::remove_dir_all(f.source.join(gone)).unwrap();
            let out = undo_last(&mut f, NOW + 5.0).unwrap();
            undone_on_canonical_only(&f, &out);
        }
    }

    #[test]
    fn recovery_records_an_undo_the_landed_branch_has_only_once_git_says_so() {
        let mut f = RepoFixture::new();
        f.land_to_branch();
        let lock = undo_last_with_the_branch_locked(&mut f);
        fs::remove_file(lock).unwrap();
        let main = canonical_main(&f);
        let (canonical, branch) = (f.canonical.to_str().unwrap(), "main:refs/heads/orch/G3");
        git_ok(&f.source, &["fetch", "-q", canonical, branch]);

        // Not `Some(main)` is no sign that the person moved the branch.
        let has_it: &'static str = Box::leak(format!("{main} {main}").into_boxed_str());
        for words in ["refs/heads/orch/G3^{commit}", has_it] {
            for code in [None, Some(128)] {
                match code {
                    None => leave_unanswered(Some(words)),
                    Some(code) => end_with(words, code),
                }
                let waits = recover_now(&mut f, NOW + 15.0);
                leave_unanswered(None);
                assert_eq!(
                    waits.blocked_landing_sync_goals.len(),
                    1,
                    "{words} {code:?}"
                );
            }
        }
        assert_eq!(recover_now(&mut f, NOW + 25.0).synced_landing_goals, ["G3"]);
        let landings = v4::list_landings(&f.conn, "G3").unwrap();
        assert_eq!(landings.last().unwrap().sha, Some(main));
    }

    #[test]
    fn recovery_keeps_an_undo_waiting_while_git_does_not_answer_for_the_landed_branch() {
        for words in QUESTIONS {
            let mut f = RepoFixture::new();
            f.land_to_branch();
            let lock = undo_last_with_the_branch_locked(&mut f);
            fs::remove_file(lock).unwrap();
            leave_unanswered(Some(words));
            let waits = recover_now(&mut f, NOW + 15.0);
            leave_unanswered(None);
            assert_eq!(waits.blocked_landing_sync_goals.len(), 1, "{words}");
            assert!(pending_undo(&f).is_some(), "{words}");
            assert_eq!(recover_now(&mut f, NOW + 25.0).synced_landing_goals, ["G3"]);
            assert_eq!(landed_branch(&f), canonical_main(&f));
        }
    }

    #[test]
    fn a_late_undo_of_a_landed_branch_is_not_taken_for_newer_than_a_landing_after_it() {
        for whole_goal in [true, false] {
            let mut f = RepoFixture::new();
            let old = f.land_to_branch();
            let lock = f.source.join(".git/refs/heads/orch/G3.lock");
            if whole_goal {
                execute_undo_goal_with_check(
                    &mut f.conn,
                    &f.canonical,
                    Some(&f.source),
                    &FolderGuard::default(),
                    "G3",
                    NOW + 5.0,
                    |_, _| {
                        fs::write(&lock, "").unwrap();
                        Ok(true)
                    },
                )
                .unwrap();
            } else {
                undo_last_with_the_branch_locked(&mut f);
            }
            assert!(pending_undo(&f).is_some());
            fs::remove_file(&lock).unwrap();
            let undone = canonical_main(&f);

            // The goal is built again and landed before recovery comes round.
            let new = merge_on_canonical(&f, "again.txt");
            assert_eq!(f.land_to_branch_after(Some(&old), NOW + 6.0), new);

            // First whether canonical main has the undo, then whether the new landing has it.
            let since: &'static str = Box::leak(format!("{undone} {new}").into_boxed_str());
            let rows = v4::list_landings(&f.conn, "G3").unwrap().len();
            for before in [0, 1] {
                leave_one_unanswered(since, before);
                let waits = recover_now(&mut f, NOW + 6.5);
                leave_unanswered(None);
                assert_eq!(waits.blocked_landing_sync_goals.len(), 1, "{before}");
                assert!(pending_undo(&f).is_some(), "{before}");
                assert_eq!(v4::list_landings(&f.conn, "G3").unwrap().len(), rows);
            }

            recover_now(&mut f, NOW + 7.0);
            assert!(pending_undo(&f).is_none());
            assert_eq!(landed_branch(&f), new);
            let last = v4::list_landings(&f.conn, "G3").unwrap().pop().unwrap();
            assert_eq!(
                (last.state.as_str(), last.sha.as_deref()),
                ("landed", Some(new.as_str()))
            );
        }
    }

    /// The goal landed on `orch/G3`, and an undo of it whose manager died after canonical main
    /// moved, before it wrote that down.
    fn undo_nobody_wrote_down(whole_goal: bool) -> RepoFixture {
        let mut f = RepoFixture::new();
        let landed = f.land_to_branch();
        // The ids of its rows are M9 and M10, which sort the other way round as text.
        f.conn
            .execute_batch(
                "INSERT INTO id_counters (kind, last) VALUES ('M', 8); \
                 CREATE TRIGGER fail_hold BEFORE UPDATE ON cards WHEN NEW.state = 'held' \
                 BEGIN SELECT RAISE(ABORT, 'injected'); END",
            )
            .unwrap();
        let died = if whole_goal {
            execute_undo_goal(&mut f.conn, &f.canonical, Some(&f.source), "G3", NOW + 5.0).map(drop)
        } else {
            undo_last(&mut f, NOW + 5.0).map(drop)
        };
        assert!(matches!(died, Err(UndoError::Store(_))), "{died:?}");
        f.conn.execute_batch("DROP TRIGGER fail_hold").unwrap();
        assert_ne!(canonical_main(&f), landed);
        f
    }

    /// How many undo rows have `status`.
    fn reverts(f: &RepoFixture, status: &str) -> usize {
        let sql = "SELECT COUNT(*) FROM merges WHERE revert_of IS NOT NULL AND status = ?1";
        let count: i64 = f.conn.query_row(sql, [status], |r| r.get(0)).unwrap();
        usize::try_from(count).unwrap()
    }

    fn goal_state(f: &RepoFixture) -> String {
        let sql = "SELECT state FROM goals WHERE id = 'G3'";
        f.conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    /// Undo the last merge or the whole goal, with `meanwhile` done while the checks run. Why
    /// the landed branch could not follow, `None` when it did.
    fn undo_while(
        f: &mut RepoFixture,
        whole_goal: bool,
        meanwhile: impl Fn(),
    ) -> Result<Option<LandingBlockReason>, UndoError> {
        let check = |_: &Path, _| {
            meanwhile();
            Ok(true)
        };
        let (canonical, source, guard) = (&f.canonical, Some(&*f.source), FolderGuard::default());
        let (conn, at) = (&mut f.conn, NOW + 5.0);
        if whole_goal {
            match execute_undo_goal_with_check(conn, canonical, source, &guard, "G3", at, check)? {
                UndoGoalOutcome::Undone { .. } => Ok(None),
                UndoGoalOutcome::LandingSyncFailed { reason, .. } => Ok(Some(reason)),
                other => panic!("{other:?}"),
            }
        } else {
            match execute_undo_last_merge_with_check(
                conn, canonical, source, &guard, "G3", "M2", at, check,
            )? {
                UndoLastOutcome::Undone { .. } => Ok(None),
                UndoLastOutcome::LandingSyncFailed { reason, .. } => Ok(Some(reason)),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn an_undo_whose_git_was_killed_after_it_moved_main_is_done() {
        for (whole_goal, undone) in [(true, 2), (false, 1)] {
            let mut f = RepoFixture::new();
            let landed = f.land_to_branch();
            let out = undo_while(&mut f, whole_goal, || {
                kill_after("update-ref refs/heads/main")
            });
            leave_unanswered(None);
            assert_eq!(out.unwrap(), None);
            assert_ne!(canonical_main(&f), landed);
            assert_eq!(reverts(&f, "merged"), undone);
            assert!(pending_undo(&f).is_none());

            // Nor may it be written off while nobody can say where main is.
            let mut f = RepoFixture::new();
            f.land_to_branch();
            let out = undo_while(&mut f, whole_goal, || kill_after_moving("refs/heads/main"));
            leave_unanswered(None);
            assert!(matches!(out, Err(UndoError::Unsettled)), "{out:?}");
            assert_eq!(reverts(&f, "committing"), undone);
            assert!(pending_undo(&f).is_some());
            let found = recover_now(&mut f, NOW + 6.0);
            assert_eq!(found.synced_landing_goals, ["G3"]);
            assert_eq!(reverts(&f, "merged"), undone);
            assert_eq!(landed_branch(&f), canonical_main(&f));
        }
    }

    #[test]
    fn an_undo_whose_git_was_killed_after_it_moved_the_landed_branch_is_recorded_once() {
        for whole_goal in [true, false] {
            let mut f = RepoFixture::new();
            f.land_to_branch();
            let out = undo_while(&mut f, whole_goal, || {
                kill_after("update-ref --no-deref");
            });
            leave_unanswered(None);
            assert_eq!(out.unwrap(), None);
            assert_eq!(landed_branch(&f), canonical_main(&f));
            assert!(pending_undo(&f).is_none());
            assert_eq!(v4::list_landings(&f.conn, "G3").unwrap().len(), 2);
            recover_now(&mut f, NOW + 6.0);
            assert_eq!(v4::list_landings(&f.conn, "G3").unwrap().len(), 2);
        }
    }

    #[test]
    fn recovery_needs_no_history_from_before_the_undo_to_see_that_the_branch_moved_on() {
        for whole_goal in [false, true] {
            let mut f = RepoFixture::new();
            let landed = f.land_to_branch();
            if whole_goal {
                let out = undo_while(&mut f, true, || end_with("fetch --no-tags --", 128));
                leave_unanswered(None);
                assert_eq!(out.unwrap(), Some(LandingBlockReason::GitFailed));
            } else {
                leave_undo_unfetched(&mut f);
            }
            // The person goes on from there, in a folder that lacks its oldest commit.
            let tree = format!("{landed}^{{tree}}");
            let theirs = git_ok(
                &f.source,
                &["commit-tree", "-p", &landed, "-m", "mine", &tree],
            );
            git_ok(&f.source, &["update-ref", "refs/heads/orch/G3", &theirs]);
            let oldest = git_ok(&f.source, &["rev-parse", "main"]);
            let object = Path::new(".git/objects").join(&oldest[..2]);
            fs::remove_file(f.source.join(object).join(&oldest[2..])).unwrap();

            let found = recover_now(&mut f, NOW + 15.0);
            if whole_goal {
                let waits = [("G3".to_owned(), LandingBlockReason::BranchDiverged)];
                assert_eq!(found.blocked_landing_sync_goals, waits);
            } else {
                assert_eq!(found.unlanded_goals, ["G3"]);
                assert!(pending_undo(&f).is_none());
            }
            assert_eq!(landed_branch(&f), theirs);
        }
    }

    #[test]
    fn recovery_does_not_take_a_failed_look_at_the_history_for_a_no() {
        for (whole_goal, undone) in [(true, 2), (false, 1)] {
            // First about each undo row, then about the intent of the undo.
            for before in 0..=undone {
                let mut f = undo_nobody_wrote_down(whole_goal);
                let about = format!("whole goal {whole_goal}, look {before}");
                let main = canonical_main(&f);
                end_one_with("merge-base --is-ancestor", before, 128);
                let first = recover_now(&mut f, NOW + 6.0);
                leave_unanswered(None);
                assert_eq!(first.abandoned_merge_ids, Vec::<String>::new(), "{about}");
                assert_eq!(reverts(&f, "failed"), 0, "{about}");
                if before == undone {
                    let why = LandingBlockReason::NoAnswer {
                        step: "the history cannot be read",
                        why: "git ended with an error",
                    };
                    let waits = [("G3".to_owned(), why)];
                    assert_eq!(first.blocked_landing_sync_goals, waits, "{about}");
                    assert!(pending_undo(&f).is_some(), "{about}");
                } else {
                    // Not one card of it is held, and so can be sent back to work, before all
                    // of the undo is known.
                    assert_eq!(reverts(&f, "committing"), undone, "{about}");
                    assert_eq!(first.finalized_merge_ids, Vec::<String>::new(), "{about}");
                }
                // The key goes with the last row, and until then the goal is not opened again.
                assert!(pending_undo(&f).is_some(), "{about}");
                assert_eq!(first.blocked_landing_sync_goals.len(), 1, "{about}");
                assert_eq!(goal_state(&f), "done", "{about}");

                let second = recover_now(&mut f, NOW + 7.0);
                let end = if whole_goal { "active" } else { "done" };
                assert_eq!(goal_state(&f), end, "{about}");
                let done = first.finalized_merge_ids.len() + second.finalized_merge_ids.len();
                assert_eq!(done, undone, "{about}");
                let settled = first.settled_goals.len() + second.settled_goals.len();
                assert_eq!(settled, 1, "{about}");
                assert_eq!(reverts(&f, "merged"), undone, "{about}");
                assert!(pending_undo(&f).is_none(), "{about}");
                assert_eq!(
                    (canonical_main(&f), landed_branch(&f)),
                    (main.clone(), main)
                );
                assert_eq!(v4::list_landings(&f.conn, "G3").unwrap().len(), 2);
                let third = recover_now(&mut f, NOW + 8.0);
                assert_eq!(third, RecoveredReverts::default(), "{about}");
            }
        }
    }

    #[test]
    fn recovery_gives_up_an_undo_canonical_main_does_not_have() {
        for in_canonical in [true, false] {
            let mut f = undo_nobody_wrote_down(false);
            let undo = canonical_main(&f);
            // Main never moved to it, and git has the commit or not.
            git_ok(&f.canonical, &["update-ref", "refs/heads/main", &f.c2_sha]);
            if !in_canonical {
                let object = Path::new("objects").join(&undo[..2]).join(&undo[2..]);
                fs::remove_file(f.canonical.join(object)).unwrap();
            }
            let found = recover_now(&mut f, NOW + 6.0);
            assert_eq!(found.abandoned_merge_ids.len(), 1, "{in_canonical}");
            assert_eq!(reverts(&f, "failed"), 1, "{in_canonical}");
            assert!(pending_undo(&f).is_none(), "{in_canonical}");
        }
    }

    #[test]
    fn recovery_names_the_merges_that_the_undo_itself_would_have_named() {
        for on_main in [true, false] {
            let mut f = undo_nobody_wrote_down(true);
            if !on_main {
                git_ok(&f.canonical, &["update-ref", "refs/heads/main", &f.c2_sha]);
            }
            let found = recover_now(&mut f, NOW + 6.0);
            let named = |id: &str| BTreeMap::from([("G3".to_owned(), id.to_owned())]);
            let (done, failed) = if on_main {
                (named("M10"), BTreeMap::new())
            } else {
                (BTreeMap::new(), named("M2"))
            };
            assert_eq!((found.settled_goals, found.abandoned_goals), (done, failed));
            let again = recover_now(&mut f, NOW + 7.0);
            assert_eq!(again, RecoveredReverts::default(), "{on_main}");
        }
    }

    #[test]
    fn an_undo_of_the_last_merge_tells_a_deleted_branch_from_one_git_cannot_look_up() {
        // Git ends the second with 1 for a ref it cannot read as well.
        let lookups = [
            ("symbolic-ref --quiet -- refs/heads/orch/G3", 128),
            ("refs/heads/orch/G3^{commit}", 128),
            ("refs/heads/orch/G3^{commit}", 1),
        ];
        for (words, code) in lookups {
            for during_the_checks in [false, true] {
                let mut f = RepoFixture::new();
                f.land_to_branch();
                let about = format!("{words} ends with {code}, late {during_the_checks}");
                let before = (canonical_main(&f), landed_branch(&f));
                if !during_the_checks {
                    end_with(words, code);
                }
                let out = undo_last_while(&mut f, move |_| end_with(words, code));
                leave_unanswered(None);
                assert!(
                    matches!(
                        &out,
                        UndoLastOutcome::LandingBlocked {
                            branch,
                            reason: LandingBlockReason::NoAnswer { .. },
                        } if branch == "orch/G3"
                    ),
                    "{about}: {out:?}"
                );
                assert_eq!((canonical_main(&f), landed_branch(&f)), before, "{about}");
                assert!(pending_undo(&f).is_none(), "{about}");
                assert_eq!(reverts(&f, "committing") + reverts(&f, "failed"), 0);

                // Deleted for real, it is left alone.
                git_ok(&f.source, &["branch", "-q", "-D", "orch/G3"]);
                let out = undo_last(&mut f, NOW + 6.0).unwrap();
                undone_on_canonical_only(&f, &out);
            }
        }
    }

    #[test]
    fn recovery_keeps_an_undo_waiting_while_git_cannot_look_up_the_landed_branch() {
        for words in [
            "refs/heads/orch/G3^{commit}",
            "symbolic-ref --quiet -- refs/heads/orch/G3",
            "symbolic-ref --quiet HEAD",
        ] {
            let mut f = RepoFixture::new();
            if words.ends_with("HEAD") {
                land_to_main(&mut f);
            } else {
                f.land_to_branch();
            }
            leave_undo_unfetched(&mut f);
            end_with(words, 128);
            let waits = recover_now(&mut f, NOW + 15.0);
            leave_unanswered(None);
            assert_eq!(waits.blocked_landing_sync_goals.len(), 1, "{words}");
            assert!(pending_undo(&f).is_some(), "{words}");
            assert_eq!(recover_now(&mut f, NOW + 25.0).synced_landing_goals, ["G3"]);
        }
    }

    /// Undo M2 on canonical main alone: the person's repository could not fetch it.
    fn leave_undo_unfetched(f: &mut RepoFixture) {
        let out = undo_last_while(f, |_| end_with("fetch --no-tags --", 128));
        leave_unanswered(None);
        assert!(
            matches!(out, UndoLastOutcome::LandingSyncFailed { .. }),
            "{out:?}"
        );
        assert_eq!(rev_parse_commit(&f.source, &canonical_main(f)), None);
    }

    #[test]
    fn recovery_goes_on_in_a_repository_that_lacks_the_commit_of_the_undo() {
        let mut f = RepoFixture::new();
        f.land_to_branch();
        leave_undo_unfetched(&mut f);
        assert_eq!(recover_now(&mut f, NOW + 15.0).synced_landing_goals, ["G3"]);
        assert_eq!(landed_branch(&f), canonical_main(&f));

        // Nor does it wait for ever for a branch the person took elsewhere.
        let mut f = RepoFixture::new();
        f.land_to_branch();
        leave_undo_unfetched(&mut f);
        git_ok(&f.source, &["branch", "-q", "-f", "orch/G3", "main"]);
        let theirs = landed_branch(&f);
        assert_eq!(recover_now(&mut f, NOW + 15.0).unlanded_goals, ["G3"]);
        assert_eq!(landed_branch(&f), theirs);
        assert!(pending_undo(&f).is_none());
    }

    #[test]
    fn recovery_leaves_a_revert_open_until_git_says_whether_main_has_it() {
        for (whole_goal, undone) in [(true, 2), (false, 1)] {
            let mut f = undo_nobody_wrote_down(whole_goal);
            leave_unanswered(Some("merge-base --is-ancestor"));
            let waits = recover_now(&mut f, NOW + 6.0);
            leave_unanswered(None);
            assert_eq!(waits.abandoned_merge_ids, Vec::<String>::new());
            assert_eq!(waits.blocked_landing_sync_goals.len(), 1);
            assert_eq!(reverts(&f, "committing"), undone);

            let done = recover_now(&mut f, NOW + 7.0);
            assert_eq!(done.synced_landing_goals, ["G3"]);
            assert_eq!(reverts(&f, "merged"), undone);
            assert_eq!(landed_branch(&f), canonical_main(&f));
            let card = orch_store::read::get_card(&f.conn, "C00002")
                .unwrap()
                .unwrap();
            assert_eq!(card.hold_kind.as_deref(), Some("human_undo"));
        }
    }

    /// Undo M2, with `meanwhile` done in the person's folder while the checks run.
    fn undo_last_while(f: &mut RepoFixture, meanwhile: impl Fn(&Path)) -> UndoLastOutcome {
        let source = f.source.clone();
        execute_undo_last_merge_with_check(
            &mut f.conn,
            &f.canonical,
            Some(&f.source),
            &FolderGuard::default(),
            "G3",
            "M2",
            NOW + 5.0,
            move |_, _| {
                meanwhile(&source);
                Ok(true)
            },
        )
        .unwrap()
    }

    /// Undo M2 while another git command holds the landed branch, which only moving it shows.
    fn undo_last_with_the_branch_locked(f: &mut RepoFixture) -> PathBuf {
        let lock = f.source.join(".git/refs/heads/orch/G3.lock");
        let held = lock.clone();
        let out = undo_last_while(f, move |_| fs::write(&held, "").unwrap());
        assert!(
            matches!(out, UndoLastOutcome::LandingSyncFailed { .. }),
            "{out:?}"
        );
        lock
    }

    #[test]
    fn an_undo_changes_nothing_when_the_landed_branch_was_checked_out_during_the_checks() {
        let mut f = RepoFixture::new();
        f.land_to_branch();
        let (main, landed) = (canonical_main(&f), landed_branch(&f));
        let out = undo_last_while(&mut f, |source| {
            git_ok(source, &["switch", "-q", "orch/G3"]);
        });
        assert_eq!(
            out,
            UndoLastOutcome::LandingBlocked {
                branch: "orch/G3".to_owned(),
                reason: LandingBlockReason::BranchCheckedOut,
            }
        );
        assert_eq!((canonical_main(&f), landed_branch(&f)), (main, landed));
        assert!(pending_undo(&f).is_none());
    }

    fn recover_now(f: &mut RepoFixture, now: f64) -> RecoveredReverts {
        recover_pending_reverts(
            &mut f.conn,
            "R1",
            &f.canonical,
            &FolderGuard::default(),
            now,
        )
        .unwrap()
    }

    #[test]
    fn a_second_undo_waits_until_the_landed_branch_has_the_first_one() {
        let mut f = RepoFixture::new();
        f.land_to_branch();
        let lock = undo_last_with_the_branch_locked(&mut f);
        let first = canonical_main(&f);
        let intent = pending_undo(&f);
        assert!(intent.is_some());
        fs::remove_file(lock).unwrap();

        // The branch is free again, but recovery has not run yet.
        let rest =
            execute_undo_goal(&mut f.conn, &f.canonical, Some(&f.source), "G3", NOW + 6.0).unwrap();
        assert!(
            matches!(&rest, UndoGoalOutcome::LandingBlocked { branch, .. } if branch == "orch/G3"),
            "{rest:?}"
        );
        let again = merge_on_canonical(&f, "again.txt");
        f.conn
            .execute(
                "INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, \
                 expected_old_sha, enqueued_at, updated_at, merged_at) \
                 VALUES ('M50', 'R1', 'C00002', 'merged', ?1, ?2, ?3, ?3, ?3)",
                (&again, &first, NOW + 6.0),
            )
            .unwrap();
        let last = execute_undo_last_merge_with_check(
            &mut f.conn,
            &f.canonical,
            Some(&f.source),
            &FolderGuard::default(),
            "G3",
            "M50",
            NOW + 7.0,
            |_, _| Ok(true),
        )
        .unwrap();
        assert!(
            matches!(&last, UndoLastOutcome::LandingBlocked { branch, .. } if branch == "orch/G3"),
            "{last:?}"
        );
        assert_eq!(pending_undo(&f), intent);
        assert_eq!(canonical_main(&f), again);

        assert_eq!(recover_now(&mut f, NOW + 15.0).synced_landing_goals, ["G3"]);
        assert_eq!(landed_branch(&f), first);
        assert!(pending_undo(&f).is_none());
        let rest = execute_undo_goal(&mut f.conn, &f.canonical, Some(&f.source), "G3", NOW + 16.0)
            .unwrap();
        assert!(matches!(rest, UndoGoalOutcome::Undone { .. }), "{rest:?}");
    }

    #[test]
    fn recovery_stops_waiting_for_a_landed_branch_the_person_moved_on() {
        let mut f = RepoFixture::new();
        f.land_to_branch();
        let lock = undo_last_with_the_branch_locked(&mut f);
        assert_eq!(
            recover_now(&mut f, NOW + 15.0)
                .blocked_landing_sync_goals
                .len(),
            1
        );
        fs::remove_file(lock).unwrap();
        git_ok(&f.source, &["switch", "-q", "orch/G3"]);
        fs::write(f.source.join("human.txt"), "extra\n").unwrap();
        git_ok(&f.source, &["add", "."]);
        git_ok(&f.source, &["commit", "-q", "-m", "human commit"]);
        let theirs = landed_branch(&f);

        assert_eq!(recover_now(&mut f, NOW + 25.0).unlanded_goals, ["G3"]);
        assert_eq!(landed_branch(&f), theirs);
        assert_eq!(v4::list_landings(&f.conn, "G3").unwrap().len(), 1);
        assert!(pending_undo(&f).is_none());
    }

    #[test]
    fn undo_goal_reverts_all_merges_fast_forwards_landed_branch_and_resets_goal_phase() {
        let mut f = RepoFixture::new();
        let sha = f.land_to_branch();
        assert_eq!(sha, f.c2_sha);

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
        assert!(landing::is_ancestor(&f.source, &f.c2_sha, &new_main_sha));
        assert!(landing::is_ancestor(&f.source, &f.c1_sha, &new_main_sha));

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
        assert_eq!(landings[1].target, "branch");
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
    fn undo_goal_fast_forwards_default_main_target_and_blocks_dirty_worktree() {
        let mut f = RepoFixture::new();
        let landed = land(&LandingRequest {
            goal_id: "G3",
            canonical_repo: &f.canonical,
            source_repo: &f.source,
            default_branch: "main",
            target: LandingTarget::Main,
            branch: None,
            last_landed_branch_sha: None,
            guard: &FolderGuard::default(),
        })
        .unwrap();
        let LandingOutcome::Landed { ref_name, sha, .. } = landed else {
            panic!("expected main landing, got {landed:?}");
        };
        assert_eq!(ref_name, "main");
        assert_eq!(sha, f.c2_sha);
        orch_store::write(&mut f.conn, |tx| {
            v4::insert_landing(
                tx,
                &NewLanding {
                    goal_id: "G3",
                    repo_id: "R1",
                    target: "main",
                    branch: "main",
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

        // Dirty checked-out main blocks undo_goal before mutating canonical/DB.
        let main_before = rev_parse_commit(&f.canonical, "refs/heads/main").unwrap();
        fs::write(f.source.join("dirty.txt"), "untracked\n").unwrap();
        let blocked =
            execute_undo_goal(&mut f.conn, &f.canonical, Some(&f.source), "G3", NOW + 1.0).unwrap();
        assert_eq!(
            blocked,
            UndoGoalOutcome::LandingBlocked {
                branch: "main".to_owned(),
                reason: LandingBlockReason::DirtyWorktree,
            }
        );
        assert_eq!(
            rev_parse_commit(&f.canonical, "refs/heads/main").as_deref(),
            Some(main_before.as_str())
        );

        // Clean worktree succeeds and fast-forwards checked-out main with the revert commits.
        fs::remove_file(f.source.join("dirty.txt")).unwrap();
        let ok =
            execute_undo_goal(&mut f.conn, &f.canonical, Some(&f.source), "G3", NOW + 2.0).unwrap();
        let UndoGoalOutcome::Undone {
            new_main_sha,
            reverted_branch,
            ..
        } = ok
        else {
            panic!("expected Undone, got {ok:?}");
        };
        assert_eq!(reverted_branch.as_deref(), Some("main"));
        assert_eq!(
            rev_parse_commit(&f.source, "refs/heads/main").as_deref(),
            Some(new_main_sha.as_str())
        );
        assert!(!f.source.join("feature_a.txt").exists());
        assert!(!f.source.join("feature_b.txt").exists());
        let landings = v4::list_landings(&f.conn, "G3").unwrap();
        assert_eq!(landings.len(), 2);
        assert_eq!(landings[1].target, "main");
        assert_eq!(landings[1].branch, "main");
        assert_eq!(landings[1].state, "reverted");
    }

    #[test]
    fn db_query_only_failure_leaves_canonical_main_and_merges_untouched() {
        let mut f = RepoFixture::new();
        let main_before = rev_parse_commit(&f.canonical, "refs/heads/main").unwrap();
        f.conn.execute_batch("PRAGMA query_only = ON;").unwrap();

        let err =
            execute_undo_last_merge(&mut f.conn, &f.canonical, "G3", "M2", NOW + 1.0).unwrap_err();
        assert!(matches!(err, UndoError::Store(_)));

        // Canonical main must NOT have moved when SQLite refused writes.
        assert_eq!(
            rev_parse_commit(&f.canonical, "refs/heads/main").as_deref(),
            Some(main_before.as_str())
        );
        let merge_count: i64 = f
            .conn
            .query_row("SELECT COUNT(*) FROM merges", [], |r| r.get(0))
            .unwrap();
        assert_eq!(merge_count, 2);

        // Once writable again, undo succeeds cleanly without duplicate reverts.
        f.conn.execute_batch("PRAGMA query_only = OFF;").unwrap();
        let ok = execute_undo_last_merge(&mut f.conn, &f.canonical, "G3", "M2", NOW + 2.0).unwrap();
        assert!(matches!(ok, UndoLastOutcome::Undone { .. }));
    }

    #[test]
    fn recover_pending_reverts_reconciles_crash_before_and_after_update_ref() {
        // Case 1: crash AFTER writing `committing` row, BEFORE canonical update-ref -> abandon.
        let mut f1 = RepoFixture::new();
        let main_before = rev_parse_commit(&f1.canonical, "refs/heads/main").unwrap();
        let fake_sha = "1111111111111111111111111111111111111111";
        orch_store::write(&mut f1.conn, |tx| {
            v4::insert_revert_merge(
                tx,
                &NewRevertMerge {
                    id: "M90",
                    repo_id: "R1",
                    goal_id: "G3",
                    card_id: "C00002",
                    status: "committing",
                    revert_of: "M2",
                    now: NOW,
                },
            )?;
            tx.execute(
                "UPDATE merges SET expected_old_sha = ?1, candidate_sha = ?2 WHERE id = 'M90'",
                (&main_before, fake_sha),
            )?;
            Ok(())
        })
        .unwrap();
        let rec1 = recover_pending_reverts(
            &mut f1.conn,
            "R1",
            &f1.canonical,
            &FolderGuard::default(),
            NOW + 1.0,
        )
        .unwrap();
        assert_eq!(rec1.abandoned_merge_ids, vec!["M90"]);
        assert!(rec1.finalized_merge_ids.is_empty());
        // Retry now succeeds cleanly.
        let retry =
            execute_undo_last_merge(&mut f1.conn, &f1.canonical, "G3", "M2", NOW + 2.0).unwrap();
        assert!(matches!(retry, UndoLastOutcome::Undone { .. }));

        // Case 2: crash AFTER canonical update-ref, BEFORE finalizing `committing` -> finalize
        // without creating a duplicate revert commit.
        let mut f2 = RepoFixture::new();
        let target = match plan_undo_last_merge(&f2.conn, "G3", "M2").unwrap() {
            UndoLastPlan::Ready(t) => t,
            other => panic!("expected Ready, got {other:?}"),
        };
        let who = CommitIdentity::manager();
        let prepared =
            match prepare_revert_commits(&f2.conn, &f2.canonical, &[target], &who).unwrap() {
                PrepareResult::Ready(p) => p,
                _ => panic!("expected prepared revert"),
            };
        orch_store::write(&mut f2.conn, |tx| {
            v4::insert_revert_merge(
                tx,
                &NewRevertMerge {
                    id: "M91",
                    repo_id: "R1",
                    goal_id: "G3",
                    card_id: "C00002",
                    status: "committing",
                    revert_of: "M2",
                    now: NOW,
                },
            )?;
            tx.execute(
                "UPDATE merges SET expected_old_sha = ?1, candidate_sha = ?2 WHERE id = 'M91'",
                (&prepared.steps[0].old_sha, &prepared.steps[0].new_sha),
            )?;
            Ok(())
        })
        .unwrap();
        assert!(apply_prepared_to_canonical(&f2.canonical, &prepared).unwrap() == Some(true));

        let rec2 = recover_pending_reverts(
            &mut f2.conn,
            "R1",
            &f2.canonical,
            &FolderGuard::default(),
            NOW + 1.0,
        )
        .unwrap();
        assert_eq!(rec2.finalized_merge_ids, vec!["M91"]);
        assert!(rec2.abandoned_merge_ids.is_empty());
        let c2 = orch_store::read::get_card(&f2.conn, "C00002")
            .unwrap()
            .unwrap();
        assert_eq!(c2.state, "held");
        assert_eq!(c2.hold_kind.as_deref(), Some("human_undo"));
        // Subsequent undo_last_merge(M2) is Stale -> zero duplicate revert commits!
        assert_eq!(
            execute_undo_last_merge(&mut f2.conn, &f2.canonical, "G3", "M2", NOW + 2.0).unwrap(),
            UndoLastOutcome::Stale
        );
    }

    #[test]
    fn checked_out_landed_branch_blocks_before_mutation_and_succeeds_after_switch_back() {
        let mut f = RepoFixture::new();
        let landed_sha = f.land_to_branch();
        let main_before = rev_parse_commit(&f.canonical, "refs/heads/main").unwrap();

        // User switches to `orch/G3` in source repo.
        git_ok(&f.source, &["switch", "-q", "orch/G3"]);

        let blocked =
            execute_undo_goal(&mut f.conn, &f.canonical, Some(&f.source), "G3", NOW + 5.0).unwrap();
        assert_eq!(
            blocked,
            UndoGoalOutcome::LandingBlocked {
                branch: "orch/G3".to_owned(),
                reason: LandingBlockReason::BranchCheckedOut,
            }
        );

        // Neither canonical main, source orch/G3, nor DB changed.
        assert_eq!(
            rev_parse_commit(&f.canonical, "refs/heads/main").as_deref(),
            Some(main_before.as_str())
        );
        assert_eq!(
            rev_parse_commit(&f.source, "refs/heads/orch/G3").as_deref(),
            Some(landed_sha.as_str())
        );
        let goal = orch_store::read::get_goal(&f.conn, "G3").unwrap().unwrap();
        assert_eq!(goal.state, "done");
        assert_eq!(v4::list_landings(&f.conn, "G3").unwrap().len(), 1);

        // Switching back to main makes retry succeed cleanly.
        git_ok(&f.source, &["switch", "-q", "main"]);
        let retried =
            execute_undo_goal(&mut f.conn, &f.canonical, Some(&f.source), "G3", NOW + 6.0).unwrap();
        let UndoGoalOutcome::Undone {
            reverted_branch,
            new_main_sha,
            ..
        } = retried
        else {
            panic!("expected Undone on retry, got {retried:?}");
        };
        assert_eq!(reverted_branch.as_deref(), Some("orch/G3"));
        assert_eq!(
            rev_parse_commit(&f.source, "refs/heads/orch/G3").as_deref(),
            Some(new_main_sha.as_str())
        );
    }

    #[test]
    fn symbolic_ref_and_diverged_landed_branch_are_blocked_without_mutation() {
        // 1. Diverged landed branch (user committed on orch/G3 after landing).
        let mut f1 = RepoFixture::new();
        f1.land_to_branch();
        let main_before = rev_parse_commit(&f1.canonical, "refs/heads/main").unwrap();
        git_ok(&f1.source, &["switch", "-q", "orch/G3"]);
        fs::write(f1.source.join("human.txt"), "extra\n").unwrap();
        git_ok(&f1.source, &["add", "."]);
        git_ok(&f1.source, &["commit", "-q", "-m", "human commit"]);
        git_ok(&f1.source, &["switch", "-q", "main"]);
        let out = execute_undo_goal(
            &mut f1.conn,
            &f1.canonical,
            Some(&f1.source),
            "G3",
            NOW + 5.0,
        )
        .unwrap();
        assert_eq!(
            out,
            UndoGoalOutcome::LandingBlocked {
                branch: "orch/G3".to_owned(),
                reason: LandingBlockReason::BranchDiverged,
            }
        );
        assert_eq!(
            rev_parse_commit(&f1.canonical, "refs/heads/main").as_deref(),
            Some(main_before.as_str())
        );

        // 2. Symbolic ref at refs/heads/orch/G3 is blocked.
        let mut f2 = RepoFixture::new();
        f2.land_to_branch();
        git_ok(
            &f2.source,
            &["symbolic-ref", "refs/heads/orch/G3", "refs/heads/main"],
        );
        let out2 = execute_undo_goal(
            &mut f2.conn,
            &f2.canonical,
            Some(&f2.source),
            "G3",
            NOW + 5.0,
        )
        .unwrap();
        assert_eq!(
            out2,
            UndoGoalOutcome::LandingBlocked {
                branch: "orch/G3".to_owned(),
                reason: LandingBlockReason::SymbolicRef,
            }
        );
    }

    #[test]
    fn undo_goal_rejects_active_running_goal_without_mutating_refs_or_db() {
        let mut f = RepoFixture::new();
        let landed_sha = f.land_to_branch();
        let main_before = rev_parse_commit(&f.canonical, "refs/heads/main").unwrap();

        // Transition G3 to active/running (disallowed by DESIGN.md §25.0 / U58).
        orch_store::write(&mut f.conn, |tx| {
            tx.execute(
                "UPDATE goals SET state = 'active', updated_at = ?1 WHERE id = 'G3'",
                [NOW],
            )?;
            v4::set_goal_phase(tx, "G3", "running", NOW)
        })
        .unwrap();

        assert_eq!(plan_undo_goal(&f.conn, "G3").unwrap(), UndoGoalPlan::Stale);
        assert_eq!(
            execute_undo_goal(&mut f.conn, &f.canonical, Some(&f.source), "G3", NOW + 1.0).unwrap(),
            UndoGoalOutcome::Stale
        );

        // Canonical main, source orch/G3, merges, and landings remain untouched.
        assert_eq!(
            rev_parse_commit(&f.canonical, "refs/heads/main").as_deref(),
            Some(main_before.as_str())
        );
        assert_eq!(
            rev_parse_commit(&f.source, "refs/heads/orch/G3").as_deref(),
            Some(landed_sha.as_str())
        );
        let merge_count: i64 = f
            .conn
            .query_row("SELECT COUNT(*) FROM merges", [], |r| r.get(0))
            .unwrap();
        assert_eq!(merge_count, 2);
        assert_eq!(v4::list_landings(&f.conn, "G3").unwrap().len(), 1);
    }

    #[test]
    fn a_revert_is_by_the_person_whose_folder_it_reaches() {
        let mut f = RepoFixture::new();
        git_ok(&f.source, &["config", "user.name", "Kim"]);
        git_ok(&f.source, &["config", "user.email", "kim@example.com"]);
        let who = |f: &RepoFixture| {
            git_ok(
                &f.canonical,
                &["log", "-1", "--format=%an <%ae>|%cn", "main"],
            )
        };
        let out = execute_undo_last_merge_with_check(
            &mut f.conn,
            &f.canonical,
            Some(&f.source),
            &FolderGuard::default(),
            "G3",
            "M2",
            NOW + 1.0,
            |_, _| Ok(true),
        );
        assert!(matches!(out, Ok(UndoLastOutcome::Undone { .. })));
        assert_eq!(who(&f), "Kim <kim@example.com>|Kim");

        git_ok(&f.source, &["config", "user.name", "Lee"]);
        let out = execute_undo_goal_with_check(
            &mut f.conn,
            &f.canonical,
            Some(&f.source),
            &FolderGuard::default(),
            "G3",
            NOW + 2.0,
            |_, _| Ok(true),
        );
        assert!(matches!(out, Ok(UndoGoalOutcome::Undone { .. })));
        assert_eq!(who(&f), "Lee <kim@example.com>|Lee");
    }

    #[test]
    fn deterministic_check_failure_blocks_undo_without_mutating_canonical_or_db() {
        let mut f = RepoFixture::new();
        let main_before = rev_parse_commit(&f.canonical, "refs/heads/main").unwrap();

        let out = execute_undo_last_merge_with_check(
            &mut f.conn,
            &f.canonical,
            None,
            &FolderGuard::default(),
            "G3",
            "M2",
            NOW + 1.0,
            |_, _| Ok(false),
        )
        .unwrap();
        assert_eq!(out, UndoLastOutcome::ChecksFailed);
        assert_eq!(
            rev_parse_commit(&f.canonical, "refs/heads/main").as_deref(),
            Some(main_before.as_str())
        );
        let merge_count: i64 = f
            .conn
            .query_row("SELECT COUNT(*) FROM merges", [], |r| r.get(0))
            .unwrap();
        assert_eq!(merge_count, 2);

        // Goal-wide undo check failure also preserves canonical ref and DB.
        let out_goal = execute_undo_goal_with_check(
            &mut f.conn,
            &f.canonical,
            Some(&f.source),
            &FolderGuard::default(),
            "G3",
            NOW + 2.0,
            |_, _| Ok(false),
        )
        .unwrap();
        assert_eq!(out_goal, UndoGoalOutcome::ChecksFailed);
        assert_eq!(
            rev_parse_commit(&f.canonical, "refs/heads/main").as_deref(),
            Some(main_before.as_str())
        );
        let merge_count_after: i64 = f
            .conn
            .query_row("SELECT COUNT(*) FROM merges", [], |r| r.get(0))
            .unwrap();
        assert_eq!(merge_count_after, 2);
    }

    #[test]
    fn recover_pending_reverts_is_scoped_to_matching_repo_only() {
        let mut f1 = RepoFixture::new();
        let f2 = RepoFixture::new();

        // Register a second repo R2 in f1's DB pointing to f2's canonical repo, with a committing
        // revert whose candidate commit is ALREADY on R2's canonical main (crash after update-ref).
        let r2_main = rev_parse_commit(&f2.canonical, "refs/heads/main").unwrap();
        orch_store::write(&mut f1.conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R2', ?1, ?2, 'main', ?3)",
                (
                    f2.source.to_str().unwrap(),
                    f2.canonical.to_str().unwrap(),
                    NOW - 100.0,
                ),
            )?;
            orch_store::work::insert_goal(
                tx,
                &orch_store::work::NewGoal {
                    id: "G4",
                    repo_id: "R2",
                    prompt: "second repo goal",
                    state: "done",
                    milestone: None,
                    allowed_effects: &[],
                    created_at: Some(NOW - 90.0),
                },
                NOW - 90.0,
            )?;
            orch_store::work::insert_lineage(tx, "L20", "R2", &[], &[], NOW - 90.0)?;
            let spec = serde_json::json!({});
            orch_store::work::insert_cards(
                tx,
                &[orch_store::work::NewCard {
                    id: "C00010",
                    goal_id: "G4",
                    repo_id: "R2",
                    lineage_id: "L20",
                    slug: "r2-card",
                    kind: "code",
                    spec: &spec,
                    depends_on: &[],
                    state: "merged",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: None,
                    hold_kind: None,
                    created_at: Some(NOW - 80.0),
                }],
                NOW - 80.0,
            )?;
            tx.execute(
                "INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, expected_old_sha, \
                 enqueued_at, updated_at, merged_at) \
                 VALUES ('M10', 'R2', 'C00010', 'merged', ?1, ?1, ?2, ?2, ?2)",
                (&r2_main, NOW - 50.0),
            )?;
            v4::insert_revert_merge(
                tx,
                &v4::NewRevertMerge {
                    id: "M11",
                    repo_id: "R2",
                    goal_id: "G4",
                    card_id: "C00010",
                    revert_of: "M10",
                    status: "committing",
                    now: NOW - 5.0,
                },
            )?;
            tx.execute(
                "UPDATE merges SET expected_old_sha = ?1, candidate_sha = ?1 WHERE id = 'M11'",
                [&r2_main],
            )?;
            Ok(())
        })
        .unwrap();

        // Mismatched repo_id vs canonical path is rejected.
        assert!(matches!(
            recover_pending_reverts(
                &mut f1.conn,
                "R1",
                &f2.canonical,
                &FolderGuard::default(),
                NOW
            ),
            Err(UndoError::Invalid(_))
        ));

        // Recovering R1 must NOT touch R2's committing revert M11.
        let rec_r1 = recover_pending_reverts(
            &mut f1.conn,
            "R1",
            &f1.canonical,
            &FolderGuard::default(),
            NOW + 1.0,
        )
        .unwrap();
        assert!(rec_r1.finalized_merge_ids.is_empty());
        assert!(rec_r1.abandoned_merge_ids.is_empty());
        let status_after_r1: String = f1
            .conn
            .query_row("SELECT status FROM merges WHERE id = 'M11'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(status_after_r1, "committing");

        // Recovering R2 finalizes M11 cleanly because r2_main is on R2's canonical main.
        let rec_r2 = recover_pending_reverts(
            &mut f1.conn,
            "R2",
            &f2.canonical,
            &FolderGuard::default(),
            NOW + 2.0,
        )
        .unwrap();
        assert_eq!(rec_r2.finalized_merge_ids, vec!["M11"]);
        assert!(rec_r2.abandoned_merge_ids.is_empty());
        let status_after_r2: String = f1
            .conn
            .query_row("SELECT status FROM merges WHERE id = 'M11'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(status_after_r2, "merged");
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

    /// Only exit code 1 of `git revert` can be a conflict.
    #[test]
    fn a_revert_that_was_cut_off_or_failed_is_no_conflict_and_changes_nothing() {
        for whole_goal in [true, false] {
            for code in [None, Some(128), Some(-9)] {
                let mut f = RepoFixture::new();
                let before = (canonical_main(&f), f.conn.total_changes());
                match code {
                    None => leave_one_unanswered("revert --no-edit", 0),
                    Some(code) => end_one_with("revert --no-edit", 0, code),
                }
                let out = undo_while(&mut f, whole_goal, || panic!("nothing to check"));
                leave_unanswered(None);
                assert!(
                    matches!(out, Err(UndoError::GitFailed("git revert failed"))),
                    "{code:?} {out:?}"
                );
                assert_eq!((canonical_main(&f), f.conn.total_changes()), before);
            }
        }
    }

    /// `git revert` ends with 1 on a conflict, and also when a later merge already took the
    /// change back and there is nothing to commit.
    #[test]
    fn an_undo_of_a_change_that_is_gone_already_is_no_conflict() {
        let unmerged = Some("ls-files --unmerged");
        for whole_goal in [true, false] {
            for (later, unanswered, want) in [
                (None, None, "Err(GitFailed"),
                (Some("beta\n"), None, "Ok(Undone"),
                (Some("gamma\n"), None, "Ok(Conflict"),
                (Some("gamma\n"), unmerged, "Err(GitFailed"),
            ] {
                let mut f = RepoFixture::new();
                merge_editing(&f, "other.txt", |work| {
                    let file = work.join("feature_b.txt");
                    match later {
                        Some(text) => fs::write(file, text).unwrap(),
                        None => fs::remove_file(file).unwrap(),
                    }
                });
                let before = (canonical_main(&f), f.conn.total_changes());
                leave_unanswered(unanswered);
                let (conn, at) = (&mut f.conn, NOW + 5.0);
                let out = if whole_goal {
                    let out = execute_undo_goal(conn, &f.canonical, None, "G3", at);
                    format!("{out:?}")
                } else {
                    let out = execute_undo_last_merge(conn, &f.canonical, "G3", "M2", at);
                    format!("{out:?}")
                };
                leave_unanswered(None);
                assert!(out.starts_with(want), "{whole_goal} {later:?} {out}");
                let same = (canonical_main(&f), f.conn.total_changes()) == before;
                assert_eq!(same, want != "Ok(Undone", "{whole_goal} {later:?}");
                git_ok(&f.canonical, &["cat-file", "-e", "main:other.txt"]);
            }
        }
    }

    #[test]
    fn recover_pending_reverts_completes_interrupted_goal_undo_idempotently() {
        let mut f = RepoFixture::new();
        // Land G3 onto orch/G3 branch and move G3 to done/landed.
        let landed = landing::land(&landing::LandingRequest {
            goal_id: "G3",
            canonical_repo: &f.canonical,
            source_repo: &f.source,
            default_branch: "main",
            target: orch_contract::LandingTarget::Branch,
            branch: None,
            last_landed_branch_sha: None,
            guard: &FolderGuard::default(),
        })
        .unwrap();
        let landing::LandingOutcome::Landed { ref_name, sha, .. } = landed else {
            panic!("expected branch landing, got {landed:?}");
        };
        orch_store::write(&mut f.conn, |tx| {
            v4::insert_landing(
                tx,
                &NewLanding {
                    goal_id: "G3",
                    repo_id: "R1",
                    target: "branch",
                    branch: &ref_name,
                    remote: None,
                    sha: Some(&sha),
                    state: "landed",
                    undo_of_merge_id: None,
                    now: NOW + 1.0,
                },
            )?;
            tx.execute(
                "UPDATE goals SET state = 'done', phase = 'landed', updated_at = ?1 WHERE id = 'G3'",
                [NOW + 1.0],
            )?;
            Ok(())
        })
        .unwrap();

        // Inject a failure on the final DB transaction's `UPDATE goals SET state = 'active'`.
        f.conn
            .execute(
                "CREATE TRIGGER fail_goal_reactivate BEFORE UPDATE ON goals \
                 WHEN NEW.state = 'active' \
                 BEGIN SELECT RAISE(ABORT, 'injected goal restore failure'); END",
                [],
            )
            .unwrap();

        let err = execute_undo_goal_with_check(
            &mut f.conn,
            &f.canonical,
            Some(&f.source),
            &FolderGuard::default(),
            "G3",
            NOW + 10.0,
            |_, _| Ok(true),
        );
        assert!(matches!(err, Err(UndoError::Store(_))));

        // Canonical main and orch/G3 already moved, while G3 is still done/landed in DB.
        let new_main = rev_parse_commit(&f.canonical, "refs/heads/main").unwrap();
        assert_eq!(
            rev_parse_commit(&f.source, "refs/heads/orch/G3").as_deref(),
            Some(new_main.as_str())
        );
        let (st_before, ph_before): (String, String) = f
            .conn
            .query_row("SELECT state, phase FROM goals WHERE id = 'G3'", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((st_before.as_str(), ph_before.as_str()), ("done", "landed"));

        // Drop trigger and run restart recovery: must finalize both reverts, restore G3 to
        // active/running, and record exactly one reverted landing row matching orch/G3.
        f.conn
            .execute("DROP TRIGGER fail_goal_reactivate", [])
            .unwrap();
        let rec1 = recover_pending_reverts(
            &mut f.conn,
            "R1",
            &f.canonical,
            &FolderGuard::default(),
            NOW + 20.0,
        )
        .unwrap();
        assert_eq!(rec1.finalized_merge_ids.len(), 2);
        assert!(rec1.abandoned_merge_ids.is_empty());

        let (st_after, ph_after): (String, String) = f
            .conn
            .query_row("SELECT state, phase FROM goals WHERE id = 'G3'", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(
            (st_after.as_str(), ph_after.as_str()),
            ("active", "running")
        );
        let landings_after_1 = v4::list_landings(&f.conn, "G3").unwrap();
        let reverted_rows_1: Vec<_> = landings_after_1
            .iter()
            .filter(|r| r.state == "reverted")
            .collect();
        assert_eq!(reverted_rows_1.len(), 1);
        assert_eq!(reverted_rows_1[0].branch, "orch/G3");
        assert_eq!(reverted_rows_1[0].sha.as_deref(), Some(new_main.as_str()));

        // Calling recover_pending_reverts again is strictly idempotent with zero duplicates.
        let rec2 = recover_pending_reverts(
            &mut f.conn,
            "R1",
            &f.canonical,
            &FolderGuard::default(),
            NOW + 30.0,
        )
        .unwrap();
        assert!(rec2.finalized_merge_ids.is_empty());
        assert!(rec2.abandoned_merge_ids.is_empty());
        let reverted_count_2 = v4::list_landings(&f.conn, "G3")
            .unwrap()
            .into_iter()
            .filter(|r| r.state == "reverted")
            .count();
        assert_eq!(reverted_count_2, 1);
    }

    #[test]
    fn recover_pending_reverts_preserves_unsynced_landing_intent_and_retries_safely() {
        let mut f = RepoFixture::new();
        let landed = landing::land(&landing::LandingRequest {
            goal_id: "G3",
            canonical_repo: &f.canonical,
            source_repo: &f.source,
            default_branch: "main",
            target: orch_contract::LandingTarget::Branch,
            branch: None,
            last_landed_branch_sha: None,
            guard: &FolderGuard::default(),
        })
        .unwrap();
        let landing::LandingOutcome::Landed {
            ref_name,
            sha: old_branch_sha,
            ..
        } = landed
        else {
            panic!("expected branch landing, got {landed:?}");
        };
        orch_store::write(&mut f.conn, |tx| {
            v4::insert_landing(
                tx,
                &NewLanding {
                    goal_id: "G3",
                    repo_id: "R1",
                    target: "branch",
                    branch: &ref_name,
                    remote: None,
                    sha: Some(&old_branch_sha),
                    state: "landed",
                    undo_of_merge_id: None,
                    now: NOW + 1.0,
                },
            )?;
            tx.execute(
                "UPDATE goals SET state = 'done', phase = 'landed', updated_at = ?1 WHERE id = 'G3'",
                [NOW + 1.0],
            )?;
            Ok(())
        })
        .unwrap();

        // Fail final DB tx AND lock `refs/heads/orch/G3.lock` inside the check callback so
        // canonical main advances while the source branch cannot move yet.
        f.conn
            .execute(
                "CREATE TRIGGER fail_goal_reactivate_unsynced BEFORE UPDATE ON goals \
                 WHEN NEW.state = 'active' \
                 BEGIN SELECT RAISE(ABORT, 'injected goal restore failure'); END",
                [],
            )
            .unwrap();
        let lock_path = f.source.join(".git/refs/heads/orch/G3.lock");
        let lock_for_cb = lock_path.clone();
        let err = execute_undo_goal_with_check(
            &mut f.conn,
            &f.canonical,
            Some(&f.source),
            &FolderGuard::default(),
            "G3",
            NOW + 10.0,
            move |_, _| {
                fs::create_dir_all(lock_for_cb.parent().unwrap()).unwrap();
                fs::write(&lock_for_cb, b"locked").unwrap();
                Ok(true)
            },
        );
        assert!(matches!(err, Err(UndoError::Store(_))));

        // Canonical moved, source orch/G3 is STILL at old_branch_sha.
        let new_main = rev_parse_commit(&f.canonical, "refs/heads/main").unwrap();
        assert_ne!(new_main, old_branch_sha);
        assert_eq!(
            rev_parse_commit(&f.source, "refs/heads/orch/G3").as_deref(),
            Some(old_branch_sha.as_str())
        );

        // Drop DB trigger but KEEP the ref lock: recovery #1 finalizes canonical reverts and
        // restores G3 to active/running, but MUST keep `undo_goal_pending:G3` and report the
        // blocked landing sync without inserting a fake `reverted` row.
        f.conn
            .execute("DROP TRIGGER fail_goal_reactivate_unsynced", [])
            .unwrap();
        let rec1 = recover_pending_reverts(
            &mut f.conn,
            "R1",
            &f.canonical,
            &FolderGuard::default(),
            NOW + 20.0,
        )
        .unwrap();
        assert_eq!(rec1.finalized_merge_ids.len(), 2);
        assert!(rec1.synced_landing_goals.is_empty());
        assert_eq!(rec1.blocked_landing_sync_goals.len(), 1);
        assert_eq!(rec1.blocked_landing_sync_goals[0].0, "G3");
        assert!(
            orch_store::read::kv_get(&f.conn, &pending_goal_undo_key("G3"))
                .unwrap()
                .is_some(),
            "pending goal undo intent must remain until source landing sync succeeds"
        );
        assert_eq!(
            v4::list_landings(&f.conn, "G3")
                .unwrap()
                .iter()
                .filter(|r| r.state == "reverted")
                .count(),
            0
        );

        // Release ref lock: recovery #2 re-validates safety guards, fast-forwards orch/G3 to
        // new_main, records exactly one `reverted` landing row, and clears the pending intent.
        fs::remove_file(&lock_path).unwrap();
        let rec2 = recover_pending_reverts(
            &mut f.conn,
            "R1",
            &f.canonical,
            &FolderGuard::default(),
            NOW + 30.0,
        )
        .unwrap();
        assert!(rec2.finalized_merge_ids.is_empty());
        assert_eq!(rec2.synced_landing_goals, vec!["G3"]);
        assert!(rec2.blocked_landing_sync_goals.is_empty());
        // Whoever undid the goal saw nothing move then, and is told now.
        let told = crate::manager::finish::taken_back(&f.conn, "G3");
        let [
            orch_contract::UxEventBody::Landing { state, .. },
            orch_contract::UxEventBody::Banner { banner },
        ] = &told[..]
        else {
            panic!("{told:?}");
        };
        assert_eq!(*state, orch_contract::LandingStateKind::Reverted);
        assert_eq!(
            banner.message.key,
            orch_contract::MessageKey::BriefLandingRevertedBranch
        );
        assert_eq!(
            rev_parse_commit(&f.source, "refs/heads/orch/G3").as_deref(),
            Some(new_main.as_str())
        );
        assert!(
            orch_store::read::kv_get(&f.conn, &pending_goal_undo_key("G3"))
                .unwrap()
                .is_none()
        );
        let reverted_after_2: Vec<_> = v4::list_landings(&f.conn, "G3")
            .unwrap()
            .into_iter()
            .filter(|r| r.state == "reverted")
            .collect();
        assert_eq!(reverted_after_2.len(), 1);
        assert_eq!(reverted_after_2[0].sha.as_deref(), Some(new_main.as_str()));

        // Recovery #3 is a no-op with zero duplicates.
        let rec3 = recover_pending_reverts(
            &mut f.conn,
            "R1",
            &f.canonical,
            &FolderGuard::default(),
            NOW + 40.0,
        )
        .unwrap();
        assert_eq!(rec3, RecoveredReverts::default());
        assert_eq!(
            v4::list_landings(&f.conn, "G3")
                .unwrap()
                .iter()
                .filter(|r| r.state == "reverted")
                .count(),
            1
        );
    }

    /// A lured source whose checked-out `main` an earlier main landing moved to the canonical
    /// commit, and a store, outside the orch roots, that records goal G1's one merge of that
    /// commit and the landing.
    fn lured_landed(lure: Lure) -> (Folder, tempfile::TempDir, Connection) {
        let folder = Folder::landed(lure);
        let landed = lures::git(&folder.canonical, &["rev-parse", "refs/heads/main"]);
        let parent = lures::git(&folder.canonical, &["rev-parse", "refs/heads/main^"]);
        let db = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(db.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', ?1, ?2, 'main', ?3)",
                (
                    folder.source.to_str().unwrap(),
                    folder.canonical.to_str().unwrap(),
                    NOW - 500.0,
                ),
            )?;
            orch_store::work::insert_goal(
                tx,
                &orch_store::work::NewGoal {
                    id: "G1",
                    repo_id: "R1",
                    prompt: "lured undo",
                    state: "done",
                    milestone: None,
                    allowed_effects: &[],
                    created_at: Some(NOW - 400.0),
                },
                NOW - 400.0,
            )?;
            orch_store::work::insert_lineage(tx, "L1", "R1", &[], &[], NOW - 400.0)?;
            let spec = serde_json::json!({});
            orch_store::work::insert_cards(
                tx,
                &[orch_store::work::NewCard {
                    id: "C00001",
                    goal_id: "G1",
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
                }],
                NOW - 300.0,
            )?;
            tx.execute(
                "INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, expected_old_sha, \
                 enqueued_at, updated_at, merged_at) \
                 VALUES ('M1', 'R1', 'C00001', 'merged', ?1, ?2, ?3, ?3, ?3)",
                (&landed, &parent, NOW - 200.0),
            )?;
            v4::insert_landing(
                tx,
                &NewLanding {
                    goal_id: "G1",
                    repo_id: "R1",
                    target: "main",
                    branch: "main",
                    remote: None,
                    sha: Some(&landed),
                    state: "landed",
                    undo_of_merge_id: None,
                    now: NOW - 5.0,
                },
            )?;
            v4::set_goal_phase(tx, "G1", "landed", NOW - 5.0)
        })
        .unwrap();
        (folder, db, conn)
    }

    /// How syncing the landed `main` of a lured source ends.
    fn expected_sync(lure: Lure) -> Result<(), LandingBlockReason> {
        match lure {
            Lure::Fsmonitor
            | Lure::Submodule
            | Lure::AlternateRefs
            | Lure::SignedTip
            | Lure::HookReferenceTransaction
            | Lure::HookPostMerge
            | Lure::HookPostCheckout
            | Lure::HookPostIndexChange
            | Lure::HookInclude => Ok(()),
            // Nothing is unsaved there: what the person cleans up would not help.
            Lure::Clean | Lure::Process | Lure::Smudge | Lure::Include => Err(
                LandingBlockReason::InvalidRepository("its config names filter drivers"),
            ),
            Lure::LfsSymlink
            | Lure::PartialClone
            | Lure::FetchHeadSymlink
            | Lure::HookBadName
            | Lure::HookFlood
            | Lure::FetchHeadHardlink
            | Lure::ReflogHardlink => Err(LandingBlockReason::InvalidRepository(
                lure.refused_for().unwrap(),
            )),
            Lure::ExtTransport => Err(LandingBlockReason::GitFailed),
        }
    }

    #[test]
    fn lured_goal_undo_runs_nothing_and_writes_into_no_orch_root() {
        let mut wrong = Vec::new();
        for lure in ALL {
            let (folder, _db, mut conn) = lured_landed(lure);
            let landed = lures::rev(&folder.source, "refs/heads/main");
            let out = execute_undo_goal_with_check(
                &mut conn,
                &folder.canonical,
                Some(&folder.source),
                &folder.guard,
                "G1",
                NOW,
                |_, _| Ok(true),
            )
            .unwrap();
            wrong.extend(folder.trespasses_but_canonical("goal undo"));
            let main = lures::rev(&folder.source, "refs/heads/main");
            let canonical = lures::rev(&folder.canonical, "refs/heads/main");
            // A blocked precheck leaves canonical as it was; a failed sync, the source.
            let ends = match out {
                UndoGoalOutcome::Undone {
                    reverted_branch, ..
                } if reverted_branch.as_deref() == Some("main") && main == canonical => Ok(()),
                UndoGoalOutcome::LandingBlocked { branch, reason }
                    if branch == "main" && main == landed && canonical == landed =>
                {
                    Err(reason)
                }
                UndoGoalOutcome::LandingSyncFailed { branch, reason, .. }
                    if branch == "main" && main == landed && canonical != landed =>
                {
                    Err(reason)
                }
                other => {
                    wrong.push(format!("{lure:?} goal undo: {other:?}, main {main:?}"));
                    continue;
                }
            };
            if ends != expected_sync(lure) {
                wrong.push(format!("{lure:?} goal undo: {ends:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn lured_undo_recovery_runs_nothing_and_writes_into_no_orch_root() {
        let mut wrong = Vec::new();
        for lure in ALL {
            let (folder, _db, mut conn) = lured_landed(lure);
            let landed = lures::rev(&folder.source, "refs/heads/main");
            // An undo that reverted canonical and stopped before it synced the source.
            let UndoGoalPlan::Ready(targets) = plan_undo_goal(&conn, "G1").unwrap() else {
                panic!("{lure:?}: no undo plan");
            };
            let PrepareResult::Ready(prepared) = prepare_revert_commits(
                &conn,
                &folder.canonical,
                &targets,
                &CommitIdentity::manager(),
            )
            .unwrap() else {
                panic!("{lure:?}: no revert");
            };
            assert!(
                apply_prepared_to_canonical(&folder.canonical, &prepared).unwrap() == Some(true)
            );
            let intent = PendingGoalUndo {
                goal_id: "G1".to_owned(),
                repo_id: "R1".to_owned(),
                first_undone_merge_id: "M1".to_owned(),
                final_main_sha: prepared.final_main.clone(),
                landing_target: Some("main".to_owned()),
                landing_branch: Some("main".to_owned()),
                landing_full_ref: Some("refs/heads/main".to_owned()),
                landing_source_repo: Some(folder.source.to_str().unwrap().to_owned()),
                landing_old_sha: landed.clone(),
                goal_restored: false,
                last_merge_only: false,
            };
            let value = serde_json::to_value(&intent).unwrap();
            orch_store::write(&mut conn, |tx| {
                kv_set(tx, &pending_goal_undo_key("G1"), &value, NOW)
            })
            .unwrap();

            let rec =
                recover_pending_reverts(&mut conn, "R1", &folder.canonical, &folder.guard, NOW)
                    .unwrap();
            wrong.extend(folder.trespasses_but_canonical("undo recovery"));
            let main = lures::rev(&folder.source, "refs/heads/main");
            let ends = match (
                &rec.synced_landing_goals[..],
                &rec.blocked_landing_sync_goals[..],
            ) {
                ([goal], []) if goal == "G1" && main.as_ref() == Some(&prepared.final_main) => {
                    Ok(())
                }
                ([], [(goal, reason)]) if goal == "G1" && main == landed => Err(*reason),
                _ => {
                    wrong.push(format!("{lure:?} undo recovery: {rec:?}, main {main:?}"));
                    continue;
                }
            };
            if ends != expected_sync(lure) {
                wrong.push(format!("{lure:?} undo recovery: {ends:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[cfg(unix)]
    #[test]
    fn configured_undo_check_kills_grandchild_process_group_on_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let item = UndoCheckItem {
            check_id: "smoke".to_owned(),
            is_full_only: false,
            kind: UndoCheckKind::SmokeCli {
                command: CommandSpec {
                    argv: vec![
                        "/bin/sh".to_owned(),
                        "-c".to_owned(),
                        "sleep 600 & echo $! > grandchild.pid; exec sleep 600".to_owned(),
                    ],
                    cwd: ".".to_owned(),
                    env: Vec::new(),
                    timeout_s: 1,
                    display: "hang".to_owned(),
                },
                stdin: None,
                expect_exit: 0,
                stdout_contains: Vec::new(),
                stdout_json_keys: Vec::new(),
            },
        };
        let started = Instant::now();
        let passed = run_undo_check_item(
            dir.path(),
            &Project::default(),
            &item,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(!passed);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timed-out check hung for {:?}",
            started.elapsed()
        );
        let raw_pid = fs::read_to_string(&pid_file).unwrap();
        let gpid: libc::pid_t = raw_pid.trim().parse().unwrap();
        // Wait briefly for kernel process teardown, then confirm grandchild is gone.
        let mut alive = true;
        for _ in 0..20 {
            // SAFETY: signal 0 checks process existence without delivering a signal.
            let rc = unsafe { libc::kill(gpid, 0) };
            if rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                alive = false;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(!alive, "grandchild pid {gpid} survived check timeout");
    }

    #[cfg(unix)]
    #[test]
    fn a_check_that_passes_leaves_nothing_of_its_group_behind() {
        let dir = tempfile::tempdir().unwrap();
        let item = UndoCheckItem {
            check_id: "smoke".to_owned(),
            is_full_only: false,
            kind: UndoCheckKind::SmokeCli {
                command: CommandSpec {
                    argv: ["/bin/sh", "-c", "sleep 600 & echo $! > left.pid; echo done"]
                        .map(str::to_owned)
                        .to_vec(),
                    cwd: ".".to_owned(),
                    env: Vec::new(),
                    timeout_s: 60,
                    display: "leave".to_owned(),
                },
                stdin: None,
                expect_exit: 0,
                stdout_contains: vec!["done".to_owned()],
                stdout_json_keys: Vec::new(),
            },
        };
        let never = AtomicBool::new(false);
        let started = Instant::now();
        let passed = run_undo_check_item(dir.path(), &Project::default(), &item, &never);
        assert!(passed.unwrap());
        assert!(started.elapsed() < Duration::from_secs(20));
        let left = fs::read_to_string(dir.path().join("left.pid")).unwrap();
        let left: libc::pid_t = left.trim().parse().unwrap();
        let gone = (0..80).any(|_| {
            std::thread::sleep(Duration::from_millis(25));
            // SAFETY: signal 0 checks that the process exists and sends nothing.
            unsafe { libc::kill(left, 0) != 0 }
        });
        assert!(gone, "{left} outlived its check");
    }

    #[cfg(unix)]
    #[test]
    fn configured_undo_check_clears_parent_env_and_filters_invalid_env_names() {
        let dir = tempfile::tempdir().unwrap();
        // Set a unique marker in the manager process env; `run_undo_check_command` must NOT
        // leak it (nor `HOME`) into the child, while still passing valid spec env vars.
        // SAFETY: test-local unique key inspected only by this test's spawned child.
        unsafe {
            std::env::set_var("ORCH_UNDO_CHECK_SECRET_MARKER", "must-not-leak");
        }
        let item = UndoCheckItem {
            check_id: "smoke".to_owned(),
            is_full_only: false,
            kind: UndoCheckKind::SmokeCli {
                command: CommandSpec {
                    argv: vec![
                        "/bin/sh".to_owned(),
                        "-c".to_owned(),
                        "test -z \"$ORCH_UNDO_CHECK_SECRET_MARKER\" && test -z \"$HOME\" && \
                         test \"$ALLOWED_VAR\" = \"ok\" && test \"$LC_ALL\" = \"C\""
                            .to_owned(),
                    ],
                    cwd: ".".to_owned(),
                    env: vec![
                        orch_contract::EnvVar {
                            name: "ALLOWED_VAR".to_owned(),
                            value: "ok".to_owned(),
                        },
                        orch_contract::EnvVar {
                            name: "BAD=NAME".to_owned(),
                            value: "ignored".to_owned(),
                        },
                    ],
                    timeout_s: 5,
                    display: "env-check".to_owned(),
                },
                stdin: None,
                expect_exit: 0,
                stdout_contains: Vec::new(),
                stdout_json_keys: Vec::new(),
            },
        };
        assert!(
            run_undo_check_item(
                dir.path(),
                &Project::default(),
                &item,
                &AtomicBool::new(false)
            )
            .unwrap()
        );
    }

    #[cfg(unix)]
    /// A repository R1 whose one check, `smoke`, runs `shell_cmd` and wants a JSON object with
    /// the key `ok` from it.
    pub(in crate::manager) fn smoke_profile(conn: &mut Connection, shell_cmd: &str) {
        write_repo_profile_verification(
            conn,
            serde_json::json!({
                "spec_version": 1,
                "checks": [{
                    "kind": "smoke_cli",
                    "check_id": "smoke",
                    "command": {
                        "argv": ["/bin/sh", "-c", shell_cmd],
                        "cwd": ".",
                        "env": [],
                        "timeout_s": 5,
                        "display": "smoke"
                    },
                    "stdin": null,
                    "expect_exit": 0,
                    "stdout_contains": [],
                    "stdout_json_keys": ["ok"]
                }],
                "seed_check": "smoke",
                "full_test": [],
                "m1_checks": ["smoke"],
                "network": "none",
                "gpu": "none",
                "metric_scoring": "local",
                "proofs": [],
                "red_on_base": {},
                "feature_map_checks": { "areas": [] },
                "ratchet": null,
                "hash": "sha256:test"
            }),
        );
    }

    fn write_repo_profile_verification(conn: &mut Connection, verification: serde_json::Value) {
        orch_store::write(conn, |tx| {
            v4::upsert_repo_profile(
                tx,
                &v4::RepoProfileRow {
                    repo_id: "R1".to_owned(),
                    profile_version: 1,
                    source_kind: "local_git".to_owned(),
                    default_branch: "main".to_owned(),
                    remote: None,
                    form: "cli".to_owned(),
                    languages: vec!["python".to_owned()],
                    manifests: vec![],
                    verification,
                    env: serde_json::json!({}),
                    guardrail_tools: vec![],
                    guardrail_gaps: vec![],
                    protected_extra: vec![],
                    landing_default: "branch".to_owned(),
                    hash: "sha256:profile".to_owned(),
                    confirmed_at: NOW,
                },
            )
        })
        .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn configured_undo_check_smoke_cli_enforces_stdout_json_keys() {
        let mut f = RepoFixture::new();
        let wt = tempfile::tempdir().unwrap();
        // Missing required key in JSON object -> fail.
        smoke_profile(&mut f.conn, "printf '{}'");
        let checks = load_configured_undo_checks(&f.conn, "R1").unwrap().unwrap();
        assert!(
            !checks
                .run(wt.path(), RevertCheckScope::TreeChanged)
                .unwrap()
        );

        // Non-JSON stdout -> fail.
        smoke_profile(&mut f.conn, "printf 'oops'");
        let checks = load_configured_undo_checks(&f.conn, "R1").unwrap().unwrap();
        assert!(
            !checks
                .run(wt.path(), RevertCheckScope::TreeChanged)
                .unwrap()
        );

        // JSON non-object -> fail.
        smoke_profile(&mut f.conn, "printf '[1,2]'");
        let checks = load_configured_undo_checks(&f.conn, "R1").unwrap().unwrap();
        assert!(
            !checks
                .run(wt.path(), RevertCheckScope::TreeChanged)
                .unwrap()
        );

        // Passing control: JSON object containing `"ok"` -> pass.
        smoke_profile(&mut f.conn, "printf '{\"ok\":true}\\n'");
        let checks = load_configured_undo_checks(&f.conn, "R1").unwrap().unwrap();
        assert!(
            checks
                .run(wt.path(), RevertCheckScope::TreeChanged)
                .unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn configured_undo_check_fails_closed_on_unsupported_artifact_check() {
        let mut f = RepoFixture::new();
        let wt = tempfile::tempdir().unwrap();
        write_repo_profile_verification(
            &mut f.conn,
            serde_json::json!({
                "spec_version": 1,
                "checks": [
                    {
                        "kind": "smoke_cli",
                        "check_id": "smoke",
                        "command": {
                            "argv": ["/bin/sh", "-c", "printf '{\"ok\":true}'"],
                            "cwd": ".",
                            "env": [],
                            "timeout_s": 5,
                            "display": "smoke"
                        },
                        "stdin": null,
                        "expect_exit": 0,
                        "stdout_contains": [],
                        "stdout_json_keys": ["ok"]
                    },
                    {
                        "kind": "artifact",
                        "check_id": "full",
                        "produce": null,
                        "path_glob": "absent.csv",
                        "format": "csv",
                        "columns": [],
                        "rows_min": 1,
                        "size_max_mb": 10
                    }
                ],
                "seed_check": "smoke",
                "full_test": ["full"],
                "m1_checks": ["smoke"],
                "network": "none",
                "gpu": "none",
                "metric_scoring": "local",
                "proofs": [],
                "red_on_base": {},
                "feature_map_checks": { "areas": [] },
                "ratchet": null,
                "hash": "sha256:test"
            }),
        );
        let checks = load_configured_undo_checks(&f.conn, "R1").unwrap().unwrap();
        // Fast scope only runs non-full `smoke` (which passes).
        assert!(
            checks
                .run(wt.path(), RevertCheckScope::TreeUnchanged)
                .unwrap()
        );
        // Full scope must NOT silently drop unsupported `artifact` check -> fails closed.
        assert!(
            !checks
                .run(wt.path(), RevertCheckScope::TreeChanged)
                .unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn configured_undo_check_junit_requires_valid_report_and_expect() {
        let mut f = RepoFixture::new();
        let wt = tempfile::tempdir().unwrap();
        let scripts_dir = tempfile::tempdir().unwrap();
        let write_fake_pytest = |name: &str, xml_body: &str| -> String {
            let path = scripts_dir.path().join(name);
            let script = format!(
                "#!/bin/sh\n\
                 out=''\n\
                 for a in \"$@\"; do\n\
                   case \"$a\" in\n\
                     --junitxml=*) out=\"${{a#--junitxml=}}\" ;;\n\
                   esac\n\
                 done\n\
                 test -n \"$out\" || exit 2\n\
                 cat <<'EOF' > \"$out\"\n\
                 {xml_body}\n\
                 EOF\n\
                 exit 0\n"
            );
            fs::write(&path, script).unwrap();
            path.to_string_lossy().into_owned()
        };
        let set_junit = |conn: &mut Connection, argv: Vec<String>| {
            write_repo_profile_verification(
                conn,
                serde_json::json!({
                    "spec_version": 1,
                    "checks": [
                        {
                            "kind": "smoke_cli",
                            "check_id": "smoke",
                            "command": {
                                "argv": ["/bin/sh", "-c", "true"],
                                "cwd": ".",
                                "env": [],
                                "timeout_s": 5,
                                "display": "smoke"
                            },
                            "stdin": null,
                            "expect_exit": 0,
                            "stdout_contains": [],
                            "stdout_json_keys": []
                        },
                        {
                            "kind": "junit",
                            "check_id": "full",
                            "runner": "pytest",
                            "argv": argv,
                            "expect": { "tests_min": 1, "failed": 0, "skipped": 0 },
                            "scope": "full"
                        }
                    ],
                    "seed_check": "smoke",
                    "full_test": ["full"],
                    "m1_checks": ["smoke"],
                    "network": "none",
                    "gpu": "none",
                    "metric_scoring": "local",
                    "proofs": [],
                    "red_on_base": {},
                    "feature_map_checks": { "areas": [] },
                    "ratchet": null,
                    "hash": "sha256:test"
                }),
            );
        };

        // 1. Exit 0 without writing any JUnit report -> fail.
        set_junit(&mut f.conn, vec!["/usr/bin/true".to_owned()]);
        let checks = load_configured_undo_checks(&f.conn, "R1").unwrap().unwrap();
        assert!(
            checks
                .run(wt.path(), RevertCheckScope::TreeUnchanged)
                .unwrap()
        );
        assert!(
            !checks
                .run(wt.path(), RevertCheckScope::TreeChanged)
                .unwrap()
        );

        // 2. Empty JUnit report (0 tests < tests_min=1) -> fail.
        let empty_script = write_fake_pytest(
            "empty.sh",
            r#"<testsuite name="pytest" tests="0" errors="0" failures="0" skipped="0"></testsuite>"#,
        );
        set_junit(&mut f.conn, vec!["/bin/sh".to_owned(), empty_script]);
        let checks = load_configured_undo_checks(&f.conn, "R1").unwrap().unwrap();
        assert!(
            !checks
                .run(wt.path(), RevertCheckScope::TreeChanged)
                .unwrap()
        );

        // 3. Report with 1 failing test (> failed=0) -> fail.
        let fail_script = write_fake_pytest(
            "fail.sh",
            r#"<testsuite name="pytest" tests="1" errors="0" failures="1" skipped="0"><testcase classname="test_a" file="test_a.py" name="test_bad"><failure message="boom">boom</failure></testcase></testsuite>"#,
        );
        set_junit(&mut f.conn, vec!["/bin/sh".to_owned(), fail_script]);
        let checks = load_configured_undo_checks(&f.conn, "R1").unwrap().unwrap();
        assert!(
            !checks
                .run(wt.path(), RevertCheckScope::TreeChanged)
                .unwrap()
        );

        // 4. Passing control: valid JUnit XML with 1 passed test -> pass.
        let pass_script = write_fake_pytest(
            "pass.sh",
            r#"<testsuite name="pytest" tests="1" errors="0" failures="0" skipped="0"><testcase classname="test_a" file="test_a.py" name="test_ok"/></testsuite>"#,
        );
        set_junit(&mut f.conn, vec!["/bin/sh".to_owned(), pass_script]);
        let checks = load_configured_undo_checks(&f.conn, "R1").unwrap().unwrap();
        assert!(
            checks
                .run(wt.path(), RevertCheckScope::TreeChanged)
                .unwrap()
        );

        // 5. The same check in a folder does not run at the top instead -> fail.
        let mut profile = v4::get_repo_profile(&f.conn, "R1").unwrap().unwrap();
        profile.verification["checks"][1]["cwd"] = "web".into();
        write_repo_profile_verification(&mut f.conn, profile.verification);
        let checks = load_configured_undo_checks(&f.conn, "R1").unwrap().unwrap();
        assert!(
            !checks
                .run(wt.path(), RevertCheckScope::TreeChanged)
                .unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn configured_undo_check_junit_preserves_long_stdout_tail_and_private_tempdir_mode() {
        let junit_dir = create_junit_temp_dir().unwrap();
        let mode = fs::metadata(junit_dir.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "JUnit tempdir must be created with mode 0700");

        let mut f = RepoFixture::new();
        let wt = tempfile::tempdir().unwrap();
        let scripts_dir = tempfile::tempdir().unwrap();
        let write_long_pytest = |name: &str, summary: &str| -> Vec<String> {
            let path = scripts_dir.path().join(name);
            let script = format!(
                "#!/bin/sh\n\
                 out=''\n\
                 for a in \"$@\"; do\n\
                   case \"$a\" in\n\
                     --junitxml=*) out=\"${{a#--junitxml=}}\" ;;\n\
                   esac\n\
                 done\n\
                 test -n \"$out\" || exit 2\n\
                 cat <<'EOF' > \"$out\"\n\
<testsuite name=\"pytest\" tests=\"1\" errors=\"0\" failures=\"0\" skipped=\"0\"><testcase classname=\"test_a\" file=\"test_a.py\" name=\"test_ok\"/></testsuite>\n\
EOF\n\
                 awk 'BEGIN {{ for (i = 0; i < 4200; i++) print \"................................................................\" }}'\n\
                 printf '%s\\n' '{summary}'\n\
                 exit 0\n"
            );
            fs::write(&path, script).unwrap();
            vec!["/bin/sh".to_owned(), path.to_string_lossy().into_owned()]
        };
        let set_junit = |conn: &mut Connection, argv: Vec<String>| {
            write_repo_profile_verification(
                conn,
                serde_json::json!({
                    "spec_version": 1,
                    "checks": [{
                        "kind": "junit",
                        "check_id": "full",
                        "runner": "pytest",
                        "argv": argv,
                        "expect": { "tests_min": 1, "failed": 0, "skipped": 0 },
                        "scope": "full"
                    }],
                    "seed_check": "full",
                    "full_test": ["full"],
                    "m1_checks": [],
                    "network": "none",
                    "gpu": "none",
                    "metric_scoring": "local",
                    "proofs": [],
                    "red_on_base": {},
                    "feature_map_checks": { "areas": [] },
                    "ratchet": null,
                    "hash": "sha256:test"
                }),
            );
        };

        // Long output (>256 KiB) followed by `1 passed, 1 deselected` must fail (`skipped = 0`).
        set_junit(
            &mut f.conn,
            write_long_pytest("long_deselected.sh", "1 passed, 1 deselected in 0.10s"),
        );
        let checks = load_configured_undo_checks(&f.conn, "R1").unwrap().unwrap();
        assert!(
            !checks
                .run(wt.path(), RevertCheckScope::TreeChanged)
                .unwrap()
        );

        // Passing control: same >256 KiB prefix followed by `1 passed` succeeds.
        set_junit(
            &mut f.conn,
            write_long_pytest("long_pass.sh", "1 passed in 0.10s"),
        );
        let checks = load_configured_undo_checks(&f.conn, "R1").unwrap().unwrap();
        assert!(
            checks
                .run(wt.path(), RevertCheckScope::TreeChanged)
                .unwrap()
        );

        // Separate check: `smoke_cli` with `stdout_json_keys` still rejects truncated >256 KiB JSON.
        write_repo_profile_verification(
            &mut f.conn,
            serde_json::json!({
                "spec_version": 1,
                "checks": [{
                    "kind": "smoke_cli",
                    "check_id": "smoke",
                    "command": {
                        "argv": [
                            "/bin/sh",
                            "-c",
                            "printf '{\"ok\":true,\"pad\":\"'; awk 'BEGIN { for (i = 0; i < 4200; i++) printf \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\" }'; printf '\"}\\n'"
                        ],
                        "cwd": ".",
                        "env": [],
                        "timeout_s": 5,
                        "display": "smoke"
                    },
                    "stdin": null,
                    "expect_exit": 0,
                    "stdout_contains": [],
                    "stdout_json_keys": ["ok"]
                }],
                "seed_check": "smoke",
                "full_test": [],
                "m1_checks": ["smoke"],
                "network": "none",
                "gpu": "none",
                "metric_scoring": "local",
                "proofs": [],
                "red_on_base": {},
                "feature_map_checks": { "areas": [] },
                "ratchet": null,
                "hash": "sha256:test"
            }),
        );
        let checks = load_configured_undo_checks(&f.conn, "R1").unwrap().unwrap();
        assert!(
            !checks
                .run(wt.path(), RevertCheckScope::TreeChanged)
                .unwrap()
        );
    }
}
