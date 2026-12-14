//! Bind one R0 verifier to the selected Codex subscription offering.
//! Authentication, leasing, process supervision and rollout checks are
//! shared with the worker. Only the verifier uses the read-only role.

use std::path::{Path, PathBuf};

use orch_engine::manager::blind::{self, Details};
use orch_engine::manager::cli::{Adapter, Usage};
use orch_engine::manager::ports::{LiveJudge, Review, Verdict, WorkerFailure};

use crate::codex::Codex;

pub struct Verifier {
    executable: PathBuf,
    homes: Vec<PathBuf>,
    details: Details,
    spend: Option<Usage>,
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
            spend: None,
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
        self.spend = None;
        if job.offering.harness != "codex" || job.offering.route != "codex_chatgpt" {
            return Err(WorkerFailure::Drift);
        }
        let binding = Codex::new(&self.executable, job.offering, &self.homes)?;
        let workspace = binding.workspace(job.offering)?;
        let binding = binding
            .try_reserve_home()?
            .ok_or(WorkerFailure::Transient)?;
        let (result, usage) = blind::run_measured(job, summary, &workspace, |req| {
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
        });
        // An answer refused afterwards still spent tokens, so it keeps its usage (§12).
        self.spend = usage;
        let (verdict, details) = result?;
        self.details = details;
        Ok(verdict)
    }

    fn details(&self) -> Details {
        self.details.clone()
    }

    fn spend(&self) -> Option<Usage> {
        self.spend.clone()
    }
}
