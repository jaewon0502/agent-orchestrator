//! A person's action whose checks take as long as the repository's tests do: `undo_last_merge`,
//! `undo_goal` and `hold_workspace_done`.
//!
//! The manager thread decides the action as any other, answers `accepted` and goes on. The
//! checks run on a thread of their own, as those of milestone proofs do (`manager::proofs`), on
//! a tree nobody else uses. That thread does not touch the database. Once it has ended, the
//! manager thread ([`Board::settle_action`]) looks again at everything the action relied on, and
//! applies it or says why not: with a banner on the feed and a row in the event log. One such
//! action runs at a time.
//!
//! Nothing of the action is written before that, so a manager that ends in between, whichever
//! way, leaves what the person acted on, and the action can be asked for again.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{Builder, JoinHandle};

use orch_contract::{
    ActionParams, ActionRequest, ActionResponse, ActionStatus, Banner, CardState, MessageKey,
    MessageRef, Scalar, Snapshot, UxEventBody,
};
use orch_store::read::CardRow;
use orch_store::{Connection, StoreError, Transaction};
use serde_json::{Map, Value, json};

use super::{Board, ErrorCode, UndoCheck, about_branch, blocked, lock, message, refused_for};
use crate::events::{self, Level};
use crate::gitops::{Canonical, NumStat};
use crate::hold_actions::{
    HoldActionOutcome, complete_workspace_fix_with_tree, refuse_workspace, workspace_kv_key,
};
use crate::manager::finish;
use crate::manager::undo::{
    ConfiguredUndoChecks, FULL_TEST, LandingBlockReason, ReadyGoalUndo, ReadyLastUndo,
    RecoveredReverts, RevertCheckScope, UndoError, UndoGoalOutcome, UndoLastOutcome,
    apply_undo_goal, apply_undo_last_merge, earlier_undo_waits, load_configured_undo_checks,
};
use crate::uxview::EngineFacts;

/// The banner kind of a refused undo, which stands where the goal's landing banner does.
const UNDO: &str = "undo";
const HOLD: &str = "hold";
/// The kind of the banner that says where a goal landed.
const LANDING: &str = "landing";

/// `None` when every check passed, else the id of the first that did not.
type Checked = Result<Option<String>, UndoError>;

/// The checks of an undo: the hook a test registered, or the repository's own.
pub(super) enum UndoChecks {
    Hook(UndoCheck),
    Configured(ConfiguredUndoChecks),
}

impl UndoChecks {
    fn run(&self, tree: &Path, scope: RevertCheckScope, cancel: &AtomicBool) -> Checked {
        match self {
            Self::Hook(hook) => Ok((!hook(tree, scope)?).then(|| FULL_TEST.to_owned())),
            Self::Configured(checks) => checks.first_failure(tree, scope, cancel),
        }
    }
}

/// What to do once the checks have passed.
pub(super) enum Job {
    UndoLast {
        ready: ReadyLastUndo,
        canonical: PathBuf,
        source: PathBuf,
    },
    UndoGoal {
        ready: ReadyGoalUndo,
        canonical: PathBuf,
        source: PathBuf,
    },
    /// The person's own fix of a held card: the tree they made, what git counts in it since the
    /// folder was filled, and the workspace as it was recorded when they said it is done.
    Workspace {
        card_id: String,
        tree: String,
        change: Vec<NumStat>,
        note: Option<String>,
        opened: Value,
    },
}

/// The one action whose checks run now.
pub(super) struct Task {
    /// Dropped first: the thread has ended before the tree it reads goes.
    checks: Running,
    job: Job,
    goal_id: String,
    repo_id: String,
}

struct Running {
    cancel: Arc<AtomicBool>,
    thread: Option<JoinHandle<Checked>>,
}

impl Running {
    fn start(work: impl FnOnce(&AtomicBool) -> Checked + Send + 'static) -> std::io::Result<Self> {
        let cancel = Arc::new(AtomicBool::new(false));
        let ended = Arc::clone(&cancel);
        let thread = Builder::new()
            .name("orch-checks".into())
            .spawn(move || work(&ended))?;
        Ok(Self {
            cancel,
            thread: Some(thread),
        })
    }

