//! Explicit internal commands. Bind a managed CLI only on a selected
//! worker or verifier dispatch. Local checks never need an account.

use std::process::ExitCode;
use std::{env, ffi::OsString};

use orch::planner::ManagedPlanner;
use orch::probe::Probe;
use orch::verifier::ManagedJudge;
use orch::workers::{Bindings, ManagedPool};
use orch_adapter_agy::AgyAdapter;
use orch_adapter_claude::ClaudeAdapter;
use orch_adapter_codex::CodexAdapter;
use orch_client::intent::vendor;
use orch_contract::ids::{Kind, parse_id};
use orch_contract::{ActionParams, Locale, MessageRef};
use orch_engine::human::handler::Board;
use orch_engine::human::server::ServerOptions;
use orch_engine::manager::awake::Caffeinate;
use orch_engine::manager::ports::{Clock as _, LiveJudge};
use orch_engine::manager::resident::{Resident, Step};
use orch_engine::manager::runtime::{self, Turn};
use orch_engine::manager::turn::deadline;
use orch_engine::manager::{Error, sample, self_check, watch};
use orch_engine::manager::{install, pinned};
use orch_engine::phase0::folder::{FolderGuard, inspect};
use orch_engine::platform::daemon::{self, Services};
use orch_engine::platform::promote::Platform;
use orch_engine::platform::{System, process, secrets};
use orch_engine::state::StatePaths;
use orch_tui::i18n;
use orch_tui::maedeup::terminal;

mod cred;
mod entry;
mod light;
mod script;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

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

/// The control folder the resident applies from (DESIGN.md §27.4), with the checks of
/// [`state_paths`]. Without `HOME` the configuration root is under the home the password
/// database gives, as in the reference's `Paths.default`. A root that is there must be this
/// user's, and what a symlink root points to as well (DESIGN.md, first run, P1a).
fn control_dir() -> Result<PathBuf, Error> {
    for key in [orch_engine::state::CONFIG_ENV, "HOME"] {
        if matches!(env::var(key), Err(env::VarError::NotUnicode(_))) {
            return Err(Error::Invalid("invalid manager configuration path"));
        }
    }
    let cwd = env::current_dir().map_err(|_| Error::Invalid("working directory unavailable"))?;
    let home = orch_engine::peercheck::own_home();
    let root =
        orch_engine::state::config_root_from_env(|name| env::var(name).ok(), &cwd, home.as_deref())
            .ok_or(Error::Invalid("manager configuration unavailable"))?;
    if !orch_engine::state::root_owned_or_absent(&root) {
        return Err(Error::Invalid(
            "manager configuration root owned by another user",
        ));
    }
    Ok(root.join("control"))
}

fn place() -> Result<entry::Place, Error> {
    Ok(entry::Place {
        paths: state_paths()?,
        control: control_dir()?,
        cwd: env::current_dir().map_err(|_| Error::Invalid("working directory unavailable"))?,
        home: env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute()),
    })
}

/// Run `f` on the installation this terminal is about.
fn placed(f: impl FnOnce(entry::Place) -> ExitCode) -> ExitCode {
    match place() {
        Ok(place) => f(place),
        Err(error) => {
            eprintln!("{}", diagnostic(&error));
            ExitCode::FAILURE
        }
    }
}

fn mistaken() -> ExitCode {
    eprintln!("Unsupported command or invalid arguments");
    ExitCode::from(2)
}

/// `orch login agy|codex [--home N | --status]` (DESIGN.md §6.3).
fn login(args: &[OsString]) -> ExitCode {
    let words: Vec<_> = args.iter().map(|a| a.to_str().unwrap_or("")).collect();
    let (harness, home) = match words[..] {
        [harness] => (harness, Some(1)),
        [harness, "--home", n] => match n.parse() {
            Ok(n @ 1..=8) => (harness, Some(n)),
            _ => return mistaken(),
        },
        [harness, "--status"] => (harness, None),
        _ => return mistaken(),
    };
    if !matches!(harness, "agy" | "codex") {
        return mistaken();
    }
    placed(|place| entry::log_in(&place, harness, home).emit())
}

