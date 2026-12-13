//! Explicit internal commands. Bind a managed CLI only on a selected
//! worker or verifier dispatch. Local checks never need an account.

use std::env;
use std::process::ExitCode;

use orch::codex::Codex;
use orch_adapter_codex::CodexAdapter;
use orch_engine::manager::blind::Details;
use orch_engine::manager::ports::{LiveJudge, Review, Verdict, WorkerFailure};
use orch_engine::manager::runtime::{self, Turn};
use orch_engine::manager::{Error, pinned, sample};
use orch_engine::state::StatePaths;
use std::path::Path;

struct ManagedJudge<'a> {
    paths: &'a StatePaths,
    details: Details,
}

impl LiveJudge for ManagedJudge<'_> {
    fn try_judge(&mut self, job: Review<'_>, summary: &str) -> Result<Verdict, WorkerFailure> {
        let o = job.offering;
        if o.harness != "codex"
            || o.route != "codex_chatgpt"
            || o.limit_owner != "openai:subscription"
            || o.model_vendor != "openai"
        {
            return Err(WorkerFailure::Drift);
        }
        let slots = runtime::codex_homes(self.paths).map_err(|_| WorkerFailure::LoginRequired)?;
        let exe = pinned::resolve(self.paths, &CodexAdapter)?;
        let mut judge = orch::verifier::Verifier::new(&exe, &slots).with_stop(self.paths);
        let verdict = judge.try_judge(job, summary)?;
        self.details = judge.details();
        Ok(verdict)
    }

    fn details(&self) -> Details {
        self.details.clone()
    }
}

fn dispatch(
    action: &str,
    repo: &str,
    card: &str,
    expected: &str,
    extra: &[std::ffi::OsString],
) -> Result<Turn, Error> {
    runtime::install_stop_handlers()?;
    // A malformed override must never select a different installation.
    for key in [orch_engine::state::STATE_ENV, "HOME"] {
        if matches!(env::var(key), Err(env::VarError::NotUnicode(_))) {
            return Err(Error::Invalid("invalid manager state path"));
        }
    }
    let cwd = env::current_dir().map_err(|_| Error::Invalid("working directory unavailable"))?;
    let paths = StatePaths::from_env(|name| env::var(name).ok(), &cwd, None)
        .ok_or(Error::Invalid("manager state unavailable"))?;
    if action == "--check-once" {
        return runtime::check_once(&paths, repo, card, expected);
    }
    let python = extra.first().map(Path::new);
    if let Some(python) = python {
        if action == "--check-local" {
            return runtime::check_local(&paths, repo, card, expected, python);
        }
        if action == "--finish-once" {
            let mut judge = ManagedJudge {
                paths: &paths,
                details: Details::default(),
            };
            return runtime::finish_once(
                &paths,
                repo,
                card,
                expected,
                python,
                runtime::Finish {
                    expected_verifier: extra[1]
                        .to_str()
                        .ok_or(Error::Invalid("invalid verifier offering"))?,
                    judge: &mut judge,
                    measure: &mut sample::local,
                },
            );
        }
    }
    runtime::worker_with_environment(
        &paths,
        repo,
        card,
        expected,
        python,
        &mut sample::local,
        |offering| {
            if offering.harness != "codex"
                || offering.route != "codex_chatgpt"
                || offering.limit_owner != "openai:subscription"
                || offering.model_vendor != "openai"
            {
                return Err(WorkerFailure::Drift);
            }
            let slots = runtime::codex_homes(&paths).map_err(|_| WorkerFailure::LoginRequired)?;
            let exe = pinned::resolve(&paths, &CodexAdapter)?;
            let binding = Codex::new(&exe, offering, &slots)?;
            Ok(binding.has_free_home()?.then_some(binding))
        },
    )
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [] => ExitCode::SUCCESS,
        [opt] if opt == "--help" || opt == "-h" => {
            println!(
                "orch — agent orchestrator\nInternal manager dispatch is available to configured installations."
            );
            ExitCode::SUCCESS
        }
        [cmd, action, repo, card, expected, extra @ ..]
            if cmd == "__manager"
                && matches!(
                    (action.to_str(), extra.len()),
                    (Some("--worker-once" | "--check-once"), 0)
                        | (Some("--worker-local" | "--check-local"), 1)
                        | (Some("--finish-once"), 2)
                ) =>
        {
            let (Some(action), Some(repo), Some(card), Some(expected)) = (
                action.to_str(),
                repo.to_str(),
                card.to_str(),
                expected.to_str(),
            ) else {
                return ExitCode::from(2);
            };
            match dispatch(action, repo, card, expected, extra) {
                Ok(turn) => {
                    println!(
                        "{}",
                        match turn {
                            Turn::Idle => "idle",
                            Turn::Checking => "checking",
                            Turn::Judging => "judging",
                            Turn::Pinned => "pinned",
                            Turn::Queued => "queued",
                            Turn::Merged => "merged",
                            Turn::Held => "held",
                            Turn::Retry => "retry",
                        }
                    );
                    ExitCode::SUCCESS
                }
                // Invalid carries a fixed diagnostic. Other errors can include
                // local filenames, model output or arbitrary database values.
                Err(error) => {
                    let message = match error {
                        Error::Invalid(reason) => reason,
                        _ => "manager dispatch failed",
                    };
                    eprintln!("{message}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => {
            eprintln!("Unsupported command or invalid arguments");
            ExitCode::from(2)
        }
    }
}
