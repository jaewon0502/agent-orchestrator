//! Cross-branch integration with the Codex adapter. See README.md in this directory.
//! Only a newly compiled local fake is executable. No discovery or real accounts.
use orch_adapter_codex::{CodexAdapter, Failure as Refusal, LaunchSpec, Role, RunFailure};
use orch_engine::manager::cli::{Adapter, CliWorker, Failure, Request, Response, Usage, Workspace};
use orch_engine::manager::ports::WorkerFailure;
use orch_engine::router::Offering;
use orch_harness::WorkerAdapter;
use std::path::PathBuf;

struct Codex {
    executable: PathBuf,
    seat: PathBuf,
    route: String,
}

fn classify(err: RunFailure) -> Failure {
    use WorkerFailure::*;
    Failure::Infra(match err.reason {
        Refusal::LoginRequired | Refusal::InvalidHome => LoginRequired,
        Refusal::HomeBusy | Refusal::Io | Refusal::Transient => Transient,
        Refusal::InvalidLaunch
        | Refusal::Drift
        | Refusal::MalformedOutput
        | Refusal::OutputTooLarge => Drift,
        Refusal::Timeout => Timeout,
        Refusal::TaskFailed => return Failure::Task,
        Refusal::LimitReached => err
            .limits
            .iter()
            .filter(|w| w.used_percent >= 100.)
            .filter_map(|w| w.resets_at)
            .max()
            .map_or(LimitReached, LimitUntil),
    })
}

impl Adapter for Codex {
    fn workspace(&self, o: &Offering) -> Result<Workspace, WorkerFailure> {
        let cap = CodexAdapter.capability();
        if o.harness != cap.harness || o.route != self.route {
            return Err(WorkerFailure::Transient);
        }
        Ok(Workspace {
            rule_names: cap.workspace_rule_names,
            root_rule_names: cap.workspace_rule_root_names,
            refuse_links_into: vec![self.seat.clone()],
        })
    }

    fn invoke(&mut self, req: Request<'_>) -> Result<Response, Failure> {
        let spec = LaunchSpec {
            executable: &self.executable,
            workdir: req.workdir,
            login_home: &self.seat,
            role: Role::WorkspaceWrite,
            model: &req.offering.model,
            effort: req.effort.ok_or(Failure::Infra(WorkerFailure::Drift))?,
        };
        let report = spec
            .run_with_limits(req.prompt, req.timeout)
            .map_err(classify)?;
        let mut usage = Usage::default();
        if let Some(u) = report.usage {
            usage.input = u
                .input
                .checked_sub(u.cached_input)
                .ok_or(Failure::Infra(WorkerFailure::Drift))?;
            usage.cache_read = u.cached_input;
            usage.output = u.output;
        }
        Ok(Response {
            message: report.text,
            usage,
        })
    }
}

#[path = "../../../orch-engine/tests/manager.rs"]
mod manager;

#[test]
fn external_codex_adapter() {
    let bin = tempfile::tempdir().unwrap();
    let seat = tempfile::Builder::new()
        .permissions(<std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700))
        .tempdir()
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut worker = CliWorker {
        worktrees: root.path().to_owned(),
        adapter: Codex {
            executable: manager::cli::compile_fake(bin.path()),
            seat: seat.path().to_owned(),
            route: "local".into(),
        },
    };
    manager::cli::exercise(&mut worker);
}