/// `orch pause`, and `orch stop` or `orch resume` with what it is about (DESIGN.md §11.2).
fn control(command: &str, args: &[OsString]) -> ExitCode {
    let words: Vec<_> = args.iter().map(|a| a.to_str().unwrap_or("")).collect();
    let (scope, target) = match words[..] {
        [] => ("all", None),
        ["--card", id] if parse_id(id, Some(Kind::Card)).is_ok() => ("card", Some(id)),
        ["--offering", id] if !id.is_empty() => ("offering", Some(id)),
        ["--vendor", name] if !name.is_empty() => {
            let Some(vendor) = vendor(&name.to_ascii_lowercase()) else {
                return light::unknown_vendor(name).emit();
            };
            ("vendor", Some(vendor))
        }
        _ => return mistaken(),
    };
    let (scope, target) = (scope.to_owned(), target.map(str::to_owned));
    let params = match command {
        "stop" => ActionParams::Stop { scope, target },
        "resume" => ActionParams::Resume { scope, target },
        _ if target.is_none() => ActionParams::Pause { scope, target },
        _ => return mistaken(),
    };
    match params {
        ActionParams::Resume { target: None, .. } => placed(|place| entry::resume(&place).emit()),
        params => light::act(params, None, entry::agreed).emit(),
    }
}

fn dispatch(
    action: &str,
    repo: &str,
    card: &str,
    expected: &str,
    extra: &[OsString],
) -> Result<Turn, Error> {
    runtime::install_stop_handlers()?;
    keep_deadlines()?;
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
            let mut judge = ManagedJudge::new(&paths);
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
    let paths = state_paths()?;
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let platform = home
        .clone()
        .map(|home| platform(&paths, home, repo, python))
        .transpose()?;
    if env::var_os(daemon::JOB_ENV).is_some() {
        // DESIGN.md §19.4: the background job takes over only in unattended mode and from no
        // running manager. Until then a signal ends it as any program.
        while !install::job_may_run(&paths) {
            // One that was taken away while it ran, and crashed before it could leave.
            if let Some(platform) = &platform {
                platform.leave();
            }
            std::thread::sleep(JOB_WAIT);
        }
    }
    runtime::install_stop_handlers()?;
    keep_deadlines()?;
    let control = control_dir()?;
    let probe = Probe {
        paths: paths.clone(),
        search: env::var_os("PATH").unwrap_or_default(),
        home: home.clone(),
    };
    // Before the lock and the socket: it takes seconds, and no one is answered meanwhile.
    let machine = probe.look();
    let mut measure = sample::local;
    let manager = Resident::open(
        &paths,
        repo,
        python,
        ManagedPool::new(&paths),
        &mut measure,
        &runtime::WallClock,
    )?;
    // Under the manager lock and before anyone is answered.
    entry::note_serving(&paths, repo);
    let planner = ManagedPlanner::new(&paths, manager.groups());
    let logins = probe.clone();
    let mut manager = manager
        .with_planner(Box::new(planner))
        .with_login_check(Arc::new(move |harness| logins.cli(harness).login));
    if cfg!(target_os = "macos") {
        manager = manager.with_awake(Box::<Caffeinate>::default());
    }
    // A review's CLI is the manager's too: the peer check refuses it (DESIGN.md §2.1).
    let mut judge = ManagedJudge::new(&paths).with_groups(manager.groups());
    // DESIGN.md §22.4: `orch status` and `orch stop` ask this manager first.
    let check = manager.peer_check();
    let at = runtime::WallClock.now();
    // The settings show the last report (§23.1). Work goes on without a new one.
    let _ = manager.record_doctor(entry::inputs(&machine, at), home.as_deref());
    // DESIGN.md §27.4: the screens see the control folder's plan and confirm it here, and
    // §32.2: the settings applied last, `[ui] locale = "auto"` in this process's language.
    let lang = env::var("LANG").ok();
    let mut board = Board::reading(control.clone(), lang);
    if let Ok(Some(folder)) = install::folder_of(&paths, repo) {
        let config = control.parent().unwrap_or(&control).to_owned();
        let guard = FolderGuard::new(paths.root.clone(), config, home);
        let info = inspect(&folder.to_string_lossy(), &guard);
        board = board.with_detect(probe.detect(machine, info, true, Locale::Ko, false, at));
    }
    let mut board = board.with_cli_probe(move |harness| probe.cli(harness));
    if let Some(platform) = &platform {
        board = board.with_platform(Arc::clone(platform));
    }
    manager.serve_humans_with_board(ServerOptions::new(check), board)?;
    let mut ticks = Ticks {
        manager: &mut manager,
        judge: &mut judge,
    };
    let ended = drive(&mut ticks);
    // Not before the lock is let go: this may end the process.
    drop(manager);
    if let Some(platform) = platform {
        platform.leave();
    }
    ended
}

