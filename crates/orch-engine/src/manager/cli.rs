//! One-shot R1 execution. The executable supplies the adapter and binds the
//! selected route to a managed account. Only the manager owns the git trees.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use super::ports::{Work, WorkResult, Worker, WorkerFailure};
use super::worker_status::{WorkerStatus, parse_worker_status};
use super::{prompt, seed, snapshot};
use crate::casefold::casefold;
use crate::gitops::{
    CanonicalError, CollectOpts, DEFAULT_LOCK_TIMEOUT, LockError, check_attempt_id, glob_text,
};
use crate::router::Offering;

/// Per-adapter rule files to omit from a worker's view. Sensitive directory
/// paths stay local and are never included in a report or diagnostic.
pub struct Workspace {
    pub rule_names: &'static [&'static str],
    pub root_rule_names: &'static [&'static str],
    pub refuse_links_into: Vec<PathBuf>,
}

/// Bind the selected harness's workspace policy without exposing the harness
/// registry to the executable.
///
/// # Errors
/// Refuse an offering that belongs to a different adapter.
pub fn workspace_for(
    adapter: &impl orch_harness::WorkerAdapter,
    offering: &Offering,
    refuse_links_into: Vec<PathBuf>,
) -> Result<Workspace, WorkerFailure> {
    let cap = adapter.capability();
    if offering.harness != cap.harness {
        return Err(WorkerFailure::Transient);
    }
    Ok(Workspace {
        rule_names: cap.workspace_rule_names,
        root_rule_names: cap.workspace_rule_root_names,
        refuse_links_into,
    })
}

impl Workspace {
    pub(super) fn hidden(&self, path: &OsStr) -> bool {
        glob_text(path).split('/').enumerate().any(|(i, part)| {
            let name = casefold(part);
            self.rule_names.iter().any(|n| casefold(n) == name)
                || (i == 0 && self.root_rule_names.iter().any(|n| casefold(n) == name))
        })
    }
}

/// A prompt belongs on stdin. The engine neither chooses a binary from
/// worker text nor passes the parent process environment to the adapter.
pub struct Request<'a> {
    pub workdir: &'a Path,
    pub offering: &'a Offering,
    pub effort: Option<&'a str>,
    pub prompt: &'a str,
    /// Restrictions derived from the card and the original start tree (DN-33).
    pub write_deny: &'a [String],
    pub timeout: Duration,
}

/// Counts are disjoint. Subtract cached input from inclusive CLI totals.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct Usage {
    pub served_model: Option<String>,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl Usage {
    pub(super) fn ledger(&self) -> Option<orch_store::work::Usage<'_>> {
        if self.served_model.as_deref().is_some_and(|s| {
            s.is_empty()
                || s.len() > 256
                || s.chars().any(char::is_control)
                || !crate::redact::find(s).is_empty()
        }) {
            return None;
        }
        Some(orch_store::work::Usage {
            served_model: self.served_model.as_deref(),
            tokens_in: self.input.try_into().ok()?,
            tokens_out: self.output.try_into().ok()?,
            cache_read_tokens: self.cache_read.try_into().ok()?,
            cache_write_tokens: self.cache_write.try_into().ok()?,
            usd_est: None,
        })
    }
}

/// Only after a successful turn. Raw text is untrusted and deliberately
/// has no Debug implementation. A CLI with no served-model evidence leaves
/// that field empty.
pub struct Response {
    pub message: String,
    pub usage: Usage,
    /// DN-26: snapshot-relative paths that read calls of a read-only turn
    /// named and that came back without a tool error.
    pub files_read: BTreeSet<String>,
}

pub enum Failure {
    Task,
    Infra(WorkerFailure),
    /// The boxed refusal of a turn whose CLI had already reported its usage, as Codex's
    /// `RunFailure.usage`. Only a judge run's ledger row reads the usage (§12); the
    /// refusal is otherwise the boxed one.
    Spent(Box<Failure>, Usage),
}

