//! Single-phase commands. Only explicit worker dispatch may
//! initialize account slots, read a pin or perform a probe.

use std::env;
use std::process::ExitCode;

use orch::codex::Codex;
use orch_adapter_codex::CodexAdapter;
use orch_engine::manager::ports::WorkerFailure;
use orch_engine::manager::runtime::{self, Turn};
use orch_engine::manager::{Error, pinned, sample};
use orch_engine::state::StatePaths;

fn dispatch(action: &str, repo: &str, card: &str, expected: &str) -> Result<Turn, Error> {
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
    runtime::worker_once(
        &paths,
        repo,
        card,
        expected,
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
        [cmd, action, repo, card, expected]
            if cmd == "__manager" && (action == "--worker-once" || action == "--check-once") =>
        {
            let (Some(action), Some(repo), Some(card), Some(expected)) = (
                action.to_str(),
                repo.to_str(),
                card.to_str(),
                expected.to_str(),
            ) else {
                return ExitCode::from(2);
            };
            match dispatch(action, repo, card, expected) {
                Ok(turn) => {
                    println!(
                        "{}",
                        match turn {
                            Turn::Idle => "idle",
                            Turn::Checking => "checking",
                            Turn::Judging => "judging",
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
