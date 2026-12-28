//! One-shot R1 execution. The executable supplies the adapter and binds the
//! selected route to a managed account. Only the manager owns the git trees.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use serde_json::Value;

use super::envcache::Project;
use super::ports::{Facts, Work, WorkResult, Worker, WorkerFailure};
use super::turn::{Watch, deadline};
use super::worker_status::{WorkerStatus, parse_worker_status};
use super::{prompt, scope, seed, self_check, snapshot};
use crate::casefold::casefold;
use crate::gitops::{
    Canonical, CanonicalError, CollectOpts, DEFAULT_LOCK_TIMEOUT, LockError, check_attempt_id,
    glob_text,
};
use crate::loopback::Stubs;
use crate::router::Offering;

/// How long the collector waits for the repository. The next minute brings another turn.
const COLLECT_LOCK: Duration = Duration::from_secs(5);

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
        is_rule_file(path, self.rule_names, self.root_rule_names)
    }
}

/// Whether a CLI would take `path` for rules of its own: by a name anywhere, or at the top.
pub(super) fn is_rule_file<S: AsRef<str>>(path: &OsStr, names: &[S], at_top: &[S]) -> bool {
    glob_text(path).split('/').enumerate().any(|(i, part)| {
        let name = casefold(part);
        let is = |n: &S| casefold(n.as_ref()) == name;
        names.iter().any(is) || (i == 0 && at_top.iter().any(is))
    })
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
    /// The installed packages the worker's own test runs use (§24.2).
    pub project: &'a Project,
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
    /// What the CLI says the turn costs at the prices of the API, in millionths of a dollar.
    pub usd_micros: Option<u64>,
    /// The limit the turn went past on bought credits (§12).
    pub past_limit: Option<Box<WorkerFailure>>,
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
            #[allow(clippy::cast_precision_loss)]
            usd_est: self.usd_micros.map(|n| n as f64 / 1e6),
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
    /// The boxed refusal of a turn whose CLI had already reported its usage, for the
    /// ledger row of the run (§12).
    Spent(Box<Failure>, Usage),
}

/// Implemented at the composition root. The selected adapter owns process
/// supervision, account locking, environment, and protocol validation.
pub trait Adapter {
    /// # Errors
    /// An unavailable route must refuse before starting a process.
    fn workspace(&self, offering: &Offering) -> Result<Workspace, WorkerFailure>;
    /// The packages the checks installed for the project in `workdir`.
    fn project(&self, _workdir: &Path) -> Project {
        Project::default()
    }
    /// Before a worker's turn: tell `watch` when its CLI was spawned and what it prints,
    /// and let a rule that is hit end the turn (§7.3, §12).
    fn watch(&mut self, _watch: &Arc<Watch>) {}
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

#[derive(Debug, Clone, PartialEq)]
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
        let mut watch = None;
        let mut facts = Facts::default();
        let ended = self.collect(job, &mut watch, &mut facts);
        observed(ended, watch.as_deref(), facts)
    }
}

fn observed(
    ended: Result<Collected, Failure>,
    watch: Option<&Watch>,
    mut facts: Facts,
) -> WorkResult {
    let result = match ended {
        Ok(turn) if turn.stopped => WorkResult::Stopped { tree: turn.tree },
        Ok(turn) => {
            facts.usage = None;
            WorkResult::Collected(Box::new(turn))
        }
        Err(e) => failed(e, watch),
    };
    facts.timed_out =
        matches!(result, WorkResult::Failed(_)) && watch.is_some_and(Watch::timed_out);
    result.observed(facts)
}

fn failed(e: Failure, watch: Option<&Watch>) -> WorkResult {
    match e {
        Failure::Task => WorkResult::Failed(
            watch
                .and_then(Watch::failure)
                .unwrap_or_else(|| "worker task failed".into()),
        ),
        Failure::Infra(reason) => WorkResult::Infra(reason),
        Failure::Spent(e, _) => failed(*e, watch),
    }
}

impl<A: Adapter> CliWorker<A> {
    fn collect(
        &mut self,
        job: Work<'_>,
        watched: &mut Option<Arc<Watch>>,
        facts: &mut Facts,
    ) -> Result<Collected, Failure> {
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
        let result = self.turn(job, &workspace, tmp.path(), watched, facts);
        // Without a tree the folder is the only copy, kept until the manager can reclaim it.
        let folder = tmp.keep();
        if !matches!(&result, Ok(turn) if turn.tree.is_none()) {
            super::kept::remove_tree(&folder);
        }
        result
    }