/// Implemented at the composition root. The selected adapter owns process
/// supervision, account locking, environment, and protocol validation.
pub trait Adapter {
    /// # Errors
    /// An unavailable route must refuse before starting a process.
    fn workspace(&self, offering: &Offering) -> Result<Workspace, WorkerFailure>;
    /// # Errors
    /// Return a classification without any diagnostic stream contents.
    fn invoke(&mut self, request: Request<'_>) -> Result<Response, Failure>;

    /// A verifier must explicitly implement read-only execution.
    /// # Errors
    /// Reject unimplemented roles without starting a worker.
    fn invoke_verifier(&mut self, _request: Request<'_>) -> Result<Response, Failure> {
        Err(Failure::Infra(WorkerFailure::Drift))
    }

    /// A planning call (DESIGN.md §25.1, §25.4): read-only as a verifier, answering the JSON
    /// `schema` instead of a verdict.
    /// # Errors
    /// Reject unimplemented roles without starting a worker.
    fn invoke_plan(&mut self, _request: Request<'_>, _schema: &str) -> Result<Response, Failure> {
        Err(Failure::Infra(WorkerFailure::Drift))
    }
}

pub struct CliWorker<A> {
    pub adapter: A,
    /// Existing private manager directory. A failed final snapshot leaves
    /// the files under the attempt id for inspection (§7.3).
    pub worktrees: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Collected {
    pub(super) tree: Option<String>,
    pub(super) refused: bool,
    pub(super) status: Option<WorkerStatus>,
    pub(super) usage: Usage,
    /// A person's full stop ended the turn; the tree is its partial work.
    pub(super) stopped: bool,
}

impl<A: Adapter> Worker for CliWorker<A> {
    fn worktree_root(&self) -> Option<&Path> {
        Some(&self.worktrees)
    }