/// How often the waiting background job looks whether it may run.
const JOB_WAIT: Duration = Duration::from_secs(5);

/// What registers this manager with the operating system (DESIGN.md §23.2).
fn platform(
    paths: &StatePaths,
    home: PathBuf,
    repo: &str,
    python: &Path,
) -> Result<Arc<Platform>, Error> {
    let text = |path: &Path| {
        path.to_str()
            .map(str::to_owned)
            .ok_or(Error::Invalid("a path is not valid text"))
    };
    let orch = env::current_exe().map_err(|_| Error::Invalid("orch executable unavailable"))?;
    let orch = text(&orch)?;
    let command = |args: &[&str]| -> Vec<String> {
        std::iter::once(orch.as_str())
            .chain(args.iter().copied())
            .map(str::to_owned)
            .collect()
    };
    let probe = Probe {
        paths: paths.clone(),
        search: env::var_os("PATH").unwrap_or_default(),
        home: Some(home.clone()),
    };
    Ok(Arc::new(Platform {
        paths: paths.clone(),
        home,
        services: Services::here(),
        commands: Arc::new(System),
        backend: secrets::backend(),
        manager: command(&["__manager", "--resident-local", repo, &text(python)?]),
        watchdog: command(&["__manager", "--watch"]),
        connect: command(&["cred", "add"]),
        env: env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect(),
        clis: vec![
            pinned::capability(&ClaudeAdapter),
            pinned::capability(&AgyAdapter),
            pinned::capability(&CodexAdapter),
        ],
        find: Arc::new(move |name| probe.find(name)),
        render: Arc::new(notice_text),
    }))
}

/// The text of a notice's message, from the screen's catalog.
fn notice_text(message: &MessageRef, locale: Locale) -> String {
    let parts = i18n::message(locale, message).unwrap_or_default();
    parts
        .iter()
        .map(|part| match part {
            i18n::Part::Literal(text) => (*text).to_owned(),
            i18n::Part::Value(value) => i18n::format_value(value).into_owned(),
            i18n::Part::Text(text) => text.text.clone(),
        })
        .collect()
}

/// One look of the watchdog (DESIGN.md §18.1): it ends a manager whose heartbeat stopped, and
/// the system starts it again.
fn watch() -> Result<(), Error> {
    let paths = state_paths()?;
    let (decision, stop) = watch::watch_once(&paths, &mut process::Live::default(), watch::GRACE_S)
        .map_err(|_| Error::Invalid("watchdog cannot look at the manager"))?;
    if decision.kill {
        println!("{} {stop:?}", decision.reason);
    }
    Ok(())
}

/// Every turn this process starts keeps a deadline of its own, also when this process ends
/// first (DESIGN.md §2.1, §7.3).
fn keep_deadlines() -> Result<(), Error> {
    let orch = env::current_exe().map_err(|_| Error::Invalid("orch executable unavailable"))?;
    deadline::install(orch);
    let _ = orch_adapter_codex::install_turn_supervisor(deadline::wrap);
    Ok(())
}

