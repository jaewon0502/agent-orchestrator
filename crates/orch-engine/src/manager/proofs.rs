//! The manager proves each finished milestone on the merged `main` (DESIGN.md §25.5, §27.8
//! rule 9). The commands run twice in a throwaway checkout, on a thread of their own and one
//! milestone at a time; the manager's thread stores the bundle.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use orch_contract::{Milestone, MockBoundary, PlaybookKind, ProofBundle, ProofStep};
use orch_store::{Connection, v4};
use serde_json::json;

use super::engine::{Error, Result, event};
use super::ports::Clock;
use super::previews::Previews;
use crate::events::Level;
use crate::gitops::Canonical;
use crate::loopback;
use crate::phase0::gate;
use crate::phase0::proof::{CliProofRunRequest, execute_cli_proofs, store_bundle};
use crate::state::StatePaths;

/// How long a milestone waits after its proofs could not be started at all.
const RETRY_S: f64 = 60.0;

struct Task {
    goal_id: String,
    milestone: Milestone,
    cancel: Arc<AtomicBool>,
    thread: JoinHandle<std::result::Result<ProofBundle, &'static str>>,
}

/// The proof run in progress, if any.
#[derive(Default)]
pub(super) struct Proofs {
    task: Option<Task>,
    retry_at: BTreeMap<(String, &'static str), f64>,
    /// The folders of the M1 previews, made from those proofs.
    previews: Previews,
}

struct Job {
    git: Arc<Canonical>,
    state_root: PathBuf,
    bundle_id: String,
    goal_id: String,
    milestone: Milestone,
    sha: String,
    playbook: PlaybookKind,
    steps: Vec<ProofStep>,
    mocks: Vec<MockBoundary>,
    now: f64,
    cancel: Arc<AtomicBool>,
}

impl Job {
    fn run(&self) -> std::result::Result<ProofBundle, &'static str> {
        let dir = tempfile::Builder::new()
            .prefix("orch-proof-")
            .tempdir()
            .map_err(|_| "no room for a checkout")?;
        let work_dir = dir.path().join("tree");
        self.git
            .tree_of(&self.sha)
            .and_then(|tree| self.git.write_files(&tree, &work_dir))
            .map_err(|_| "the checkout failed")?;
        execute_cli_proofs(
            &CliProofRunRequest {
                bundle_id: &self.bundle_id,
                goal_id: &self.goal_id,
                card_id: None,
                milestone: self.milestone,
                sha: &self.sha,
                playbook: self.playbook,
                state_root: &self.state_root,
                work_dir: &work_dir,
                steps: &self.steps,
                mocks: &self.mocks,
                now: self.now,
            },
            &self.cancel,
        )
        .map_err(|_| "the proofs could not be recorded")
    }
}

impl Drop for Proofs {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.cancel.store(true, Ordering::Relaxed);
            let _ = task.thread.join();
        }
    }
}

impl Proofs {
    pub(super) fn busy(&self) -> bool {
        self.task.is_some() || self.previews.busy()
    }

    /// End the running commands; [`Self::collect`] still joins them.
    pub(super) fn cancel(&self) {
        self.previews.cancel();
        if let Some(task) = &self.task {
            task.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Store the bundle of a finished run. One that was ended, or whose goal no longer needs
    /// it, leaves nothing.
    pub(super) fn collect(&mut self, conn: &mut Connection, clock: &dyn Clock) -> Result<bool> {
        let shown = self.previews.collect(conn, clock.now())?;
        let Some(task) = self.task.take_if(|t| t.thread.is_finished()) else {
            return Ok(shown);
        };
        let result = task
            .thread
            .join()
            .map_err(|_| Error::Invalid("the proof thread failed"))?;
        let now = clock.now();
        let running = v4::get_goal_v4_meta(conn, &task.goal_id)?
            .is_some_and(|m| m.phase == "running")
            && gate::due(conn, &task.goal_id, task.milestone)?;
        if task.cancel.load(Ordering::Relaxed) || !running {
            return Ok(true);
        }
        match result {
            Ok(bundle) => {
                store_bundle(conn, &bundle)?;
                orch_store::write(conn, |tx| {
                    gate::clear_rerun(tx, &task.goal_id, task.milestone)
                })?;
            }
            Err(reason) => {
                let key = (task.goal_id.clone(), task.milestone.as_str());
                self.retry_at.insert(key, now + RETRY_S);
                orch_store::write(conn, |tx| {
                    event(
                        tx,
                        "admission_blocked",
                        Level::Warn,
                        &[("goal", &task.goal_id), ("host", "mac")],
                        json!({"reasons": [reason]}),
                        now,
                    )
                })?;
            }
        }
        Ok(true)
    }

    /// Start the proofs of the first milestone that needs them.
    pub(super) fn advance(
        &mut self,
        conn: &mut Connection,
        git: &Arc<Canonical>,
        paths: &StatePaths,
        repo: &str,
        clock: &dyn Clock,
    ) -> Result<bool> {
        if orch_store::user_version(conn)? < 4 {
            return Ok(false);
        }
        let now = clock.now();
        let shown = self.previews.advance(conn, git, paths, repo, now)?;
        if self.task.is_some() {
            return Ok(shown);
        }
        self.retry_at.retain(|_, at| *at > now);
        for goal_id in gate::running_goals(conn, repo)? {
            for (milestone, steps) in gate::steps(conn, &goal_id)? {
                if self
                    .retry_at
                    .contains_key(&(goal_id.clone(), milestone.as_str()))
                    || !gate::due(conn, &goal_id, milestone)?
                {
                    continue;
                }
                let sha = match gate::rerun_sha(conn, &goal_id, milestone)? {
                    Some(sha) => sha,
                    None => git.rev_parse(crate::mergeq::MAIN_REF)?,
                };
                let playbook = v4::get_goal_v4_meta(conn, &goal_id)?
                    .and_then(|m| serde_json::from_value(json!(m.playbook)).ok())
                    .unwrap_or(PlaybookKind::Feature);
                let cancel = Arc::new(AtomicBool::new(false));
                let job = Job {
                    git: Arc::clone(git),
                    state_root: paths.root.clone(),
                    bundle_id: bundle_id(conn, &goal_id, milestone)?,
                    goal_id: goal_id.clone(),
                    milestone,
                    sha,
                    playbook,
                    steps,
                    mocks: loopback::mocks(conn, repo)?,
                    now,
                    cancel: Arc::clone(&cancel),
                };
                let thread = std::thread::Builder::new()
                    .name("orch-proof".to_owned())
                    .spawn(move || job.run())
                    .map_err(|_| Error::Invalid("cannot start the proof thread"))?;
                self.task = Some(Task {
                    goal_id,
                    milestone,
                    cancel,
                    thread,
                });
                return Ok(true);
            }
        }
        Ok(shown)
    }
}

/// The next bundle id of a milestone, such as `G1-M1-2`. Bundles are never removed.
fn bundle_id(conn: &Connection, goal_id: &str, milestone: Milestone) -> Result<String> {
    let milestone = milestone.as_str();
    let made: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM proof_bundles WHERE goal_id = ?1 AND milestone = ?2",
            (goal_id, milestone),
            |r| r.get(0),
        )
        .map_err(orch_store::StoreError::from)?;
    Ok(format!("{goal_id}-{milestone}-{}", made + 1))
}