    fn run(&mut self, job: Work<'_>) -> WorkResult {
        match self.collect(job) {
            Ok(turn) if turn.stopped => WorkResult::Stopped { tree: turn.tree },
            Ok(turn) => WorkResult::Collected(Box::new(turn)),
            Err(e) => failed(e),
        }
    }
}

// `WorkResult::Infra` has no usage, so a refused worker turn keeps its 0-token
// row even when its CLI reported usage (attempt.py would keep `final.usage`).
fn failed(e: Failure) -> WorkResult {
    match e {
        Failure::Task => WorkResult::Failed("worker task failed".into()),
        Failure::Infra(reason) => WorkResult::Infra(reason),
        Failure::Spent(e, _) => failed(*e),
    }
}

impl<A: Adapter> CliWorker<A> {
    fn collect(&mut self, job: Work<'_>) -> Result<Collected, Failure> {
        let workspace = self
            .adapter
            .workspace(job.offering)
            .map_err(Failure::Infra)?;
        let id = check_attempt_id(job.attempt_id)
            .map_err(|_| Failure::Infra(WorkerFailure::Snapshot))?;
        let root = self
            .worktrees
            .canonicalize()
            .map_err(|_| Failure::Infra(WorkerFailure::Snapshot))?;
        let tmp = tempfile::Builder::new()
            .prefix(id)
            .rand_bytes(0)
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(root)
            .map_err(|_| Failure::Infra(WorkerFailure::Snapshot))?;
        let workdir = tmp.path();
        let hide = |path: &OsStr| workspace.hidden(path);
        let (seed, reset) = {
            // A worker thread waits as long as the reference does: the manager is not
            // blocked, and a short wait failed attempts while a merge held the lock.
            let _lock = job
                .git
                .lock(DEFAULT_LOCK_TIMEOUT)
                .map_err(|_| Failure::Infra(WorkerFailure::Snapshot))?;
            let seed = seed::prepare(&job);
            job.git
                .materialize(&seed.0, workdir, "main", Some(&hide))
                .map_err(|_| Failure::Infra(WorkerFailure::Snapshot))?;
            seed
        };
        let minutes = u64::try_from(job.card.spec.timeout_min)
            .ok()
            .filter(|m| *m > 0)
            .ok_or(Failure::Infra(WorkerFailure::Transient))?;
        let denied = if job.offering.harness == "claude" {
            seed::restrictions(&job, None)
        } else {
            Vec::new()
        };
        let (response, stopped) = match self.adapter.invoke(Request {
            workdir,
            offering: job.offering,
            effort: job.effort,
            prompt: &prompt::render(&job, &reset),
            write_deny: &denied,
            timeout: Duration::from_secs(minutes.saturating_mul(60)),
        }) {
            Ok(response) => (response, false),
            // The pool ended the process group for a full stop. Keep the partial work
            // for the next attempt, as the reference takes a final snapshot (§11.2),
            // while preserving critical/route failures a stop cannot cause.
            Err(
                Failure::Task
                | Failure::Infra(
                    WorkerFailure::Transient | WorkerFailure::Timeout | WorkerFailure::Snapshot,
                ),
            ) if job.stop_requested() => (
                Response {
                    message: String::new(),
                    usage: Usage::default(),
                    files_read: BTreeSet::new(),
                },
                true,
            ),
            Err(e) => return Err(e),
        };
        if response.usage.ledger().is_none() && !stopped {
            return Err(Failure::Infra(WorkerFailure::Drift));
        }
        let result = final_snapshot(job, workdir, &seed, &workspace, &response.message);
        let (tree, refused) = match result {
            Ok(tree) => (Some(tree), false),
            Err(Failure::Task) => (None, true),
            Err(Failure::Infra(WorkerFailure::Snapshot)) => (None, false),
            Err(_) if stopped => (None, false),
            Err(e) => return Err(e),
        };
        if tree.is_none() {
            // Keep the only copy until the manager can reclaim the attempt.
            let _ = tmp.keep();
        }
        Ok(Collected {
            tree,
            refused,
            status: parse_worker_status(&Value::String(response.message)),
            usage: response.usage,
            stopped,
        })
    }
}

fn final_snapshot(
    job: Work<'_>,
    workdir: &Path,
    seed: &str,
    workspace: &Workspace,
    message: &str,
) -> Result<String, Failure> {
    let hide = |path: &OsStr| workspace.hidden(path);
    // Read once outside the canonical lock. Compare to the original tree,
    // even on a resume. Missing workspace rules come back from the seed.
    let tree = job
        .git
        .collect_tree(
            workdir,
            &CollectOpts {
                base_tree: Some(job.start_tree),
                keep_hidden: Some(&hide),
                hidden_tree: Some(seed),
                refuse_links_into: &workspace.refuse_links_into,
                ..Default::default()
            },
        )
        .map_err(|e| match e {
            CanonicalError::Collect(e) if e.refused => Failure::Task,
            _ => Failure::Infra(WorkerFailure::Snapshot),
        })?;
    if !snapshot::safe_output(job.git, job.start_tree, &tree, message)
        .map_err(|_| Failure::Infra(WorkerFailure::Snapshot))?
    {
        return Err(Failure::Infra(WorkerFailure::SensitiveOutput));
    }
    // A busy lock is retried without re-reading a potentially large tree.
    for _ in 0..5 {
        let _guard = match job.git.lock(DEFAULT_LOCK_TIMEOUT) {
            Ok(lock) => lock,
            Err(LockError::Busy(_)) => continue,
            Err(_) => break,
        };
        return job
            .git
            .snapshot_wip(
                workdir,
                job.attempt_id,
                job.base_sha,
                Some(job.start_tree),
                Some(&tree),
            )
            .map(|s| s.tree)
            .map_err(|_| Failure::Infra(WorkerFailure::Snapshot));
    }
    Err(Failure::Infra(WorkerFailure::Snapshot))
}