/// What the resident loop needs from the manager. A trait so the loop's
/// error handling can be tested without an installation.
trait Ticker {
    fn step(&mut self) -> Result<Step, Error>;
    fn stopping(&self) -> bool;
    fn active(&self) -> usize;
    /// Waits before the next step, answering people at the socket meanwhile.
    fn wait(&mut self, wait: Duration);
}

struct Ticks<'a, M, J> {
    manager: &'a mut M,
    judge: &'a mut J,
}

impl<P: orch_engine::manager::resident::Pool, J: LiveJudge> Ticker
    for Ticks<'_, Resident<'_, P>, J>
{
    fn step(&mut self) -> Result<Step, Error> {
        self.manager.step(self.judge)
    }
    fn stopping(&self) -> bool {
        self.manager.stopping()
    }
    fn active(&self) -> usize {
        self.manager.active()
    }
    fn wait(&mut self, wait: Duration) {
        self.manager.wait(wait);
    }
}

fn drive(manager: &mut impl Ticker) -> Result<(), Error> {
    let mut failure = None;
    loop {
        match manager.step() {
            Ok(Step::Stopped) => break,
            Ok(Step::Progress) => continue,
            Ok(Step::Idle | Step::Draining) => {}
            Err(error) => {
                // Like the reference's run_forever, one broken tick does not end
                // the manager: the card it concerned was already backed off or held.
                eprintln!("manager tick failed: {}", diagnostic(&error));
                if manager.stopping() {
                    // This error latched shutdown, or came while draining. Keep
                    // collecting other workers before the lock goes away, even
                    // if a result failed to save.
                    failure.get_or_insert(error);
                    if manager.active() == 0 {
                        break;
                    }
                }
            }
        }
        let ms = if manager.active() == 0 { 1000 } else { 250 };
        manager.wait(Duration::from_millis(ms));
    }
    failure.map_or(Ok(()), Err)
}

