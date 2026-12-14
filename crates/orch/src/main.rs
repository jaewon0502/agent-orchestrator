//! Explicit internal commands. Bind a managed CLI only on a selected
//! worker or verifier dispatch. Local checks never need an account.

use std::process::ExitCode;
use std::{env, ffi::OsString};

use orch::workers::{Bindings, ManagedPool};
use orch_adapter_codex::CodexAdapter;
use orch_engine::manager::blind::Details;
use orch_engine::manager::ports::{LiveJudge, Review, Verdict, WorkerFailure};
use orch_engine::manager::resident::{Resident, Step};
use orch_engine::manager::runtime::{self, Turn};
use orch_engine::manager::{Error, pinned, sample};
use orch_engine::state::StatePaths;
use orch_tui::maedeup::terminal;
use std::path::Path;

struct ManagedJudge<'a> {
    paths: &'a StatePaths,
    details: Details,
    spend: Option<orch_engine::manager::cli::Usage>,
}

impl LiveJudge for ManagedJudge<'_> {
    fn try_judge(&mut self, job: Review<'_>, summary: &str) -> Result<Verdict, WorkerFailure> {
        self.spend = None;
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
        let verdict = judge.try_judge(job, summary);
        // Before the error returns: a refused answer still has its ledger row (§12).
        self.spend = judge.spend();
        let verdict = verdict?;
        self.details = judge.details();
        Ok(verdict)
    }

    fn details(&self) -> Details {
        self.details.clone()
    }

    fn spend(&self) -> Option<orch_engine::manager::cli::Usage> {
        self.spend.clone()
    }
}

fn state_paths() -> Result<StatePaths, Error> {
    // A malformed override must never select a different installation.
    for key in [orch_engine::state::STATE_ENV, "HOME"] {
        if matches!(env::var(key), Err(env::VarError::NotUnicode(_))) {
            return Err(Error::Invalid("invalid manager state path"));
        }
    }
    let cwd = env::current_dir().map_err(|_| Error::Invalid("working directory unavailable"))?;
    StatePaths::from_env(|name| env::var(name).ok(), &cwd, None)
        .ok_or(Error::Invalid("manager state unavailable"))
}

fn dispatch(
    action: &str,
    repo: &str,
    card: &str,
    expected: &str,
    extra: &[OsString],
) -> Result<Turn, Error> {
    runtime::install_stop_handlers()?;
    let paths = state_paths()?;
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
                spend: None,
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
        |offering| Bindings::managed().bind(&paths, card, offering),
    )
}

fn resident(repo: &str, python: &Path) -> Result<(), Error> {
    use std::time::Duration;
    runtime::install_stop_handlers()?;
    let paths = state_paths()?;
    let mut judge = ManagedJudge {
        paths: &paths,
        details: Details::default(),
        spend: None,
    };
    let mut measure = sample::local;
    let mut manager = Resident::open(
        &paths,
        repo,
        python,
        ManagedPool::new(&paths),
        &mut measure,
        &runtime::WallClock,
    )?;
    let mut failure = None;
    loop {
        match manager.step(&mut judge) {
            Ok(Step::Stopped) => break,
            Ok(Step::Progress) => continue,
            Ok(Step::Idle | Step::Draining) => {}
            Err(error) => {
                // step latches shutdown first. Keep collecting other workers
                // before the lock goes away, even if a result failed to save.
                failure.get_or_insert(error);
                if manager.active() == 0 {
                    break;
                }
            }
        }
        let ms = if manager.active() == 0 { 1000 } else { 250 };
        std::thread::sleep(Duration::from_millis(ms));
    }
    failure.map_or(Ok(()), Err)
}

const MAEDEUP_USAGE: &str = "orch maedeup [--p0] [--dump 100x30] [--still] [--no-save]";

fn maedeup(args: &[OsString]) -> ExitCode {
    let mut p0 = false;
    let mut options = terminal::Options::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("-h" | "--help") => {
                println!(
                    "{MAEDEUP_USAGE}\n매듭 읽기 전용 화면을 엽니다. --dump는 한 화면만 출력합니다.\n--p0는 기존 병렬 매니저의 상태 소켓에 연결합니다.\n--still은 움직임을 끄고 --no-save는 저장된 화면 설정을 읽거나 쓰지 않습니다."
                );
                return ExitCode::SUCCESS;
            }
            Some("--p0") if !p0 => p0 = true,
            Some("--still") if !options.still => options.still = true,
            Some("--no-save") if !options.no_save => options.no_save = true,
            Some("--dump") if options.dump.is_none() => {
                let Some(size) = args
                    .next()
                    .and_then(|s| s.to_str())
                    .and_then(terminal::dimensions)
                else {
                    eprintln!("{MAEDEUP_USAGE}");
                    return ExitCode::from(2);
                };
                options.dump = Some(size);
            }
            _ => {
                eprintln!("{MAEDEUP_USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    let Ok(paths) = state_paths() else {
        eprintln!("매듭 설치 경로를 확인할 수 없습니다.");
        return ExitCode::FAILURE;
    };
    let socket = paths.human_socket();
    match terminal::watch(paths.root, socket, options, p0) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [] => ExitCode::SUCCESS,
        [command, args @ ..] if command == "maedeup" => maedeup(args),
        [opt] if opt == "--help" || opt == "-h" => {
            println!(
                "orch — agent orchestrator\n{MAEDEUP_USAGE}\nInternal manager dispatch is available to configured installations."
            );
            ExitCode::SUCCESS
        }
        [cmd, action, repo, python] if cmd == "__manager" && action == "--resident-local" => {
            let Some(repo) = repo.to_str().filter(|s| !s.is_empty()) else {
                return ExitCode::from(2);
            };
            if !Path::new(python).is_absolute() {
                return ExitCode::from(2);
            }
            match resident(repo, Path::new(python)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    let message = match error {
                        Error::Invalid(reason) => reason,
                        _ => "resident manager failed",
                    };
                    eprintln!("{message}");
                    ExitCode::FAILURE
                }
            }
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