    fn end(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    fn finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    fn result(mut self) -> Result<(), Refusal> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(Refusal::Stopped);
        }
        match self.thread.take().map(JoinHandle::join) {
            Some(Ok(Ok(None))) => Ok(()),
            Some(Ok(Ok(Some(check)))) => Err(Refusal::Check(check)),
            Some(Ok(Err(error))) => Err(error.into()),
            Some(Err(_)) | None => Err(Refusal::Internal),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.end();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Why an accepted action was not done after all, or an undo not accepted.
#[derive(Debug)]
pub(super) enum Refusal {
    /// This check did not pass.
    Check(String),
    /// Main, and with it what there is to undo, is not as it was.
    MainChanged,
    /// Canonical main is on a commit the manager did not put there.
    MainMoved,
    /// The landed `branch` of the person's repository cannot take the undo.
    LandingBlocked {
        branch: String,
        reason: LandingBlockReason,
    },
    /// The card or its folder is not as it was.
    Changed,
    /// A full stop ended the checks, and none runs until it is lifted.
    FullStop,
    /// A lost screen or the end of the manager ended the checks.
    Stopped,
    Git,
    /// Nobody knows yet whether the undo is done. The manager goes on finding out.
    Unsettled,
    Internal,
}

impl From<UndoError> for Refusal {
    fn from(error: UndoError) -> Self {
        match error {
            UndoError::GitFailed(_) => Self::Git,
            UndoError::Unsettled => Self::Unsettled,
            UndoError::Invalid(_) | UndoError::Store(_) | UndoError::Io(_) => Self::Internal,
        }
    }
}

impl Refusal {
    fn message(&self) -> MessageRef {
        match self {
            Self::Check(id) => {
                let mut told = message(MessageKey::PrepareDetailCheckFailed);
                told.args
                    .insert("check_id".to_owned(), Scalar::Str(id.clone()));
                told
            }
            Self::MainChanged => message(MessageKey::ChecksChanged),
            Self::LandingBlocked { branch, reason } => blocked(branch, *reason),
            Self::MainMoved => message(MessageKey::UndoRefusedMainMoved),
            Self::Changed => message(MessageKey::ErrorConflict),
            Self::FullStop => message(MessageKey::ChecksFullStop),
            Self::Stopped => message(MessageKey::ChecksStopped),
            Self::Git => message(MessageKey::PrepareDetailGitError),
            Self::Unsettled => message(MessageKey::UndoRefusedInProgress),
            Self::Internal => message(MessageKey::ErrorInternal),
        }
    }

    /// The same for the event log, exactly.
    fn reason(&self, what: &str) -> String {
        match self {
            Self::Check(id) => format!("{what} refused: check {id} failed"),
            Self::MainChanged | Self::Changed => format!("{what} refused: state changed"),
            Self::MainMoved => format!("{what} refused: canonical main was moved"),
            Self::LandingBlocked { branch, reason } => {
                format!("{what} refused: landed on {branch}: {reason:?}")
            }
            Self::FullStop | Self::Stopped => {
                format!("{what} refused: stopped while its checks ran")
            }
            Self::Git => format!("{what} failed: git error"),
            Self::Unsettled => format!("{what}: nobody knows yet whether canonical main has it"),
            Self::Internal => format!("{what} failed: internal error"),
        }
    }

    /// The same as a code, for a row of the to-do board.
    fn code(&self) -> String {
        match self {
            Self::Check(id) => return format!("check_failed:{id}"),
            Self::MainChanged | Self::MainMoved | Self::Changed => "changed",
            Self::LandingBlocked { .. } => "landing_blocked",
            Self::FullStop => "full_stop",
            Self::Stopped => "stopped",
            Self::Git => "git_error",
            Self::Unsettled => "unsettled",
            Self::Internal => "internal",
        }
        .to_owned()
    }
}

impl Board {
    /// The checks an undo in `repo_id` has to pass. `None` when it has none, and so no undo.
    pub(super) fn undo_checks(
        &self,
        conn: &Connection,
        repo_id: &str,
    ) -> Result<Option<UndoChecks>, ()> {
        if let Some(hook) = &self.undo_check {
            return Ok(Some(UndoChecks::Hook(Arc::clone(hook))));
        }
        Ok(load_configured_undo_checks(conn, repo_id)
            .map_err(drop)?
            .map(UndoChecks::Configured))
    }

    /// Why `req` cannot go together with the action whose checks run now, or cannot start any
    /// while a full stop stands. `repo_id` is the repository it is about.
    pub(super) fn checks_refusal(
        &self,
        conn: &Connection,
        req: &ActionRequest,
        repo_id: Option<&str>,
    ) -> Result<Option<ActionResponse>, ()> {
        let starts = matches!(
            req.params,
            ActionParams::UndoLastMerge { .. }
                | ActionParams::UndoGoal { .. }
                | ActionParams::HoldWorkspaceDone { .. }
        );
        let busy = match lock(&self.checks).as_ref() {
            None => false,
            Some(_) if starts => true,
            Some(task) => match &task.job {
                // Landing copies the main that the undo is about to change.
                Job::UndoLast { .. } | Job::UndoGoal { .. } => {
                    matches!(req.params, ActionParams::LandingApply { .. })
                        && repo_id == Some(task.repo_id.as_str())
                }
                Job::Workspace { card_id, .. } => {
                    super::hold_card_id(&req.params) == Some(card_id.as_str())
                }
            },
        };
        if busy {
            return Ok(Some(crate::control::rejected(
                req.request_id.clone(),
                ErrorCode::Busy.as_str(),
                MessageKey::ErrorBusy,
            )));
        }
        if starts && crate::control::has_full_stop(conn).map_err(drop)? {
            return Ok(Some(refused_for(
                req,
                ErrorCode::Refused,
                message(MessageKey::ChecksFullStop),
            )));
        }
        Ok(None)
    }

    /// Run the checks of `ready` aside and accept the undo.
    pub(super) fn accept_undo(
        &self,
        req: &ActionRequest,
        job: Job,
        checks: UndoChecks,
    ) -> Result<(ActionResponse, Vec<UxEventBody>), ()> {
        let ((tree, scope), target) = match &job {
            Job::UndoLast { ready, .. } => (ready.tree(), Some(ready.target())),
            Job::UndoGoal { ready, .. } => (ready.tree(), ready.targets().first()),
            Job::Workspace { .. } => return Err(()),
        };
        let target = target.ok_or(())?;
        let (goal_id, repo_id) = (target.goal_id.clone(), target.repo_id.clone());
        let tree = tree.to_owned();
        let running =
            Running::start(move |cancel| checks.run(&tree, scope, cancel)).map_err(drop)?;
        let told = undo_banner(&goal_id);
        Ok(self.accept(req, running, job, goal_id, repo_id, &told))
    }

    /// Run the repository's `checks` on the person's own fix aside and accept it.
    pub(super) fn accept_workspace(
        &self,
        req: &ActionRequest,
        job: Job,
        (goal_id, repo_id): (String, String),
        canonical: Canonical,
        checks: ConfiguredUndoChecks,
    ) -> Result<(ActionResponse, Vec<UxEventBody>), ()> {
        let Job::Workspace { card_id, tree, .. } = &job else {
            return Err(());
        };
        let told = hold_banner(card_id);
        let tree = tree.clone();
        let running = Running::start(move |cancel| {
            let scratch = tempfile::tempdir()?;
            canonical
                .write_files(&tree, scratch.path())
                .map_err(|_| UndoError::GitFailed("cannot write the workspace tree"))?;
            checks.first_failure(scratch.path(), RevertCheckScope::TreeChanged, cancel)
        })
        .map_err(drop)?;
        Ok(self.accept(req, running, job, goal_id, repo_id, &told))
    }

    /// Keep the task and answer. What an earlier refusal told under the banner id `told` goes,
    /// if it still stands, so that the same refusal shows again.
    fn accept(
        &self,
        req: &ActionRequest,
        checks: Running,
        job: Job,
        goal_id: String,
        repo_id: String,
        told: &str,
    ) -> (ActionResponse, Vec<UxEventBody>) {
        *lock(&self.checks) = Some(Task {
            checks,
            job,
            goal_id,
            repo_id,
        });
        let answer = ActionResponse {
            status: ActionStatus::Accepted,
            ..crate::control::done(req.request_id.clone())
        };
        (
            answer,
            self.withdrawn(told, &[UNDO, HOLD]).into_iter().collect(),
        )
    }

    /// Take the banner `told` back if it is of one of `kinds`.
    fn withdrawn(&self, told: &str, kinds: &[&str]) -> Option<UxEventBody> {
        let feed = lock(&self.feed);
        let shown = feed.as_ref()?.snapshot();
        let meant = |b: &&Banner| b.banner_id == told && kinds.contains(&b.kind.as_str());
        let banner = shown.banners.iter().find(meant)?;
        Some(expired(banner, shown.at))
    }

    /// The person is asked to confirm such an action again: what the last try told goes now. A
    /// screen that waits for an accepted action goes on when its page changes, so this change
    /// has to come before the person says yes, and not while the checks run.
    pub(super) fn asked_again(&self, params: &ActionParams, now: f64) {
        let told = match params {
            ActionParams::UndoLastMerge {
                goal_id: Some(goal_id),
                ..
            }
            | ActionParams::UndoGoal { goal_id } => undo_banner(goal_id),
            ActionParams::HoldWorkspaceDone { card_id, .. } => hold_banner(card_id),
            _ => return,
        };
        if let Some(event) = self.withdrawn(&told, &[UNDO, HOLD]) {
            self.emit_events(vec![event], now);
        }
    }

    /// Whether the checks of an accepted action still run, or wait to be settled.
    #[must_use]
    pub fn checking(&self) -> bool {
        lock(&self.checks).is_some()
    }

    /// Whether that action is an undo, which needs main to stay as it is.
    #[must_use]
    pub(crate) fn undoing(&self) -> bool {
        lock(&self.checks)
            .as_ref()
            .is_some_and(|task| !matches!(task.job, Job::Workspace { .. }))
    }

    /// End the running checks and their processes. [`Self::settle_action`] then says so.
    pub(crate) fn end_checks(&self) {
        if let Some(task) = lock(&self.checks).as_ref() {
            task.checks.end();
        }
    }

    /// End the running checks and wait for them, with nothing said: the manager goes.
    pub(crate) fn drop_checks(&self) {
        let task = lock(&self.checks).take();
        drop(task);
    }

    /// Apply the accepted action whose checks have ended, or tell why not, and bring the feed
    /// up to date. Returns whether there was one. Only the manager thread calls this, with no
    /// transaction open.
    pub fn settle_action(&self, conn: &mut Connection, facts: &EngineFacts, now: f64) -> bool {
        let Some(task) = lock(&self.checks).take_if(|task| task.checks.finished()) else {
            return false;
        };
        let Task {
            checks,
            job,
            goal_id,
            repo_id,
        } = task;
        // A stop that nobody has recorded yet left its file.
        let stopped = crate::control::has_full_stop(conn).unwrap_or(true)
            || self
                .stop_file()
                .as_ref()
                .is_some_and(|file| file.symlink_metadata().is_ok());
        let undo = !matches!(job, Job::Workspace { .. });
        let passed = if stopped {
            Err(Refusal::FullStop)
        } else {
            // An undo works on the canonical repository, which may have been changed meanwhile.
            checks.result().and_then(|()| {
                match !undo || self.canonical_intact(conn, &repo_id, now).unwrap_or(false) {
                    true => Ok(()),
                    false => Err(Refusal::Changed),
                }
            })
        };
        // The landed branch that an undo which is done could not take along.
        let mut behind = None;
        let undone = goal_id.clone();
        let mut events = match job {
            Job::UndoLast {
                ready,
                canonical,
                source,
            } => {
                let target = ready.target().merge_id.clone();
                let guard = &self.folder_guard;
                let done = passed.and_then(|()| {
                    match apply_undo_last_merge(conn, &canonical, Some(&source), guard, ready, now)?
                    {
                        UndoLastOutcome::Undone {
                            revert_merge_id, ..
                        } => Ok(revert_merge_id),
                        // Done as well, as for a whole goal below.
                        UndoLastOutcome::LandingSyncFailed {
                            revert_merge_id,
                            branch,
                            reason,
                            ..
                        } => {
                            let why = format!("undo done, its landed branch not yet: {reason:?}");
                            log_undo(conn, &goal_id, &repo_id, &why, now);
                            behind = Some(branch);
                            Ok(revert_merge_id)
                        }
                        UndoLastOutcome::LandingBlocked { branch, reason } => {
                            Err(Refusal::LandingBlocked { branch, reason })
                        }
                        _ => Err(Refusal::MainChanged),
                    }
                });
                let landed = self.withdrawn(&undo_banner(&goal_id), &[LANDING]);
                undo_told(conn, goal_id, &repo_id, target, done, landed, now)
            }
            Job::UndoGoal {
                ready,
                canonical,
                source,
            } => {
                let target = ready
                    .targets()
                    .first()
                    .map_or_else(String::new, |t| t.merge_id.clone());
                let guard = &self.folder_guard;
                let done = passed.and_then(|()| {
                    let mut reverts = match apply_undo_goal(
                        conn,
                        &canonical,
                        Some(&source),
                        guard,
                        ready,
                        now,
                    )? {
                        UndoGoalOutcome::Undone {
                            revert_merge_ids, ..
                        } => revert_merge_ids,
                        // Done as well. The manager goes on trying to take the landed branch
                        // along (`recover_pending_reverts`).
                        UndoGoalOutcome::LandingSyncFailed {
                            revert_merge_ids,
                            branch,
                            reason,
                            ..
                        } => {
                            let why = format!("undo done, its landed branch not yet: {reason:?}");
                            log_undo(conn, &goal_id, &repo_id, &why, now);
                            behind = Some(branch);
                            revert_merge_ids
                        }
                        UndoGoalOutcome::LandingBlocked { branch, reason } => {
                            return Err(Refusal::LandingBlocked { branch, reason });
                        }
                        _ => return Err(Refusal::MainChanged),
                    };
                    reverts.pop().ok_or(Refusal::Internal)
                });
                let landed = self.withdrawn(&undo_banner(&goal_id), &[LANDING]);
                let followed = done.is_ok() && behind.is_none();
                let mut told =
                    undo_told(conn, goal_id.clone(), &repo_id, target, done, landed, now);
                if followed {
                    told.extend(finish::taken_back(conn, &goal_id));
                }
                told
            }
            Job::Workspace {
                card_id,
                tree,
                change,
                note,
                opened,
            } => {
                let note = note.as_deref();
                match passed.and_then(|()| {
                    finish_workspace(conn, &card_id, &tree, &change, note, &opened, now)
                }) {
                    Ok(()) => Vec::new(),
                    Err(why) => {
                        if matches!(why, Refusal::Check(_)) {
                            let failed = ["verification_failed".to_owned()];
                            let _ = complete_workspace_fix_with_tree(
                                conn, &card_id, &tree, &change, note, &failed, now,
                            );
                        }
                        let _ = orch_store::write(conn, |tx| {
                            keep_held(tx, &card_id, &goal_id, &repo_id, &why, now)
                        });
                        vec![banner(hold_banner(&card_id), HOLD, why.message())]
                    }
                }
            }
        };
        if let Some(branch) = behind {
            events.push(landing_behind(&undone, &branch));
        }
        // A feed that cannot be read now is brought up to date after the step.
        let _ = self.publish(conn, facts, now);
        self.emit_events(events, now);
        true
    }

    /// Tell what recovery found out: how the undos ended that nobody knew the end of, and that
    /// the branches which goals had landed on have followed their undo at last.
    pub(crate) fn undos_recovered(
        &self,
        conn: &mut Connection,
        repo_id: &str,
        recovered: &RecoveredReverts,
        now: f64,
    ) {
        let settled = &recovered.settled_goals;
        for (goal_id, revert) in settled {
            self.emit_events(vec![undo_done(goal_id.clone(), revert.clone())], now);
        }
        let over = (recovered.synced_landing_goals.iter()).chain(&recovered.unlanded_goals);
        for goal_id in settled.keys().chain(over).collect::<BTreeSet<_>>() {
            let mut events = finish::taken_back(conn, goal_id);
            if let Ok(Some((branch, _))) = earlier_undo_waits(conn, goal_id) {
                if branch.is_empty() {
                    // No branch lags. What was told of the undo goes with its intent.
                    continue;
                }
                events = vec![landing_behind(goal_id, &branch)];
            } else if events.is_empty() {
                // The rest of the goal stays landed.
                events.extend(self.withdrawn(&undo_banner(goal_id), &[UNDO]));
            }
            self.emit_events(events, now);
        }
        for (goal_id, merge) in &recovered.abandoned_goals {
            let (goal_id, merge, failed) = (goal_id.clone(), merge.clone(), Err(Refusal::Git));
            let events = undo_told(conn, goal_id, repo_id, merge, failed, None, now);
            self.emit_events(events, now);
        }
    }
}

/// Take the refusals back whose card is held no more: another way out of the hold was found.
pub(super) fn past_holds(shown: &Snapshot) -> Vec<UxEventBody> {
    let held = |told: &str| {
        shown
            .cards
            .iter()
            .any(|c| c.state == CardState::Held && hold_banner(&c.card_id) == told)
    };
    shown
        .banners
        .iter()
        .filter(|b| b.kind == HOLD && !held(&b.banner_id))
        .map(|b| expired(b, shown.at))
        .collect()
}

/// The event that takes `banner` back: it is over at `at`.
fn expired(banner: &Banner, at: f64) -> UxEventBody {
    UxEventBody::Banner {
        banner: Banner {
            expires_at: Some(at),
            ..banner.clone()
        },
    }
}

fn undo_banner(goal_id: &str) -> String {
    format!("landing:{goal_id}")
}

fn hold_banner(card_id: &str) -> String {
    format!("hold:{card_id}")
}

fn banner(banner_id: String, kind: &str, message: MessageRef) -> UxEventBody {
    UxEventBody::Banner {
        banner: Banner {
            banner_id,
            kind: kind.to_owned(),
            message,
            expires_at: None,
        },
    }
}

/// The undo of the goal is done, but its landed `branch` does not have it yet.
fn landing_behind(goal_id: &str, branch: &str) -> UxEventBody {
    let line = about_branch(MessageKey::UndoLandingBehind, branch);
    banner(undo_banner(goal_id), UNDO, line)
}

fn undo_done(goal_id: String, revert: String) -> UxEventBody {
    UxEventBody::Undo {
        goal_id,
        merge_id: revert,
        state: "done".to_owned(),
    }
}

/// What the screens hear about an undo that is `done`, as its revert, or not. `target` is the
/// merge it was about. `landed` takes back that the goal landed, which an undo makes untrue.
fn undo_told(
    conn: &mut Connection,
    goal_id: String,
    repo_id: &str,
    target: String,
    done: Result<String, Refusal>,
    landed: Option<UxEventBody>,
    now: f64,
) -> Vec<UxEventBody> {
    let why = match done {
        Ok(revert) => {
            return (landed.into_iter())
                .chain([undo_done(goal_id, revert)])
                .collect();
        }
        Err(why) => why,
    };
    log_undo(conn, &goal_id, repo_id, &why.reason("undo"), now);
    if matches!(why, Refusal::Unsettled) {
        // `undos_recovered` takes this back once it is known.
        return vec![banner(undo_banner(&goal_id), UNDO, why.message())];
    }
    vec![
        banner(undo_banner(&goal_id), UNDO, why.message()),
        UxEventBody::Undo {
            goal_id,
            merge_id: target,
            state: "failed".to_owned(),
        },
    ]
}

/// The answer to an undo that is refused for `why` before its checks, logged as one refused
/// after them.
pub(super) fn refuse_undo(
    conn: &mut Connection,
    req: &ActionRequest,
    goal_id: &str,
    repo_id: &str,
    why: &Refusal,
    now: f64,
) -> (ActionResponse, Vec<UxEventBody>) {
    log_undo(conn, goal_id, repo_id, &why.reason("undo"), now);
    let answer = refused_for(req, ErrorCode::Conflict, why.message());
    (answer, Vec::new())
}

/// Log `reason` for the undo of `goal_id`.
fn log_undo(conn: &mut Connection, goal_id: &str, repo_id: &str, reason: &str, now: f64) {
    let _ = orch_store::write(conn, |tx| {
        let state = orch_store::read::get_goal(tx, goal_id)?.map(|g| g.state);
        warn(
            tx,
            "goal_state",
            &[("goal", goal_id), ("repo", repo_id)],
            json!({"state": state, "reason": reason}),
            now,
        )
    });
}

/// Record the person's checked fix, if the card still waits for the one they said is done.
fn finish_workspace(
    conn: &mut Connection,
    card_id: &str,
    tree: &str,
    change: &[NumStat],
    note: Option<&str>,
    opened: &Value,
    now: f64,
) -> Result<(), Refusal> {
    let recorded = orch_store::read::kv_get(conn, &workspace_kv_key(card_id))
        .map_err(|_| Refusal::Internal)?;
    if recorded.as_ref() != Some(opened) {
        return Err(Refusal::Changed);
    }
    match complete_workspace_fix_with_tree(conn, card_id, tree, change, note, &[], now) {
        Ok(HoldActionOutcome::Applied { .. }) => Ok(()),
        Ok(_) => Err(Refusal::Changed),
        Err(_) => Err(Refusal::Internal),
    }
}

/// Log why the card stays held, and keep it for the hold's row: a screen that waits for the
/// accepted action goes on once what it shows of the card is no longer the same. The card itself
/// does not change, which would make the hold look new.
fn keep_held(
    tx: &Transaction<'_>,
    card_id: &str,
    goal_id: &str,
    repo_id: &str,
    why: &Refusal,
    now: f64,
) -> Result<(), StoreError> {
    let Some(card) = orch_store::read::get_card(tx, card_id)? else {
        return Ok(());
    };
    refuse_workspace(tx, card_id, &why.code(), now)?;
    warn(
        tx,
        "card_state",
        &[
            ("card", card_id),
            ("goal", goal_id),
            ("repo", repo_id),
            ("lineage", &card.lineage_id),
        ],
        json!({"state": card.state, "reason": why.reason("manual fix")}),
        now,
    )
}

/// Log that the folder a person was given for `card` before is `human/<kept>` now. It may hold
/// work of theirs, and no answer names it.
pub(super) fn log_folder_kept(conn: &mut Connection, card: &CardRow, kept: &str, now: f64) {
    let _ = orch_store::write(conn, |tx| {
        warn(
            tx,
            "card_state",
            &[
                ("card", &card.id),
                ("goal", &card.goal_id),
                ("repo", &card.repo_id),
                ("lineage", &card.lineage_id),
            ],
            json!({
                "state": card.state,
                "reason": format!("the earlier folder is kept as human/{kept}"),
            }),
            now,
        )
    });
}

fn warn(
    tx: &Transaction<'_>,
    kind: &str,
    ids: &[(&str, &str)],
    payload: Value,
    now: f64,
) -> Result<(), StoreError> {
    let subjects = ids
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    let payload: Map<String, Value> = match payload {
        Value::Object(fields) => fields,
        _ => Map::new(),
    };
    events::emit(tx, kind, Level::Warn, &subjects, &payload, now)
        .map(drop)
        .map_err(|_| StoreError::Invalid("cannot log a refused action"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_undo_nobody_knows_the_end_of_yet_is_told_as_going_on() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
        let mut told = |why: UndoError| {
            let done = Err(why.into());
            undo_told(&mut conn, "G1".into(), "R1", "M1".into(), done, None, 1.0)
        };
        let keys = |events: &[UxEventBody]| -> Vec<MessageKey> {
            let banners = events.iter().filter_map(|e| match e {
                UxEventBody::Banner { banner } => Some(banner.message.key),
                _ => None,
            });
            banners.collect()
        };
        let failed = |events: &[UxEventBody]| {
            events
                .iter()
                .any(|e| matches!(e, UxEventBody::Undo { state, .. } if state == "failed"))
        };
        let open = told(UndoError::Unsettled);
        assert_eq!(keys(&open), [MessageKey::UndoRefusedInProgress]);
        assert!(!failed(&open));
        assert!(failed(&told(UndoError::GitFailed("x"))));
    }
}