    fn turn(
        &mut self,
        job: Work<'_>,
        workspace: &Workspace,
        workdir: &Path,
        watched: &mut Option<Arc<Watch>>,
        facts: &mut Facts,
    ) -> Result<Collected, Failure> {
        let hide = |path: &OsStr| workspace.hidden(path);
        let (seed, reset) = {
            // A worker thread waits as long as the reference does: the manager is not
            // blocked, and a short wait failed attempts while a merge held the lock.
            let _lock = job
                .git
                .lock(DEFAULT_LOCK_TIMEOUT)
                .map_err(|_| Failure::Infra(WorkerFailure::Snapshot))?;
            let seed = seed::prepare(&job).map_err(|_| Failure::Infra(WorkerFailure::Snapshot))?;
            job.git
                .materialize(&seed.0, workdir, "main", Some(&hide))
                .map_err(|_| Failure::Infra(WorkerFailure::Snapshot))?;
            seed
        };
        // Without all its packages a worker still can write; the checks have them in any case.
        // The links that were made stay the manager's (see [`Files::packages`]).
        let project = self.adapter.project(workdir);
        let _ = project.attach(workdir);
        let stubs = Stubs::start(job.mocks, workdir).ok();
        let project = match &stubs {
            Some(stubs) => project.with_stubs(stubs),
            None => project,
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
        let timeout = Duration::from_secs(minutes.saturating_mul(60));
        let watch = Arc::clone(watched.insert(Arc::new(Watch::new(&seed, timeout))));
        self.adapter.watch(&watch);
        let mut files = Files {
            job,
            workdir,
            seed: &seed,
            workspace,
            packages: project.links(),
            stored: job.start_tree.to_owned(),
            rules: scope::Rules::new(&job),
        };
        let packages = files.packages;
        let check = self_check::command(&job, workspace, (workdir, &seed, packages));
        let ended = watch.during(
            || files.partial(),
            || {
                self.adapter.invoke(Request {
                    workdir,
                    offering: job.offering,
                    effort: job.effort,
                    prompt: &prompt::render(&job, &reset, check.as_deref()),
                    write_deny: &denied,
                    project: &project,
                    timeout,
                })
            },
        );
        // This manager saw the end, so the next one has nothing to learn from its report.
        deadline::forget(workdir);
        let (ended, spent) = match ended {
            Ok(response) => {
                let usage = response.usage.clone();
                (Ok(response), Some(usage))
            }
            Err(Failure::Spent(e, usage)) => (Err(*e), Some(usage)),
            Err(e) => (Err(e), None),
        };
        let ran =
            watch.started() && !matches!(ended, Err(Failure::Infra(WorkerFailure::NotStarted)));
        facts.usage = spent
            .filter(|usage| usage.ledger().is_some())
            .or_else(|| ran.then(Usage::default));
        let (response, stopped) = match watch.judge(ended) {
            Ok(response) => (response, false),
            // The worker was cut short. Its work so far stays, the last minute included
            // (§7.3), while a critical or route failure keeps nothing.
            Err(
                e @ (Failure::Task
                | Failure::Infra(
                    WorkerFailure::Transient
                    | WorkerFailure::Killed
                    | WorkerFailure::Timeout
                    | WorkerFailure::Snapshot,
                )),
            ) => {
                // The pool ended the process group for a full stop. Keep the partial work
                // for the next attempt, as the reference takes a final snapshot (§11.2).
                if !job.stop_requested() {
                    let _ = files.partial();
                    files.tell(facts);
                    return Err(e);
                }
                (
                    Response {
                        message: String::new(),
                        usage: Usage::default(),
                        files_read: BTreeSet::new(),
                    },
                    true,
                )
            }
            Err(e) => return Err(e),
        };
        if response.usage.ledger().is_none() && !stopped {
            return Err(Failure::Infra(WorkerFailure::Drift));
        }
        let finished = files.finish(&response.message);
        files.tell(facts);
        let (tree, refused) = match finished {
            Ok(tree) => (Some(tree), false),
            Err(Failure::Task) => (None, true),
            Err(Failure::Infra(WorkerFailure::Snapshot)) => (None, false),
            Err(_) if stopped => (None, false),
            Err(e) => return Err(e),
        };
        Ok(Collected {
            tree,
            refused,
            status: parse_worker_status(&Value::String(response.message)),
            usage: response.usage,
            stopped,
        })
    }
}

/// The tree of the files in `workdir`, which was made of `seed` for a change of `start`. What is
/// `hidden` comes from the seed, and `packages` of the manager's are no work of the worker's.
pub(super) fn collect(
    git: &Canonical,
    workdir: &Path,
    (start, seed): (&str, &str),
    hidden: &dyn Fn(&OsStr) -> bool,
    refuse_links_into: &[PathBuf],
    packages: bool,
) -> Result<String, CanonicalError> {
    let in_packages = |path: &OsStr| {
        Path::new(path)
            .components()
            .any(|part| part.as_os_str() == "node_modules")
    };
    git.collect_tree(
        workdir,
        &CollectOpts {
            base_tree: Some(start),
            keep_hidden: Some(hidden),
            hidden_tree: Some(seed),
            leave_out: packages.then_some(&in_packages),
            refuse_links_into,
            ..Default::default()
        },
    )
}

/// The worktree of one attempt, as its snapshots read it.
struct Files<'a> {
    job: Work<'a>,
    workdir: &'a Path,
    seed: &'a str,
    workspace: &'a Workspace,
    /// Whether `node_modules` is the manager's, and no work of the worker's.
    packages: bool,
    /// The last tree a snapshot stored, or the start.
    stored: String,
    rules: scope::Rules,
}

