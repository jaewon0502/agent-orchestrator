//! What a person types at a terminal (DESIGN.md §22.3, §22.4, §23.1): `orch` gets the folder
//! ready, starts the manager and opens the screen, `orch "<sentence>"` hands one sentence to
//! the running manager, and `orch doctor` checks the machine. What they say comes from
//! `messages/{ko,en}.toml` through [`light`]. Nothing is made before the person agrees.

use std::fs::OpenOptions;
use std::io::{BufRead as _, IsTerminal as _, Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use orch::probe::{Machine, Probe};
use orch_adapter_agy::AgyAdapter;
use orch_adapter_claude::ClaudeAdapter;
use orch_adapter_codex::CodexAdapter;
use orch_client::{ClientError, SocketAccess, SocketClient, human_socket};
use orch_contract::{
    ActionStatus, EngineState, FolderInfo, FolderKind, GoalPhase, LeaseState, Level, LoginState,
    MessageRef, RunMode, Snapshot,
};
use orch_engine::manager::install::{self, Found, InstallError};
use orch_engine::manager::ports::Clock as _;
use orch_engine::manager::{pinned, runtime};
use orch_engine::peercheck;
use orch_engine::phase0::folder::{FolderGuard, inspect};
use orch_engine::state::StatePaths;
use orch_engine::uxview::doctor::DoctorInputs;
use orch_tui::i18n::{self, Part};
use orch_tui::link::{EngineLink, ExitChoice, ForegroundWatch, LinkAccess};
use orch_tui::maedeup::{operate, terminal};

use crate::light::{self, DEFAULT_LOCALE as L, Msg, Reply, line, say, why};

/// How long a manager may take to answer first: it may convert a database and look at the CLIs.
const START: Duration = Duration::from_secs(90);
/// How long the manager may take to answer an exit choice.
const LEAVE: Duration = Duration::from_secs(5);
/// How long the manager may take to show the lease a screen just took.
const SHOWN: Duration = Duration::from_secs(10);
/// How often a lost lease is looked for and asked for again.
const RETAKE: Duration = Duration::from_secs(1);
/// The file under the state root that names the repository the manager serves.
const SERVING: &str = "serving";
/// The file under the state root that names the CLIs the person left out of the control files.
const LEFT_OUT: &str = "left-out-clis";

/// The installation, this folder and where to look for programs.
pub(crate) struct Place {
    pub(crate) paths: StatePaths,
    /// The control folder.
    pub(crate) control: PathBuf,
    pub(crate) cwd: PathBuf,
    pub(crate) home: Option<PathBuf>,
}

fn at_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// One line the person typed after `prompt`; `None` when the input ended.
fn ask(prompt: &str) -> Option<String> {
    // Keys typed before the question was there do not answer it.
    // SAFETY: tcflush only takes a descriptor; on one that is no terminal it fails.
    unsafe { libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH) };
    let mut out = std::io::stdout();
    out.write_all(prompt.as_bytes()).ok()?;
    out.flush().ok()?;
    let mut text = String::new();
    let read = std::io::stdin().lock().read_line(&mut text).ok()?;
    (read > 0).then(|| text.trim().to_owned())
}

fn tell(msg: Msg, args: &[(&str, &str)]) {
    let _ = std::io::stdout().write_all(line(L, msg, args).as_bytes());
}

fn refuse(msg: Msg, args: &[(&str, &str)]) -> Reply {
    Reply::err(1, line(L, msg, args))
}