/// Invalid carries a fixed diagnostic. Other errors can include local
/// filenames, model output or arbitrary database values, so only their kind
/// is printed.
fn diagnostic(error: &Error) -> &'static str {
    match error {
        Error::Invalid(reason) => reason,
        Error::Store(_) => "store error",
        Error::Row(_) => "unreadable row",
        Error::Git(_) => "git error",
        Error::Pin(_) => "pin error",
        Error::Candidate(_) => "merge candidate error",
        Error::Commit(_) => "commit error",
        Error::NoteRequired => "note required",
        Error::Unchanged => "unchanged",
    }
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
        [] => placed(|place| entry::open(&place, None).emit()),
        // §26.13: for this run only, whatever the setting says.
        [opt] if opt == "--mouse" => placed(|place| entry::open(&place, Some(true)).emit()),
        [opt] if opt == "--no-mouse" => placed(|place| entry::open(&place, Some(false)).emit()),
        [command, args @ ..] if command == "maedeup" => maedeup(args),
        [opt] if opt == "--help" || opt == "-h" => {
            println!(
                "orch — agent orchestrator\n{}\n{MAEDEUP_USAGE}\nInternal manager dispatch is available to configured installations.",
                light::USAGE
            );
            ExitCode::SUCCESS
        }
        // DESIGN §22.4: these call orch-client only, before any engine or
        // screen code, and never touch the terminal mode.
        [cmd] if cmd == "stop" => light::stop().emit(),
        [cmd, args @ ..] if cmd == "stop" => control("stop", args),
        [cmd, args @ ..] if cmd == "pause" => control("pause", args),
        [cmd, args @ ..] if cmd == "resume" => control("resume", args),
        [cmd] if cmd == "status" => light::status(false).emit(),
        [cmd, opt] if cmd == "status" && opt == "--json" => light::status(true).emit(),
        [_, ..] if script::takes(&args) => script::run(&args).emit(),
        [cmd] if cmd == "doctor" => placed(|place| entry::doctor(&place).emit()),
        [cmd, args @ ..] if cmd == "login" => login(args),
        [cmd, verb, kind] if cmd == "cred" && verb == "add" => {
            placed(|place| cred::add(&place, &kind.to_string_lossy()).emit())
        }
        [cmd, args @ ..] if cmd == deadline::COMMAND => deadline::run(args),
        [cmd, args @ ..] if cmd == self_check::COMMAND => self_check::run(args),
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
        [cmd, action] if cmd == "__manager" && action == "--watch" => match watch() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{}", diagnostic(&error));
                ExitCode::FAILURE
            }
        },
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
        // The other forms of the commands above are mistakes, not sentences.
        [cmd, ..]
            if ["__manager", "status", "doctor", "cred"]
                .iter()
                .any(|known| cmd == known) =>
        {
            mistaken()
        }
        words => {
            let text: Option<Vec<String>> = words
                .iter()
                .map(|w| w.to_str().map(str::to_owned))
                .collect();
            match (text, place()) {
                (Some(text), Ok(place)) => entry::sentence(&place, &text).emit(),
                _ => mistaken(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Duration, Error, Step, Ticker, drive};
    use std::collections::VecDeque;

    // Each scripted tick: its result, whether it latches shutdown, and the
    // workers still running after it.
    struct Script {
        ticks: VecDeque<(Result<Step, Error>, bool, usize)>,
        stopping: bool,
        active: usize,
        steps: usize,
        waits: Vec<Duration>,
    }

    impl Script {
        fn new(ticks: Vec<(Result<Step, Error>, bool, usize)>) -> Self {
            Self {
                ticks: ticks.into(),
                stopping: false,
                active: 0,
                steps: 0,
                waits: Vec::new(),
            }
        }
    }

    impl Ticker for Script {
        fn step(&mut self) -> Result<Step, Error> {
            self.steps += 1;
            let (result, latch, active) = self.ticks.pop_front().expect("the loop ran too long");
            self.stopping |= latch;
            self.active = active;
            result
        }
        fn stopping(&self) -> bool {
            self.stopping
        }
        fn active(&self) -> usize {
            self.active
        }
        fn wait(&mut self, wait: Duration) {
            self.waits.push(wait);
        }
    }

    fn run(script: &mut Script) -> (Result<(), Error>, Vec<Duration>) {
        let result = drive(script);
        (result, std::mem::take(&mut script.waits))
    }

    #[test]
    fn a_recoverable_tick_error_keeps_the_manager_running() {
        let mut script = Script::new(vec![
            (Err(Error::Unchanged), false, 0),
            (Ok(Step::Idle), false, 1),
            (Err(Error::Unchanged), false, 1),
            (Ok(Step::Stopped), true, 0),
        ]);
        let (result, pauses) = run(&mut script);
        assert!(result.is_ok());
        assert_eq!(script.steps, 4);
        assert_eq!(pauses, [1000, 250, 250].map(Duration::from_millis).to_vec());
    }

    #[test]
    fn a_latching_error_drains_the_running_workers_then_ends_with_it() {
        let mut script = Script::new(vec![
            (Ok(Step::Progress), false, 2),
            (Err(Error::Invalid("first")), true, 2),
            (Ok(Step::Draining), false, 1),
            (Err(Error::Invalid("second")), false, 0),
        ]);
        let (result, _) = run(&mut script);
        assert!(matches!(result, Err(Error::Invalid("first"))));
        assert_eq!(script.steps, 4);
    }

    #[test]
    fn a_latching_error_with_no_workers_ends_at_once() {
        let mut script = Script::new(vec![(Err(Error::Invalid("store")), true, 0)]);
        let (result, pauses) = run(&mut script);
        assert!(matches!(result, Err(Error::Invalid("store"))));
        assert!(pauses.is_empty());
    }
}