impl Files<'_> {
    // Read outside the canonical lock. Compare to the original tree,
    // even on a resume. Missing workspace rules come back from the seed.
    fn read(&self) -> Result<String, Failure> {
        let hide = |path: &OsStr| self.workspace.hidden(path);
        let trees = (self.job.start_tree, self.seed);
        let links = &self.workspace.refuse_links_into;
        collect(
            self.job.git,
            self.workdir,
            trees,
            &hide,
            links,
            self.packages,
        )
        .map_err(|e| match e {
            CanonicalError::Collect(e) if e.refused => Failure::Task,
            _ => Failure::Infra(WorkerFailure::Snapshot),
        })
    }

    fn safe(&self, tree: &str, message: &str) -> Result<(), Failure> {
        match snapshot::safe_output(self.job.git, self.job.start_tree, tree, message) {
            Ok(true) => Ok(()),
            Ok(false) => Err(Failure::Infra(WorkerFailure::SensitiveOutput)),
            Err(_) => Err(Failure::Infra(WorkerFailure::Snapshot)),
        }
    }

    // None while another holder keeps the repository lock.
    fn store(&self, tree: &str, wait: Duration) -> Result<Option<String>, Failure> {
        let job = &self.job;
        let _guard = match job.git.lock(wait) {
            Ok(lock) => lock,
            Err(LockError::Busy(_)) => return Ok(None),
            Err(_) => return Err(Failure::Infra(WorkerFailure::Snapshot)),
        };
        job.git
            .snapshot_wip(
                self.workdir,
                job.attempt_id,
                job.base_sha,
                Some(job.start_tree),
                Some(tree),
            )
            .map(|s| Some(s.tree))
            .map_err(|_| Failure::Infra(WorkerFailure::Snapshot))
    }

    /// The collector's snapshot of a turn that is not over (§7.3): what is there now, stored
    /// under the rules of the final one when it differs from the last one. A failure is
    /// made up for by the next snapshot, unless the tree is refused as it is.
    fn partial(&mut self) -> Result<String, Failure> {
        let tree = self.read()?;
        if tree != self.stored
            && self.safe(&tree, "").is_ok()
            && matches!(self.store(&tree, COLLECT_LOCK), Ok(Some(_)))
        {
            self.stored.clone_from(&tree);
            self.rules.read(&self.job, &tree);
            if let Some(told) = self.job.scope
                && !self.rules.scope.seen.is_empty()
            {
                *told.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(self.rules.scope.clone());
            }
        }
        Ok(tree)
    }

    fn finish(&mut self, message: &str) -> Result<String, Failure> {
        let tree = self.read()?;
        self.safe(&tree, message)?;
        // A busy lock is retried without re-reading a potentially large tree.
        for _ in 0..5 {
            if let Some(tree) = self.store(&tree, DEFAULT_LOCK_TIMEOUT)? {
                self.rules.read(&self.job, &tree);
                return Ok(tree);
            }
        }
        Err(Failure::Infra(WorkerFailure::Snapshot))
    }

    /// What the snapshots showed, for the next worker and the person. The last one was taken.
    fn tell(&mut self, facts: &mut Facts) {
        let scope = std::mem::take(&mut self.rules.scope);
        facts.scope = (!scope.seen.is_empty()).then_some(scope);
        let job = &self.job;
        facts.uncollected = scope::uncollected(job.git, job.card, job.start_tree, self.workdir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_harness::{Event, EventBody, ToolUse};

    /// The §5 rule for a machine under pressure reads this fact and nothing else.
    #[test]
    fn a_run_is_known_to_have_timed_out_when_the_limit_failed_the_task() {
        let ran = |calls: usize, limit: Duration| {
            let watch = Watch::new("start", limit);
            for n in 0..calls {
                watch.heard(&[Event::new(
                    "claude",
                    EventBody::ToolUse(ToolUse {
                        id: Some(n.to_string()),
                        name: "Bash".into(),
                        input: serde_json::json!({"command": n}),
                    }),
                )]);
            }
            watch.during(|| Ok("start".into()), || ());
            watch
        };
        let past = Duration::ZERO;
        let hour = Duration::from_secs(3600);
        let timeout = || Failure::Infra(WorkerFailure::Timeout);
        for (calls, limit, ended, timed_out) in [
            (1, past, timeout(), true),
            // As many calls as it may make are no runaway.
            (500, past, timeout(), true),
            // Stopped by the rule against runaway turns, just before its limit.
            (501, past, timeout(), false),
            (1, hour, Failure::Task, false),
            // The login failed it, not the limit.
            (1, past, Failure::Infra(WorkerFailure::LoginRequired), false),
        ] {
            let watch = ran(calls, limit);
            let ended = watch.judge(Err(ended));
            let (_, facts) = observed(ended, Some(&watch), Facts::default()).split();
            assert_eq!(facts.timed_out, timed_out, "{calls} {limit:?}");
        }
    }
}