/// A path for the terminal: a control character in a name is not passed on.
fn shown(path: &Path) -> String {
    let text = path.display().to_string();
    text.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

fn request_id() -> Option<String> {
    let mut bytes = [0_u8; 16];
    let mut random = std::fs::File::open("/dev/urandom").ok()?;
    random.read_exact(&mut bytes).ok()?;
    Some(format!("{:032x}", u128::from_be_bytes(bytes)))
}

/// Whether a manager answers at the socket. An error when something is there that does not
/// answer as one: no second manager is started beside it.
fn answering(root: &Path) -> Result<bool, ClientError> {
    use orch_client::EngineClient as _;
    let socket = human_socket(root);
    if socket.symlink_metadata().is_err() {
        return Ok(false);
    }
    match SocketClient::new(socket).hello() {
        Ok(_) => Ok(true),
        Err(e) if e.is_busy() => Err(e),
        Err(ClientError::Offline(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// The manager's own note of the repository it serves, for [`Place::elsewhere`].
pub(crate) fn note_serving(paths: &StatePaths, repo: &str) {
    // Only what `orch` says in another folder depends on it.
    let _ = std::fs::write(paths.root.join(SERVING), repo);
}

fn failed(place: &Place, error: &InstallError) -> Reply {
    match error {
        InstallError::Root => refuse(Msg::OpenRoot, &[]),
        InstallError::FolderRefused => {
            refuse(Msg::OpenFolderRefused, &[("folder", &shown(&place.cwd))])
        }
        InstallError::NoCommit => refuse(Msg::OpenNoCommit, &[]),
        InstallError::NoCli => refuse(Msg::OpenNoCli, &[]),
        InstallError::Control => refuse(Msg::OpenControl, &[("config", &shown(&place.control))]),
        InstallError::Manager(e) => refuse(Msg::OpenFailed, &[("code", crate::diagnostic(e))]),
    }
}

const fn login(state: LoginState) -> &'static str {
    match state {
        LoginState::Ok => "ok",
        LoginState::Missing => "missing",
        LoginState::NotNeeded => "not_needed",
        _ => "unknown",
    }
}

fn clis(machine: &Machine, msg: Msg) -> Vec<String> {
    let row = |c: &orch_contract::CliDetect| {
        let version = c.version.as_deref().unwrap_or("?");
        let args = [
            ("harness", c.harness.as_str()),
            ("version", version),
            ("login", login(c.login)),
        ];
        say(L, msg, &args)
    };
    machine.clis.iter().map(row).collect()
}

/// Pin the CLI of one route. An installed copy that is there already is kept.
fn pin(probe: &Probe, harness: &str) -> bool {
    let found = probe.find(harness);
    macro_rules! with {
        ($adapter:expr) => {{
            let look = pinned::installed(&probe.paths, &$adapter, found.as_deref());
            look.pinned
                || found.is_some_and(|exe| pinned::pin(&probe.paths, &$adapter, &exe).is_ok())
        }};
    }
    match harness {
        "claude" => with!(ClaudeAdapter),
        "agy" => with!(AgyAdapter),
        "codex" => with!(CodexAdapter),
        _ => false,
    }
}

impl Place {
    fn config(&self) -> &Path {
        self.control.parent().unwrap_or(&self.control)
    }

    fn guard(&self) -> FolderGuard {
        let config = self.config().to_owned();
        FolderGuard::new(self.paths.root.clone(), config, self.home.clone())
    }

    fn probe(&self) -> Probe {
        Probe {
            paths: self.paths.clone(),
            search: std::env::var_os("PATH").unwrap_or_default(),
            home: self.home.clone(),
        }
    }

    fn known(&self) -> Option<String> {
        if !self.paths.db().exists() {
            return None;
        }
        install::registered(&self.paths, &self.cwd, &self.guard())
            .ok()
            .flatten()
    }

    /// The folder the running manager serves, when it is not this one.
    fn elsewhere(&self) -> Option<String> {
        let serving = std::fs::read_to_string(self.paths.root.join(SERVING)).ok()?;
        if self.known().as_deref() == Some(serving.as_str()) {
            return None;
        }
        let folder = install::folder_of(&self.paths, &serving).ok().flatten()?;
        Some(shown(&folder))
    }

    /// Get this folder ready and start its manager, asking with `ask` before anything is made.
    fn start(&self, ask: &mut dyn FnMut(&str) -> Option<String>) -> Result<(), Reply> {
        let install = |e: InstallError| failed(self, &e);
        let info: FolderInfo = inspect(&self.cwd.to_string_lossy(), &self.guard());
        if !matches!(
            info.kind,
            FolderKind::Git | FolderKind::Plain | FolderKind::Empty
        ) {
            return Err(install(InstallError::FolderRefused));
        }
        tell(Msg::OpenChecking, &[]);
        let probe = self.probe();
        let machine = probe.look();
        if !machine.git_ok {
            return Err(refuse(Msg::OpenNoGit, &[]));
        }
        let applied = install::offerings(&self.paths).unwrap_or_default();
        // The first control files name every CLI that is logged in; later ones are the person's.
        let found = if applied.is_empty() {
            probe.found(&machine)
        } else {
            Found::default()
        };
        if applied.is_empty() && found.harnesses().is_empty() {
            let any = machine.clis.iter().any(|c| c.adapter == "available");
            let msg = if any {
                Msg::OpenNoLogin
            } else {
                Msg::OpenNoCli
            };
            return Err(refuse(msg, &[]));
        }
        let cancelled = || Reply::out(1, line(L, Msg::OpenCancelled, &[]));
        if install::needs_upgrade(&self.paths).map_err(install)?
            && ask(&say(L, Msg::OpenUpgrade, &[])).as_deref() != Some("yes")
        {
            return Err(cancelled());
        }
        let folder = shown(&self.cwd);
        let question = if applied.is_empty() {
            let args = [
                ("found", clis(&machine, Msg::OpenFound).join("\n")),
                ("used", found.harnesses().join(", ")),
                ("state", shown(&self.paths.root)),
                ("config", shown(self.config())),
                ("folder", folder),
            ];
            Some(say(
                L,
                Msg::OpenNew,
                &args.each_ref().map(|(k, v)| (*k, v.as_str())),
            ))
        } else if self.known().is_none() {
            Some(say(L, Msg::OpenAdd, &[("folder", &folder)]))
        } else {
            None
        };
        if let Some(question) = question
            && ask(&question).is_none_or(|answer| !answer.is_empty())
        {
            return Err(cancelled());
        }
        // Only a person lifts a full stop, and Enter is the confirmation (§11.2, §26.6).
        let stopped = install::fully_stopped(&self.paths).map_err(install)?;
        if stopped && ask(&say(L, Msg::OpenStopped, &[])).is_none_or(|a| !a.is_empty()) {
            return Err(cancelled());
        }
        if !applied.is_empty() {
            self.offer(&probe, &machine, ask);
        }
        // This runs the folder's own Python, so only after the questions.
        let Some(python) = probe.python(&self.cwd) else {
            return Err(refuse(Msg::OpenNoPython, &[]));
        };

        let now = || runtime::WallClock.now();
        install::prepare(&self.paths, self.config()).map_err(install)?;
        // One start at a time: a second one finds the first one's manager answering.
        let _starting = self.starting()?;
        if matches!(answering(&self.paths.root), Ok(true)) {
            return Ok(());
        }
        if stopped {
            install::lift_full_stop(&self.paths, now()).map_err(install)?;
        }
        if applied.is_empty() {
            install::write_control(&self.control, &found).map_err(install)?;
            install::apply_first(&self.paths, &self.control, now()).map_err(install)?;
        }
        let offerings = install::offerings(&self.paths).map_err(install)?;
        let mut harnesses: Vec<&str> = offerings.iter().map(|o| o.harness.as_str()).collect();
        harnesses.sort_unstable();
        harnesses.dedup();
        let missing: Vec<&str> = harnesses
            .iter()
            .copied()
            .filter(|h| !pin(&probe, h))
            .collect();
        for harness in &missing {
            let reply = refuse(Msg::OpenNotPinned, &[("harness", harness)]);
            if missing.len() == harnesses.len() {
                return Err(reply);
            }
            // The router passes over a route whose CLI is not there.
            let _ = reply.emit();
        }
        let repo =
            install::register(&self.paths, &self.cwd, &self.guard(), now()).map_err(install)?;
        tell(Msg::OpenStarting, &[]);
        self.spawn(&repo, &python)
    }

    /// Offer each CLI a person logged in to since the control files were made, once. Taken, it
    /// becomes a change of those files, which the screen shows and asks about (§23.3).
    fn offer(&self, probe: &Probe, machine: &Machine, ask: &mut dyn FnMut(&str) -> Option<String>) {
        let left_out = self.paths.root.join(LEFT_OUT);
        let mut declined = std::fs::read_to_string(&left_out).unwrap_or_default();
        let new = |cli: &&orch_contract::CliDetect| {
            cli.adapter == "available"
                && cli.login == LoginState::Ok
                && install::names(&self.control, &cli.harness) == Some(false)
                && !declined.lines().any(|name| name == cli.harness)
        };
        let new: Vec<_> = machine.clis.iter().filter(new).cloned().collect();
        for cli in new {
            let harness = [("harness", cli.harness.as_str())];
            if ask(&say(L, Msg::OpenFoundMore, &harness)).as_deref() == Some("y") {
                let one = Machine {
                    clis: vec![cli.clone()],
                    ..machine.clone()
                };
                let added = install::add_to_control(&self.control, &probe.found(&one));
                let msg = match added {
                    Ok(names) if !names.is_empty() => Msg::OpenAdded,
                    _ => Msg::OpenNotAdded,
                };
                tell(msg, &harness);
            } else {
                declined.push_str(&cli.harness);
                declined.push('\n');
                // Not kept, it is asked about again.
                let _ = std::fs::write(&left_out, &declined);
            }
        }
    }

    /// Wait for the lock that a start holds until its manager answers.
    fn starting(&self) -> Result<std::fs::File, Reply> {
        let busy = || refuse(Msg::OpenRoot, &[]);
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.paths.root.join("start.lock"))
            .map_err(|_| busy())?;
        file.lock().map_err(|_| busy())?;
        Ok(file)
    }

    /// Start the manager in a session of its own (§22.3), so that neither `Ctrl+C` nor the end
    /// of this terminal reaches it, and wait until it answers.
    fn spawn(&self, repo: &str, python: &Path) -> Result<(), Reply> {
        let path = self.paths.root.join("manager.log");
        let not_started = || refuse(Msg::OpenNotStarted, &[("log", &shown(&path))]);
        let log = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|_| not_started())?;
        let mut command = Command::new(std::env::current_exe().map_err(|_| not_started())?);
        command
            .args(["__manager", "--resident-local", repo])
            .arg(python)
            .current_dir(&self.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log);
        // SAFETY: setsid is async-signal-safe and touches no memory of this process.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut manager = command.spawn().map_err(|_| not_started())?;
        let deadline = Instant::now() + START;
        while Instant::now() < deadline {
            if matches!(answering(&self.paths.root), Ok(true)) {
                return Ok(());
            }
            if !matches!(manager.try_wait(), Ok(None)) {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        if let (Ok(None), Ok(pid)) = (manager.try_wait(), libc::pid_t::try_from(manager.id())) {
            // SAFETY: the child is not reaped yet, so the id is still its own.
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
        Err(not_started())
    }
}

/// The foreground lease as this terminal took it.
struct Held {
    watch: ForegroundWatch,
    /// What to tell about goals that only the loss of a screen had stopped.
    news: Option<(Msg, String)>,
}

/// Take the foreground lease (§22.3). Goals that only the loss of a screen stopped go on
/// without a question (§26.6). `None` when this terminal may only read, or another screen
/// holds the lease.
fn hold(root: &Path) -> Option<Held> {
    let client = SocketClient::foreground(human_socket(root));
    let mut link = EngineLink::new(client).with_access(|c| match c.access() {
        Some(SocketAccess::Operate) => LinkAccess::Operate {
            leased: c.has_lease(),
        },
        Some(SocketAccess::StopOnly) => LinkAccess::StopOnly,
        _ => LinkAccess::ReadOnly,
    });
    link.connect().ok()?;
    if !link.client_mut().has_lease() {
        return None;
    }
    let interrupted = |s: &Snapshot| {
        let banner = s.recovery.clone();
        banner.filter(|b| b.cause == "lease_lost")
    };
    let mut news = None;
    if interrupted(link.snapshot()?).is_some() {
        // The first picture is from before the lease; a resume is taken once it shows.
        let deadline = Instant::now() + SHOWN;
        while link.snapshot()?.engine.lease != LeaseState::Held && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(100));
            link.poll().ok()?;
        }
        if let Some(banner) = interrupted(link.snapshot()?) {
            let resumed = request_id()
                .and_then(|id| link.resume_interrupted(id, &banner).ok())
                .is_some_and(|a| a.status == ActionStatus::Done);
            let msg = if resumed {
                Msg::OpenResumed
            } else {
                Msg::OpenStillPaused
            };
            news = Some((msg, banner.goal_ids.join(", ")));
        }
    }
    let watch = link.watch_foreground(SocketClient::renew_lease).ok()?;
    Some(Held { watch, news })
}

fn tell_news(news: Option<(Msg, String)>) {
    if let Some((msg, goals)) = news {
        tell(msg, &[("goals", &goals)]);
    }
}

/// The lease as `held` keeps it while its watch goes on; else it is taken again, and what the
/// old one had to tell is kept.
fn kept(root: &Path, held: Option<Held>) -> Option<Held> {
    if held.as_ref().is_some_and(|h| h.watch.latest().is_ok()) {
        return held;
    }
    // The end of the old stream lets the new one take over at once.
    let news = held.and_then(|h| h.news);
    let mut next = hold(root)?;
    next.news = next.news.or(news);
    Some(next)
}

/// Keeps the lease while the screen is open: after a sleep, a slow answer or a restart of the
/// manager it is taken again, and what its loss had stopped goes on.
struct Keeper {
    root: PathBuf,
    held: Arc<Mutex<Option<Held>>>,
    end: mpsc::Sender<()>,
    task: Option<JoinHandle<()>>,
}

impl Keeper {
    fn new(root: PathBuf, first: Option<Held>) -> Self {
        let held = Arc::new(Mutex::new(first));
        let shared = Arc::clone(&held);
        let (end, ended) = mpsc::channel();
        let task = thread::Builder::new().name("orch-lease".into());
        let at = root.clone();
        let task = task.spawn(move || {
            while ended.recv_timeout(RETAKE) == Err(mpsc::RecvTimeoutError::Timeout) {
                let mut held = shared.lock().unwrap_or_else(PoisonError::into_inner);
                let last = held.take();
                *held = kept(&at, last);
            }
        });
        Self {
            root,
            held,
            end,
            task: task.ok(),
        }
    }

    /// The lease once the screen closed, if this terminal can have it. One the screen lost
    /// since the last look, or did not get yet, is asked for once more: the person is still
    /// there to say how to leave (§26.7).
    fn end(self) -> Option<Held> {
        drop(self.end);
        if let Some(task) = self.task {
            let _ = task.join();
        }
        let last = self
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let news = last.as_ref().and_then(|h| h.news.clone());
        let held = kept(&self.root, last);
        // What the lost lease had still to tell is told even so.
        if held.is_none() {
            tell_news(news);
        }
        held
    }
}

/// What the screen's last picture leaves behind when it closes.
#[derive(Debug, PartialEq)]
enum Left {
    /// Nothing to ask about.
    Nothing,
    /// Goals that go on only with a choice.
    Goals(usize),
    /// Workers that a pause lets finish.
    Workers(i64),
}

/// A full stop leaves nothing, and a goal that is briefed only waits for its landing.
fn left(snapshot: &Snapshot) -> Left {
    let engine = &snapshot.engine;
    if snapshot.modes.run_mode != RunMode::Foreground
        || engine.stops.iter().any(|s| s.scope == "all")
    {
        return Left::Nothing;
    }
    // A stop for a changed repository has no reason: the contract has no word for it yet.
    let lets_finish = match engine.paused_reason.as_deref() {
        Some(reason) => reason == "human",
        None => engine.state == EngineState::Paused,
    };
    if lets_finish {
        return match snapshot.counters.running {
            0 => Left::Nothing,
            running => Left::Workers(running),
        };
    }
    let waits_or_ended = |phase| {
        matches!(
            phase,
            GoalPhase::Briefing
                | GoalPhase::Landed
                | GoalPhase::Done
                | GoalPhase::SeedOnly
                | GoalPhase::Cancelled
        )
    };
    let goals = snapshot.goals.iter();
    match goals.filter(|g| !waits_or_ended(g.phase)).count() {
        0 => Left::Nothing,
        count => Left::Goals(count),
    }
}

/// The exit choice of §26.7. Without one the lease runs out and the manager pauses.
fn leave(watch: &ForegroundWatch, paths: &StatePaths) {
    // A stop pressed just before may not be in the last picture yet.
    if matches!(install::fully_stopped(paths), Ok(true)) {
        return;
    }
    let choose = |msg, count: String| {
        let answer = ask(&say(L, msg, &[("count", &count)]));
        answer.unwrap_or_default().to_ascii_lowercase()
    };
    let choice = match watch.latest().map_or(Left::Nothing, |s| left(&s)) {
        Left::Nothing => return,
        Left::Goals(count) => choose(Msg::LeaveAsk, count.to_string()),
        Left::Workers(count) => {
            if choose(Msg::LeaveAskPaused, count.to_string()) == "s" {
                let _ = light::stop().emit();
            } else {
                tell(Msg::LeaveStillPaused, &[]);
            }
            return;
        }
    };
    match choice.as_str() {
        "b" => {}
        "s" => {
            let _ = light::stop().emit();
            return;
        }
        _ => return tell(Msg::LeavePaused, &[]),
    }
    let done = request_id()
        .and_then(|id| watch.exit_choice(id, ExitChoice::Background).ok())
        .and_then(|reply| reply.recv_timeout(LEAVE).ok())
        .is_some_and(|a| a.is_ok_and(|a| a.status == ActionStatus::Done));
    tell(
        if done {
            Msg::LeaveBackground
        } else {
            Msg::LeaveUnclear
        },
        &[],
    );
}

/// `orch`: the screen, or the status without a terminal (§22.4).
pub(crate) fn open(place: Place) -> ExitCode {
    if !at_terminal() {
        return light::status(false).emit();
    }
    match answering(&place.paths.root) {
        Ok(true) => {
            if let Some(folder) = place.elsewhere() {
                return refuse(Msg::OpenElsewhere, &[("folder", &folder)]).emit();
            }
        }
        Ok(false) => {
            // The peer check would keep such a caller from everything but reading (§2.1).
            let agent = peercheck::process_table().map(|table| {
                let own = i64::from(std::process::id());
                peercheck::agent_cli_above(own, &table, peercheck::own_home().as_deref())
            });
            if !matches!(agent, Ok(None)) {
                return refuse(Msg::OpenAgentCli, &[]).emit();
            }
            if let Err(reply) = place.start(&mut ask) {
                return reply.emit();
            }
            // Another terminal can have started one for its folder meanwhile.
            if let Some(folder) = place.elsewhere() {
                return refuse(Msg::OpenElsewhere, &[("folder", &folder)]).emit();
            }
        }
        Err(error) => {
            return refuse(Msg::OpenUnanswered, &[("why", &say(L, why(&error), &[]))]).emit();
        }
    }
    let mut first = hold(&place.paths.root);
    tell_news(first.as_mut().and_then(|h| h.news.take()));
    let had = first.is_some();
    let keeper = Keeper::new(place.paths.root.clone(), first);
    let socket = human_socket(&place.paths.root);
    // The screen works beside the lease held here, so only this terminal asks how to leave.
    let opened = operate::open(
        place.paths.root.clone(),
        socket,
        terminal::Options::default(),
    );
    match keeper.end() {
        Some(held) => {
            tell_news(held.news);
            leave(&held.watch, &place.paths);
        }
        None if had && matches!(answering(&place.paths.root), Ok(true)) => {
            tell(Msg::LeaveUnknown, &[]);
        }
        None => {}
    }
    match opened {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => refuse(Msg::OpenScreen, &[]).emit(),
    }
}

/// `orch "<sentence>"` (§22.4), as typed in the screen's input. One bare ASCII word is a
/// mistyped command, never a goal.
pub(crate) fn sentence(place: &Place, words: &[String]) -> Reply {
    let text = words.join(" ");
    let text = text.trim();
    let bare = !text.contains(char::is_whitespace) && text.is_ascii();
    if bare || text.starts_with('-') {
        let word: String = text.chars().filter(|c| !c.is_control()).take(40).collect();
        return Reply::err(2, line(L, Msg::SayUnknown, &[("word", &word)]));
    }
    if !at_terminal() {
        return refuse(Msg::SayNoTerminal, &[]);
    }
    if let Ok(true) = answering(&place.paths.root)
        && let Some(folder) = place.elsewhere()
    {
        return refuse(Msg::OpenElsewhere, &[("folder", &folder)]);
    }
    let Some(repo) = place.known() else {
        return refuse(Msg::SayNotReady, &[]);
    };
    // The questions for a folder without a repository need the screen (§27.5).
    if inspect(&place.cwd.to_string_lossy(), &place.guard()).kind != FolderKind::Git {
        return refuse(Msg::SayNeedsGit, &[]);
    }
    match orch_client::submit_goal(&place.paths.root, &repo, text) {
        Ok(goal) => Reply::out(0, line(L, Msg::SayTaken, &[("goal", &goal)])),
        Err(ClientError::Offline(_)) if matches!(answering(&place.paths.root), Ok(false)) => {
            refuse(Msg::SayNoManager, &[])
        }
        Err(error) => refuse(Msg::SayFailed, &[("why", &say(L, why(&error), &[]))]),
    }
}

/// A report line in the words of the screens.
fn worded(message: &MessageRef) -> String {
    let parts = i18n::message(L, message).unwrap_or_default();
    parts
        .iter()
        .map(|part| match part {
            Part::Literal(text) => (*text).to_owned(),
            Part::Value(value) => i18n::format_value(value).into_owned(),
            Part::Text(text) => text.text.clone(),
        })
        .collect::<String>()
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

/// What [`install::doctor`] is given: the limits, skills and rules come from the store.
pub(crate) fn inputs(machine: &Machine, at: f64) -> DoctorInputs {
    DoctorInputs {
        at,
        clis: machine.clis.clone(),
        docker: machine.docker.clone(),
        git_ok: machine.git_ok,
        loose_secret_accounts: Vec::new(),
        limits: Vec::new(),
        skills: Vec::new(),
        idle_rules: Vec::new(),
    }
}

/// `orch doctor` (§22.4): exit code 0 without a finding of the highest level, else 1.
pub(crate) fn doctor(place: &Place) -> Reply {
    let machine = place.probe().look();
    let now = runtime::WallClock.now();
    let found = inputs(&machine, now);
    let report = match install::doctor(&place.paths, found, place.home.as_deref(), now) {
        Ok(report) => report,
        Err(InstallError::Manager(e)) => {
            return refuse(Msg::DoctorUnread, &[("code", crate::diagnostic(&e))]);
        }
        Err(_) => return refuse(Msg::DoctorUnread, &[("code", "installation")]),
    };
    let mut out = clis(&machine, Msg::DoctorCli);
    for finding in &report.findings {
        let level = match finding.level {
            Level::High => "high",
            Level::Warn => "warn",
            _ => "info",
        };
        let text = worded(&finding.message);
        out.push(say(
            L,
            Msg::DoctorFinding,
            &[("level", level), ("text", &text)],
        ));
        if let Some(fix) = &finding.fix {
            out.push(say(L, Msg::DoctorFix, &[("text", &worded(fix))]));
        }
    }
    if report.findings.is_empty() {
        out.push(say(L, Msg::DoctorClear, &[]));
    }
    let high = report.findings.iter().any(|f| f.level == Level::High);
    Reply::out(u8::from(high), out.join("\n") + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture() -> Snapshot {
        let text = include_str!("../../orch-mock/scenarios/exit_foreground_busy.json");
        let scenario: serde_json::Value = serde_json::from_str(text).unwrap();
        serde_json::from_value(scenario["snapshot"].clone()).unwrap()
    }

    #[test]
    fn leaving_asks_only_about_what_goes_on() {
        assert_eq!(left(&picture()), Left::Goals(1));

        let mut s = picture();
        s.engine.paused_reason = Some("lease_lost".into());
        assert_eq!(left(&s), Left::Goals(1));

        let mut s = picture();
        s.modes.run_mode = RunMode::Unattended;
        assert_eq!(left(&s), Left::Nothing);

        let mut s = picture();
        s.goals[0].phase = GoalPhase::Briefing;
        assert_eq!(left(&s), Left::Nothing);

        let mut s = picture();
        s.engine.stops.push(orch_contract::StopState {
            scope: "all".into(),
            targets: Vec::new(),
            since: 0.0,
        });
        assert_eq!(left(&s), Left::Nothing);
    }

    /// The person's no is kept, and a CLI the files name is not asked about.
    #[test]
    fn a_cli_found_later_is_asked_about_once() {
        let id = std::process::id();
        let base = Path::new("/tmp").join(format!("orch-offer-{id}"));
        let place = Place {
            paths: StatePaths::new(base.join("state")),
            control: base.join("config/control"),
            cwd: base.clone(),
            home: None,
        };
        install::prepare(&place.paths, place.config()).unwrap();
        let found = Found {
            claude: true,
            ..Found::default()
        };
        install::write_control(&place.control, &found).unwrap();
        let routes = || std::fs::read_to_string(place.control.join("routes.toml")).unwrap();
        let before = routes();

        let probe = place.probe();
        let row = |harness: &str| orch_contract::CliDetect {
            adapter: "available".into(),
            login: LoginState::Ok,
            ..probe.cli(harness)
        };
        let machine = Machine {
            clis: vec![row("claude"), row("codex")],
            docker: orch_contract::DockerDetect {
                installed: false,
                running: false,
                version: None,
                memory_gib: None,
            },
            git_ok: true,
        };
        let mut asked = Vec::new();
        for _ in 0..2 {
            place.offer(&probe, &machine, &mut |question| {
                asked.push(question.to_owned());
                Some(String::new())
            });
        }
        let after = routes();
        std::fs::remove_dir_all(&base).unwrap();
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert!(asked[0].contains("codex"), "{asked:?}");
        assert_eq!(after, before);
    }

    #[test]
    fn a_persons_own_pause_still_tells_of_the_workers_that_finish() {
        let mut s = picture();
        s.engine.paused_reason = Some("human".into());
        assert_eq!(left(&s), Left::Workers(2));
        // So does a stop that the engine names no reason for.
        s.engine.paused_reason = None;
        s.engine.state = EngineState::Paused;
        assert_eq!(left(&s), Left::Workers(2));
        s.counters.running = 0;
        assert_eq!(left(&s), Left::Nothing);
    }
}
