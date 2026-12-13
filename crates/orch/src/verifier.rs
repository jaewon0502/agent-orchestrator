//! Bind one R0 verifier to the selected subscription offering.
//! Authentication, leasing, process supervision and rollout checks are
//! shared with the worker. Only the verifier uses the read-only role.

use std::path::{Path, PathBuf};

use orch_engine::manager::blind::{self, Details};
use orch_engine::manager::cli::Adapter;
use orch_engine::manager::ports::{LiveJudge, Review, Verdict, WorkerFailure};
use orch_engine::state::StatePaths;

use crate::codex::Codex;
use crate::workers::Bindings;

/// A fresh binding for each blind review, independent of the builder's route.
pub struct ManagedJudge<'a> {
    paths: &'a StatePaths,
    details: Details,
}

impl<'a> ManagedJudge<'a> {
    #[must_use]
    pub fn new(paths: &'a StatePaths) -> Self {
        Self {
            paths,
            details: Details::default(),
        }
    }
}

impl LiveJudge for ManagedJudge<'_> {
    fn try_judge(&mut self, job: Review<'_>, summary: &str) -> Result<Verdict, WorkerFailure> {
        self.details = Details::default();
        let mut bound = Bindings::managed()
            .bind(self.paths, &job.card.id, job.offering)?
            .ok_or(WorkerFailure::Transient)?;
        let workspace = bound.workspace(job.offering)?;
        let (verdict, details) =
            blind::run(job, summary, &workspace, |req| bound.invoke_verifier(req))?;
        self.details = details;
        Ok(verdict)
    }

    fn details(&self) -> Details {
        self.details.clone()
    }
}

pub struct Verifier {
    executable: PathBuf,
    homes: Vec<PathBuf>,
    details: Details,
    stop: Option<orch_engine::state::StatePaths>,
}

impl Verifier {
    /// The caller resolves a managed pin and supplies seats for one account.
    #[must_use]
    pub fn new(executable: &Path, homes: &[PathBuf]) -> Self {
        Self {
            executable: executable.to_owned(),
            homes: homes.to_vec(),
            details: Details::default(),
            stop: None,
        }
    }

    #[must_use]
    pub fn with_stop(mut self, paths: &orch_engine::state::StatePaths) -> Self {
        self.stop = Some(paths.clone());
        self
    }
}

impl LiveJudge for Verifier {
    fn try_judge(&mut self, job: Review<'_>, summary: &str) -> Result<Verdict, WorkerFailure> {
        self.details = Details::default();
        if job.offering.harness != "codex" || job.offering.route != "codex_chatgpt" {
            return Err(WorkerFailure::Drift);
        }
        let binding = Codex::new(&self.executable, job.offering, &self.homes)?;
        let workspace = binding.workspace(job.offering)?;
        let mut binding = binding
            .try_reserve_home()?
            .ok_or(WorkerFailure::Transient)?;
        let (verdict, details) = blind::run(job, summary, &workspace, |req| {
            if self
                .stop
                .as_ref()
                .is_some_and(orch_engine::manager::runtime::pending_stop)
            {
                return Err(orch_engine::manager::cli::Failure::Infra(
                    WorkerFailure::Transient,
                ));
            }
            binding.invoke_verifier(req)
        })?;
        self.details = details;
        Ok(verdict)
    }

    fn details(&self) -> Details {
        self.details.clone()
    }
}
