//! What a person types at a terminal (DESIGN.md §22.3, §22.4, §23.1): `orch` gets the folder
//! ready, starts the manager and opens the screen, `orch "<sentence>"` hands one sentence to
//! the running manager, and `orch doctor` checks the machine. What they say comes from
//! `messages/{ko,en}.toml` through [`light`]. Nothing is made before the person agrees.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead as _, IsTerminal as _, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use orch::probe::{Machine, Probe};
use orch_adapter_agy::AgyAdapter;
use orch_adapter_claude::ClaudeAdapter;
use orch_adapter_codex::CodexAdapter;
use orch_client::intent::{self, Intent};
use orch_client::{ClientError, GoalError, SocketAccess, SocketClient, human_socket};
use orch_contract::{
    ActionParams, ActionStatus, CliDetect, DetectReport, FolderInfo, FolderKind, LeaseState, Level,
    LoginState, MessageRef, RunMode, Snapshot,
};
use orch_engine::manager::install::{self, Found, InstallError};
use orch_engine::manager::pinned::{self, NoPin};
use orch_engine::manager::ports::Clock as _;
use orch_engine::manager::runtime;
use orch_engine::manager::turn::google_seats;
use orch_engine::peercheck;
use orch_engine::phase0::folder::{FolderGuard, inspect};
use orch_engine::state::StatePaths;
use orch_engine::uxview::doctor::DoctorInputs;
use orch_tui::i18n::{self, Part};
use orch_tui::link::{EngineLink, ExitChoice, ForegroundWatch, Left, LinkAccess, LinkError, left};
use orch_tui::maedeup::first::{self, Places};
use orch_tui::maedeup::{Preferences, operate, terminal};

use crate::light::{self, Msg, Reply, line, locale, say, why};
use crate::script::clock;

/// How long a manager may take to answer first: it may convert a database and look at the CLIs.
const START: Duration = Duration::from_secs(90);
/// How long the manager may take to show the lease a screen just took.
const SHOWN: Duration = Duration::from_secs(10);
/// How often a lost lease is looked for and asked for again.
const RETAKE: Duration = Duration::from_secs(1);
/// The file under the state root that names the repository the manager serves.
const SERVING: &str = "serving";
/// The file under the state root that names the CLIs the person left out of the control files.
const LEFT_OUT: &str = "left-out-clis";
/// The file under the state root that the managers started at a terminal write their errors to.
const LOG: &str = "manager.log";
/// How long that file may be when a manager starts, and how much of its end a longer one keeps.
const LOG_FULL: u64 = 1 << 20;
const LOG_KEPT: i64 = 1 << 19;

/// The installation, this folder and where to look for programs.
pub(crate) struct Place {
    pub(crate) paths: StatePaths,
    /// The control folder.
    pub(crate) control: PathBuf,
    pub(crate) cwd: PathBuf,
    pub(crate) home: Option<PathBuf>,
}

pub(crate) fn at_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Whether the person at the terminal answers `question` with Enter alone; else what to say.
pub(crate) fn agreed(question: &str) -> Result<(), Reply> {
    if !at_terminal() {
        return Err(refuse(Msg::SayNoTerminal, &[]));
    }
    match ask(question).as_deref() {
        Some("") => Ok(()),
        _ => Err(refuse(Msg::OpenCancelled, &[])),
    }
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

pub(crate) fn tell(msg: Msg, args: &[(&str, &str)]) {
    let _ = std::io::stdout().write_all(line(locale(), msg, args).as_bytes());
}

pub(crate) fn refuse(msg: Msg, args: &[(&str, &str)]) -> Reply {
    Reply::err(1, line(locale(), msg, args))
}

/// A path for the terminal: a character that it would act on or hide is not passed on.
fn shown(path: &Path) -> String {
    light::legible(&path.display().to_string())
}

pub(crate) fn request_id() -> Option<String> {
    let mut bytes = [0_u8; 16];
    let mut random = std::fs::File::open("/dev/urandom").ok()?;
    random.read_exact(&mut bytes).ok()?;
    Some(format!("{:032x}", u128::from_be_bytes(bytes)))
}

/// The log at `path` for one more manager, after what the earlier ones wrote, with a line that says
/// when this one starts.
fn log(path: &Path) -> io::Result<File> {
    let mut log = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    if log.metadata()?.len() > LOG_FULL {
        let mut end = Vec::new();
        log.seek(SeekFrom::End(-LOG_KEPT))?;
        log.read_to_end(&mut end)?;
        // From the first whole line on.
        let from = end.iter().position(|b| *b == b'\n').map_or(0, |at| at + 1);
        log.set_len(0)?;
        log.write_all(&end[from..])?;
    }
    let at = clock(runtime::WallClock.now());
    let version = env!("CARGO_PKG_VERSION");
    writeln!(log, "{at} a manager starts, orch {version}")?;
    Ok(log)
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

/// The manager's own note of the repository it serves, for [`Place::served_here`].
pub(crate) fn note_serving(paths: &StatePaths, repo: &str) {
    // Only what `orch` says in another folder depends on it.
    let _ = std::fs::write(paths.root.join(SERVING), repo);
}

fn cancelled() -> Reply {
    Reply::out(1, line(locale(), Msg::OpenCancelled, &[]))
}

/// Run `command` on this terminal and wait for it. `Ctrl+C` ends the command only: it is how a
/// person leaves agy.
fn at_the_keyboard(command: &mut Command) -> std::io::Result<std::process::ExitStatus> {
    extern "C" fn nothing(_: libc::c_int) {}
    // `signal` would put a handler back without its flags, and the screen's needs `SA_SIGINFO`.
    // SAFETY: zeros are a valid `sigaction`: no flag, no blocked signal, the default handler.
    let (mut quiet, mut before): (libc::sigaction, libc::sigaction) =
        unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
    quiet.sa_sigaction = nothing as extern "C" fn(libc::c_int) as libc::sighandler_t;
    quiet.sa_flags = libc::SA_RESTART;
    // SAFETY: the handler does nothing, and a program started meanwhile gets the default back.
    let set = unsafe { libc::sigaction(libc::SIGINT, &raw const quiet, &raw mut before) } == 0;
    let status = command.status();
    if set {
        // SAFETY: `before` is what was there.
        unsafe { libc::sigaction(libc::SIGINT, &raw const before, std::ptr::null_mut()) };
    }
    status
}

/// Whether an agent CLI runs this terminal, or that cannot be told. The peer check would keep
/// such a caller from everything but reading (§2.1).
pub(crate) fn under_agent() -> bool {
    let agent = peercheck::process_table().map(|table| {
        let own = i64::from(std::process::id());
        peercheck::agent_cli_above(own, &table, peercheck::own_home().as_deref())
    });
    !matches!(agent, Ok(None))
}

fn failed(place: &Place, error: &InstallError) -> Reply {
    match error {
        InstallError::Root => refuse(Msg::OpenRoot, &[]),
        InstallError::FolderRefused => {
            refuse(Msg::OpenFolderRefused, &[("folder", &shown(&place.cwd))])
        }
        InstallError::NoCommit => refuse(Msg::OpenNoCommit, &[]),
        InstallError::NoBranch => refuse(Msg::OpenNoBranch, &[]),
        InstallError::NoCli => refuse(Msg::OpenNoCli, &[]),
        InstallError::LoginBusy => refuse(Msg::LoginBusy, &[]),
        InstallError::Control => refuse(Msg::OpenControl, &[("config", &shown(&place.control))]),
        InstallError::Manager(e) => refuse(Msg::OpenFailed, &[("code", crate::diagnostic(e))]),
    }
}

fn login(state: LoginState) -> String {
    let word = match state {
        LoginState::Ok => Msg::LoginOk,
        LoginState::Missing => Msg::LoginMissing,
        LoginState::NotNeeded => Msg::LoginNotNeeded,
        _ => Msg::LoginUnknown,
    };
    say(locale(), word, &[])
}

fn cli_row(cli: &CliDetect, msg: Msg) -> String {
    let args = [
        ("harness", cli.harness.as_str()),
        ("version", cli.version.as_deref().unwrap_or("?")),
        ("login", &login(cli.login)),
    ];
    say(locale(), msg, &args)
}

fn clis(machine: &Machine, msg: Msg) -> Vec<String> {
    machine.clis.iter().map(|c| cli_row(c, msg)).collect()
}

/// Pin the CLI of one route; else why there is no copy. An installed copy that is there already
/// is kept.
fn pin(probe: &Probe, harness: &str) -> Result<(), String> {
    let found = probe.find(harness);
    macro_rules! with {
        ($adapter:expr) => {{
            if pinned::installed(&probe.paths, &$adapter, found.as_deref()).pinned {
                return Ok(());
            }
            found.map(|exe| pinned::pin(&probe.paths, &$adapter, &exe))
        }};
    }
    let made = match harness {
        "claude" => with!(ClaudeAdapter),
        "agy" => with!(AgyAdapter),
        "codex" => with!(CodexAdapter),
        _ => None,
    };
    match made {
        Some(Ok(_)) => Ok(()),
        None => Err(say(locale(), Msg::PinNotFound, &[])),
        Some(Err(NoPin::Unusable)) => Err(say(locale(), Msg::PinUnusable, &[])),
        Some(Err(NoPin::Untested(version))) => {
            Err(say(locale(), Msg::PinUntested, &[("version", &version)]))
        }
        Some(Err(NoPin::Io)) => Err(say(locale(), Msg::PinIo, &[])),
    }
}

fn not_pinned(harness: &str, why: &str) -> Reply {
    refuse(Msg::OpenNotPinned, &[("harness", harness), ("why", why)])
}

/// Whether the screen can read its display settings. It refuses some, such as those behind a
/// linked `~/.config`, and does not open then; without them it opens and saves none.
fn display_settings_ok(home: &Path) -> bool {
    let missing = |e: std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let mut path = home.to_owned();
    for folder in [".config", "agent-orchestrator"] {
        path.push(folder);
        match path.symlink_metadata() {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return false,
            Err(e) => return missing(e),
        }
    }
    path.push("maedeup.json");
    match path.symlink_metadata() {
        Ok(meta) => {
            meta.is_file()
                && meta.len() <= 16 * 1024
                && std::fs::read_to_string(&path).is_ok_and(|t| Preferences::from_json(&t).is_ok())
        }
        Err(e) => missing(e),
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

    /// Refuse while the running manager serves another folder.
    fn served_here(&self) -> Result<(), Reply> {
        let Ok(serving) = std::fs::read_to_string(self.paths.root.join(SERVING)) else {
            return Ok(());
        };
        if self.known().as_deref() == Some(serving.as_str()) {
            return Ok(());
        }
        let Ok(Some(folder)) = install::folder_of(&self.paths, &serving) else {
            return Ok(());
        };
        // A folder that cannot be read, as without a usable git, may be the one it serves.
        self.folder()?;
        Err(refuse(Msg::OpenElsewhere, &[("folder", &shown(&folder))]))
    }

    /// Whether the control folder has routes: the person's own, which only they confirm.
    fn has_routes(&self) -> bool {
        self.control.join("routes.toml").symlink_metadata().is_ok()
    }

    /// Whether a full stop holds the work and ended the manager with it.
    fn stopped(&self) -> bool {
        matches!(install::fully_stopped(&self.paths), Ok(true))
            && matches!(answering(&self.paths.root), Ok(false))
    }

    /// Whether Screen 0 takes this folder (§25.1).
    fn folder(&self) -> Result<FolderInfo, Reply> {
        let info = inspect(&self.cwd.to_string_lossy(), &self.guard());
        match info.kind {
            // Said before the person is asked anything and before a folder is made.
            FolderKind::Git if self.known().is_none() => {
                install::startable(&self.cwd, &self.guard()).map_err(|e| failed(self, &e))?;
                Ok(info)
            }
            FolderKind::Git | FolderKind::Plain | FolderKind::Empty => Ok(info),
            // Without a usable git every Git folder looks broken.
            _ if !self.probe().git_ok() => Err(refuse(Msg::OpenNoGit, &[])),
            _ => Err(failed(self, &InstallError::FolderRefused)),
        }
    }

    /// The folder a yes given here is for: the repository's top in a folder inside one.
    fn meant(&self) -> Result<PathBuf, Reply> {
        install::meant(&self.paths, &self.cwd, &self.guard()).map_err(|e| failed(self, &e))
    }

    /// Whether a question can name the folders that a start makes and registers, `folder` among
    /// them: a yes to a name that is shown as another one is a yes to nothing.
    fn named(&self, folder: &Path) -> Result<(), Reply> {
        let whole = |path: &Path| path.to_str().is_some_and(light::shows);
        let mut paths = [folder, &self.cwd, &self.paths.root, self.config()].into_iter();
        match paths.find(|path| !whole(path)) {
            Some(path) => Err(refuse(Msg::OpenUnnamed, &[("folder", &shown(path))])),
            None => Ok(()),
        }
    }

    /// Whether no route was applied and none waits to be, in an installation that is neither
    /// stopped nor of an earlier program.
    fn without_routes(&self) -> bool {
        install::offerings(&self.paths)
            .unwrap_or_default()
            .is_empty()
            && !self.has_routes()
            && matches!(install::needs_upgrade(&self.paths), Ok(false))
            && matches!(install::fully_stopped(&self.paths), Ok(false))
    }

    /// The first-run page (§23.1). `None` where it cannot do the work: no route is missing,
    /// control files are there already, the screen cannot be drawn, or a question about an
    /// earlier installation comes first.
    fn first_run(&self) -> Option<Result<(), Reply>> {
        if !self.without_routes() || !first::fits() {
            return None;
        }
        let asked = || {
            let folder = self.folder()?;
            let meant = self.meant()?;
            self.named(&meant)?;
            Ok((folder, meant))
        };
        let (folder, meant) = match asked() {
            Ok(folders) => folders,
            Err(reply) => return Some(Err(reply)),
        };
        let places = Places {
            state: shown(&self.paths.root),
            config: shown(self.config()),
            folder: shown(&meant),
        };
        let setup = FirstRun {
            place: self,
            probe: self.probe(),
            folder,
            meant,
            logged_in: Cell::new(false),
        };
        Some(match first::open(&setup, locale(), places) {
            Ok(Some(started)) => started.map(|notes| {
                for note in notes {
                    let _ = note.emit();
                }
            }),
            Ok(None) if setup.logged_in.get() => {
                let state = shown(&self.paths.root);
                Err(Reply::out(
                    1,
                    line(locale(), Msg::OpenLeftLogin, &[("state", &state)]),
                ))
            }
            Ok(None) => Err(cancelled()),
            Err(error) => Err(refuse(Msg::OpenScreen, &[("why", &error.to_string())])),
        })
    }

    /// Get this folder ready and start its manager, asking with `ask` before anything is made.
    fn start(&self, ask: &mut dyn FnMut(&str) -> Option<String>) -> Result<(), Reply> {
        let install = |e: InstallError| failed(self, &e);
        self.folder()?;
        let running = matches!(answering(&self.paths.root), Ok(true));
        tell(Msg::OpenChecking, &[]);
        let probe = self.probe();
        let machine = probe.look();
        if !machine.git_ok {
            return Err(refuse(Msg::OpenNoGit, &[]));
        }
        let applied = install::offerings(&self.paths).unwrap_or_default();
        // The first control files name every CLI that is logged in and that the person did not
        // leave out before; later ones are the person's. Those that wait to be applied are the home's
        // to show.
        let first = applied.is_empty() && !self.has_routes();
        let mut logged_in = Vec::new();
        let mut found = first.then(|| {
            let all = probe.found(&machine.clis);
            logged_in = all.harnesses();
            all.without(&self.still_left_out(ask))
        });
        if found.as_ref().is_some_and(|f| f.harnesses().is_empty()) {
            // The home of a manager that runs opens without a CLI too.
            if !running && !machine.clis.iter().any(|c| c.adapter == "available") {
                return Err(refuse(Msg::OpenNoCli, &[]));
            }
            if !self.paths.db().exists() {
                let all = logged_in.join(", ");
                return Err(match all.as_str() {
                    "" => refuse(Msg::OpenNoLogin, &[]),
                    all => refuse(Msg::OpenAllLeftOut, &[("harnesses", all)]),
                });
            }
            // An installation opens without a login too, and its home says so (§23.1).
            found = None;
        }
        if install::needs_upgrade(&self.paths).map_err(install)?
            && ask(&say(locale(), Msg::OpenUpgrade, &[])).as_deref() != Some("yes")
        {
            return Err(cancelled());
        }
        let meant = self.meant()?;
        let folder = shown(&meant);
        let question = if let Some(found) = &found {
            let args = [
                ("found", clis(&machine, Msg::OpenFound).join("\n")),
                ("used", found.harnesses().join(", ")),
                ("state", shown(&self.paths.root)),
                ("config", shown(self.config())),
                ("folder", folder),
            ];
            Some(say(
                locale(),
                Msg::OpenNew,
                &args.each_ref().map(|(k, v)| (*k, v.as_str())),
            ))
        } else if self.known().is_none() {
            let state = shown(&self.paths.root);
            let args = [("folder", folder.as_str()), ("state", &state)];
            Some(say(locale(), Msg::OpenAdd, &args))
        } else {
            None
        };
        if let Some(question) = question {
            self.named(&meant)?;
            if ask(&question).is_none_or(|answer| !answer.is_empty()) {
                return Err(cancelled());
            }
        }
        // Only a person lifts a full stop, and Enter is the confirmation (§11.2, §26.6).
        let stopped = install::fully_stopped(&self.paths).map_err(install)?;
        if stopped && ask(&say(locale(), Msg::OpenStopped, &[])).is_none_or(|a| !a.is_empty()) {
            return Err(cancelled());
        }
        if found.is_none() {
            self.offer(&probe, &machine.clis, ask);
        }
        if !running {
            tell(Msg::OpenStarting, &[]);
        }
        for note in self.make(&probe, &meant, found.as_ref(), stopped)? {
            let _ = note.emit();
        }
        Ok(())
    }

    /// What the person agreed to: the folders, `meant` as the one to register, the first control
    /// files for `first` when nothing was applied before, the pinned CLIs and the manager. Gives
    /// what is worth telling though the manager started.
    fn make(
        &self,
        probe: &Probe,
        meant: &Path,
        first: Option<&Found>,
        stopped: bool,
    ) -> Result<Vec<Reply>, Reply> {
        let install = |e: InstallError| failed(self, &e);
        // A `git init` above this folder since the question makes it part of another one.
        let changed = |now: &Path| refuse(Msg::OpenChanged, &[("folder", &shown(now))]);
        let now = self.meant()?;
        if now != meant {
            return Err(changed(&now));
        }
        let first = first.filter(|found| !found.harnesses().is_empty());
        // A manager that runs without a route shows new control files as a change to confirm.
        if matches!(answering(&self.paths.root), Ok(true)) {
            if let Some(found) = first {
                install::write_control(&self.control, found).map_err(install)?;
                return Ok(self.pins(probe, &found.harnesses()).0);
            }
            return Ok(Vec::new());
        }
        // This runs the folder's own Python, so only once the person agreed.
        let Some(python) = probe.python(&self.cwd) else {
            return Err(refuse(Msg::OpenNoPython, &[]));
        };
        let now = || runtime::WallClock.now();
        install::prepare(&self.paths, self.config()).map_err(install)?;
        // One start at a time: a second one finds the first one's manager answering.
        let _starting = self.starting()?;
        if matches!(answering(&self.paths.root), Ok(true)) {
            return Ok(Vec::new());
        }
        // The manager would end at once, with the reason only in its log.
        if let Some(folder) =
            install::unfinished_elsewhere(&self.paths, self.known().as_deref()).map_err(install)?
        {
            let folder = shown(&folder);
            return Err(refuse(Msg::OpenUnfinished, &[("folder", &folder)]));
        }
        if stopped {
            install::lift_full_stop(&self.paths, now()).map_err(install)?;
        }
        // Only what the person just agreed to applies without the home's question.
        if let Some(found) = first
            && install::write_control(&self.control, found).map_err(install)?
        {
            install::apply_first(&self.paths, &self.control, now()).map_err(install)?;
        }
        let offerings = install::offerings(&self.paths).map_err(install)?;
        let used = |harness: &&str| {
            if offerings.is_empty() {
                install::names(&self.control, harness) == Some(true)
            } else {
                offerings.iter().any(|o| o.harness == *harness)
            }
        };
        let harnesses: Vec<_> = ["agy", "claude", "codex"]
            .into_iter()
            .filter(used)
            .collect();
        let (mut notes, pinned) = self.pins(probe, &harnesses);
        if pinned == 0
            && !offerings.is_empty()
            && let Some(note) = notes.pop()
        {
            return Err(note);
        }
        // The Python and the copies above took their time, in which the folder can change too.
        let repo = install::register_shown(&self.paths, &self.cwd, meant, &self.guard(), now())
            .map_err(install)?
            .map_err(|now| changed(&now))?;
        self.spawn(&repo, &python)?;
        Ok(notes)
    }

    /// Pin each CLI of `harnesses`: how many are, and what to say of the others. The router
    /// passes over a route whose CLI is not there.
    fn pins(&self, probe: &Probe, harnesses: &[&str]) -> (Vec<Reply>, usize) {
        let missing: Vec<_> = harnesses
            .iter()
            .filter_map(|h| Some(not_pinned(h, &pin(probe, h).err()?)))
            .collect();
        let pinned = harnesses.len() - missing.len();
        (missing, pinned)
    }

    /// Start the CLI's own login (§6.3, §23.1): Claude Code's for the person, the others' in
    /// the managed folder `number`, made when it is missing. The person types, and nothing that
    /// is typed or stored there is read.
    pub(crate) fn login(&self, harness: &str, number: u8) -> Result<(), Reply> {
        let probe = self.probe();
        let not_ready = |why: Msg| not_pinned(harness, &say(locale(), why, &[]));
        let mut command;
        let mut held = None;
        if harness == "claude" {
            command = Command::new(
                probe
                    .find(harness)
                    .ok_or_else(|| not_ready(Msg::PinNotFound))?,
            );
            command.args(["auth", "login"]);
        } else {
            let install = |e: InstallError| failed(self, &e);
            install::prepare(&self.paths, self.config()).map_err(install)?;
            // The turns run this copy, so it is the one that logs in.
            pin(&probe, harness).map_err(|why| not_pinned(harness, &why))?;
            let home = install::login_home(&self.paths, harness, number).map_err(install)?;
            let exe = match harness {
                "agy" => pinned::resolve(&self.paths, &AgyAdapter),
                _ => pinned::resolve(&self.paths, &CodexAdapter),
            };
            command = Command::new(exe.map_err(|_| not_ready(Msg::PinUnusable))?);
            command.current_dir(&home.path);
            if harness == "agy" {
                // Its login belongs to a HOME, and it asks for one when it starts.
                let keep = |name: &str| std::env::var_os(name).unwrap_or_default();
                command
                    .env_clear()
                    .env("PATH", keep("PATH"))
                    .env("TERM", keep("TERM"))
                    .env("LANG", "en_US.UTF-8")
                    .env("HOME", &home.path)
                    .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
            } else {
                let config = home.path.join("config.toml");
                orch_engine::policy::init::write_new(&config, CodexAdapter::MANAGED_CONFIG)
                    .map_err(|_| refuse(Msg::OpenRoot, &[]))?;
                command.arg("login").env("CODEX_HOME", &home.path);
            }
            tell(
                match harness {
                    "agy" => Msg::LoginAgy,
                    _ => Msg::LoginCodex,
                },
                &[("home", &shown(&home.path))],
            );
            held = Some(home);
        }
        let ran = at_the_keyboard(&mut command);
        drop(held);
        // The state of the login is asked for afterwards; an exit code says little of it.
        ran.map(drop).map_err(|_| not_ready(Msg::PinUnusable))
    }

    /// Offer each CLI a person logged in to since the control files were made, once. Taken, it
    /// becomes a change of those files, which the screen shows and asks about (§23.3).
    fn offer(
        &self,
        probe: &Probe,
        clis: &[CliDetect],
        ask: &mut dyn FnMut(&str) -> Option<String>,
    ) {
        let mut declined = self.left_out();
        let new = |cli: &CliDetect, declined: &BTreeSet<String>| {
            cli.adapter == "available"
                && cli.login == LoginState::Ok
                && install::names(&self.control, &cli.harness) == Some(false)
                && !declined.contains(&cli.harness)
        };
        for cli in clis {
            if !new(cli, &declined) {
                continue;
            }
            let harness = [("harness", cli.harness.as_str())];
            if ask(&say(locale(), Msg::OpenFoundMore, &harness)).as_deref() == Some("y") {
                let found = probe.found(std::slice::from_ref(cli));
                let added = install::add_to_control(&self.control, &found);
                let msg = match added {
                    Ok(names) if !names.is_empty() => Msg::OpenAdded,
                    _ => Msg::OpenNotAdded,
                };
                tell(msg, &harness);
            } else {
                declined.insert(cli.harness.clone());
                self.keep_left_out(&declined);
            }
        }
    }

    /// The CLIs the person left out of the control files and did not take back since.
    fn left_out(&self) -> BTreeSet<String> {
        let names = std::fs::read_to_string(self.paths.root.join(LEFT_OUT)).unwrap_or_default();
        let names = names.lines().map(str::trim).filter(|name| !name.is_empty());
        names.map(str::to_owned).collect()
    }

    /// Keep that `names` are left out, and no other CLI.
    fn keep_left_out(&self, names: &BTreeSet<String>) {
        if *names != self.left_out() {
            let text: String = names.iter().map(|name| format!("{name}\n")).collect();
            // Not kept, they are asked about again.
            let _ = std::fs::write(self.paths.root.join(LEFT_OUT), text);
        }
    }

    /// The CLIs left out before that stay out, for a terminal without the page. The person hears
    /// of each, and can take it back: nothing else that is shown would say why it is not used.
    fn still_left_out(&self, ask: &mut dyn FnMut(&str) -> Option<String>) -> Vec<String> {
        let mut names: Vec<_> = self.left_out().into_iter().collect();
        names.retain(|name| {
            let harness = [("harness", light::plain(name))];
            let back = ask(&say(locale(), Msg::OpenKeptOut, &harness)).as_deref() == Some("y");
            if back {
                self.take_back(name);
            }
            !back
        });
        names
    }

    /// Forget that the person left `harness` out: a new login to it asks again.
    fn take_back(&self, harness: &str) {
        let mut names = self.left_out();
        names.remove(harness);
        self.keep_left_out(&names);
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
        let path = self.paths.root.join(LOG);
        let not_started = || refuse(Msg::OpenNotStarted, &[("log", &shown(&path))]);
        let log = log(&path).map_err(|_| not_started())?;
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

/// The machine as the first-run page asks about it.
struct FirstRun<'a> {
    place: &'a Place,
    probe: Probe,
    folder: FolderInfo,
    /// The folder the page names.
    meant: PathBuf,
    /// A CLI's own login was opened in a folder of orch, which stays.
    logged_in: Cell<bool>,
}

impl first::Setup for FirstRun<'_> {
    type Found = (Machine, Found);
    type Done = Result<Vec<Reply>, Reply>;

    fn left_out(&self) -> Vec<String> {
        self.place.left_out().into_iter().collect()
    }

    fn look(&self) -> impl FnOnce() -> Self::Found + Send + 'static {
        let probe = self.probe.clone();
        move || {
            let machine = probe.look();
            let found = probe.found(&machine.clis);
            (machine, found)
        }
    }

    fn report(&self, (machine, found): &Self::Found, left_out: &[String]) -> DetectReport {
        let now = runtime::WallClock.now();
        let folder = self.folder.clone();
        // The folder's Python runs only after Enter, so nothing is said of it here.
        let mut report = self
            .probe
            .detect(machine.clone(), folder, true, locale(), false, now);
        install::propose(&mut report, &found.clone().without(left_out));
        report
    }

    fn login(&self, harness: &str) {
        if let Err(reply) = self.place.login(harness, 1) {
            let _ = reply.emit();
            ask(&say(locale(), Msg::LoginBack, &[]));
        }
        if harness != "claude" && self.place.paths.root.exists() {
            self.logged_in.set(true);
        }
    }

    fn start(&self, (_, found): &Self::Found, left_out: &[String]) -> Self::Done {
        let found = found.clone().without(left_out);
        let notes = self
            .place
            .make(&self.probe, &self.meant, Some(&found), false)?;
        self.place
            .keep_left_out(&left_out.iter().cloned().collect());
        Ok(notes)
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
        // Nothing else renews the lease before the watch does, five seconds after it starts.
        link.client_mut().renew_lease().ok()?;
        if let Some(banner) = interrupted(link.snapshot()?) {
            let msg = match request_id().map(|id| link.resume_interrupted(id, &banner)) {
                Some(Ok(a)) if a.status == ActionStatus::Done => Msg::OpenResumed,
                // It may have been carried out all the same.
                Some(Err(LinkError::NoAnswer)) => Msg::OpenResumeUnknown,
                _ => Msg::OpenStillPaused,
            };
            news = Some((msg, banner.goal_ids.join(", ")));
            // If this fails the watch ends at once, and `kept` keeps the news.
            let _ = link.client_mut().renew_lease();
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

/// The exit choice of §26.7, for a screen that closed without one. Without an answer the lease
/// runs out and the manager pauses.
fn leave(watch: &ForegroundWatch, paths: &StatePaths) {
    // A stop pressed just before may not be in the last picture yet.
    if matches!(install::fully_stopped(paths), Ok(true)) {
        return;
    }
    let choose = |msg, count: String| {
        let answer = ask(&say(locale(), msg, &[("count", &count)]));
        answer.unwrap_or_default().to_ascii_lowercase()
    };
    let last = watch.latest().ok();
    if last
        .as_ref()
        .is_some_and(|s| s.modes.run_mode == RunMode::Unattended)
    {
        return tell(Msg::LeaveBackground, &[]);
    }
    let choice = match last.map_or(Left::Nothing, |s| left(&s)) {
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
    tell(to_background(watch), &[]);
}

/// Asks the manager to go on without a screen, and says what came of it. The watch answers
/// every request it takes, within the limits of its connection, and its end waits for that
/// answer anyway: a shorter limit here would only tell the person something else than what
/// then happens.
fn to_background(watch: &ForegroundWatch) -> Msg {
    let answer = request_id()
        .and_then(|id| watch.exit_choice(id, ExitChoice::Background).ok())
        .and_then(|reply| reply.recv().ok());
    match answer {
        Some(Ok(a)) if a.status == ActionStatus::Done => Msg::LeaveBackground,
        Some(Ok(_) | Err(LinkError::InvalidAction | LinkError::ReadOnly)) | None => {
            Msg::LeaveUnclear
        }
        // It may have been carried out all the same: the answer can be what was lost.
        Some(Err(_)) => Msg::LeaveUnknown,
    }
}

/// `orch`: the screen, or the status without a terminal (§22.4). `mouse` goes before the setting.
pub(crate) fn open(place: &Place, mouse: Option<bool>) -> Reply {
    if !at_terminal() {
        return light::status(false);
    }
    match answering(&place.paths.root) {
        Ok(true) => {
            if let Err(reply) = place.served_here() {
                return reply;
            }
            // It may run without a route: the person can have logged in since. Files that wait
            // to be applied are the home's to show.
            if !under_agent()
                && place.without_routes()
                && let Err(reply) = (place.first_run()).unwrap_or_else(|| place.start(&mut ask))
            {
                return reply;
            }
        }
        Ok(false) => {
            if under_agent() {
                return refuse(Msg::OpenAgentCli, &[]);
            }
            let started = place.first_run().unwrap_or_else(|| place.start(&mut ask));
            if let Err(reply) = started {
                return reply;
            }
            // Another terminal can have started one for its folder meanwhile.
            if let Err(reply) = place.served_here() {
                return reply;
            }
        }
        Err(error) => {
            return refuse(
                Msg::OpenUnanswered,
                &[("why", &say(locale(), why(&error), &[]))],
            );
        }
    }
    let mut first = hold(&place.paths.root);
    tell_news(first.as_mut().and_then(|h| h.news.take()));
    let had = first.is_some();
    let keeper = Keeper::new(place.paths.root.clone(), first);
    let socket = human_socket(&place.paths.root);
    // The screen works beside the lease held here. It asks how to leave, and this terminal asks
    // when the screen closed without an answer.
    let opened = operate::open(
        place.paths.root.clone(),
        socket,
        terminal::Options {
            no_save: !place.home.as_deref().is_some_and(display_settings_ok),
            at_keyboard: Some(at_the_keyboard),
            mouse,
            ..terminal::Options::default()
        },
    );
    let mut held = keeper.end();
    tell_news(held.as_mut().and_then(|h| h.news.take()));
    match (&opened, held) {
        // After a full stop the manager can be gone by now.
        (Ok(Some(ExitChoice::StopAll)), _) => tell(Msg::StopAccepted, &[]),
        (Ok(Some(ExitChoice::Background)), _) => tell(Msg::LeaveBackground, &[]),
        (Ok(Some(ExitChoice::Pause)), _) => tell(Msg::LeaveStillPaused, &[]),
        (_, Some(held)) => leave(&held.watch, &place.paths),
        (_, None) if had && matches!(answering(&place.paths.root), Ok(true)) => {
            tell(Msg::LeaveUnknown, &[]);
        }
        (_, None) => {}
    }
    match opened {
        Ok(_) => Reply::out(0, String::new()),
        Err(error) => refuse(Msg::OpenScreen, &[("why", &error.to_string())]),
    }
}

/// `orch resume` (§11.2). A full stop ended the manager, so lifting it is a start: as `orch`, it
/// asks the person and opens the screen, without which the work would pause again (§22.3).
pub(crate) fn resume(place: &Place) -> Reply {
    if !place.stopped() {
        let all = ActionParams::Resume {
            scope: "all".into(),
            target: None,
        };
        return light::act(all, None, agreed);
    }
    if !at_terminal() {
        return refuse(Msg::SayNoTerminal, &[]);
    }
    open(place, None)
}

/// `orch "<sentence>"` (§22.4), as typed in the screen's input. One bare ASCII word is a
/// mistyped command, never a goal.
pub(crate) fn sentence(place: &Place, words: &[String]) -> Reply {
    let text = words.join(" ");
    let text = text.trim();
    let bare = !text.contains(char::is_whitespace) && text.is_ascii();
    if bare || text.starts_with('-') {
        let word = light::typed(text);
        return Reply::err(2, line(locale(), Msg::SayUnknown, &[("word", &word)]));
    }
    if !at_terminal() {
        return refuse(Msg::SayNoTerminal, &[]);
    }
    if let Some(intent) = intent::read(text) {
        return propose(place, intent).unwrap_or_else(|reply| reply);
    }
    if let Ok(true) = answering(&place.paths.root)
        && let Err(reply) = place.served_here()
    {
        return reply;
    }
    let Some(repo) = place.known() else {
        return refuse(Msg::SayNotReady, &[]);
    };
    // The questions for a folder without a repository need the screen (§27.5).
    if inspect(&place.cwd.to_string_lossy(), &place.guard()).kind != FolderKind::Git {
        return refuse(Msg::SayNeedsGit, &[]);
    }
    let folder = match place.meant().and_then(|f| place.named(&f).map(|()| f)) {
        Ok(folder) => shown(&folder),
        Err(reply) => return reply,
    };
    if let Err(reply) = agreed(&say(locale(), Msg::ActAskGoal, &[("folder", &folder)])) {
        return reply;
    }
    match orch_client::submit_goal(&place.paths.root, &repo, text) {
        Ok(goal) => Reply::out(0, line(locale(), Msg::SayTaken, &[("goal", &goal)])),
        Err(GoalError::NotSent(ClientError::Offline(_)))
            if matches!(answering(&place.paths.root), Ok(false)) =>
        {
            refuse(Msg::SayNoManager, &[])
        }
        Err(GoalError::NotSent(error)) => refuse(
            Msg::SayNotSent,
            &[("why", &say(locale(), why(&error), &[]))],
        ),
        Err(GoalError::Text) => refuse(Msg::SayBadText, &[]),
        Err(GoalError::Refused(code)) => refuse(Msg::ActRefused, &[("code", light::plain(&code))]),
        Err(GoalError::Unclear(error)) => {
            refuse(Msg::SayFailed, &[("why", &say(locale(), why(&error), &[]))])
        }
    }
}

/// Show the action a sentence names with its target, and run it once the person agreed (§18.1).
fn propose(place: &Place, intent: Intent) -> Result<Reply, Reply> {
    let (params, row) = match intent {
        Intent::Act(params) => (params, None),
        Intent::Release(id) => match orch_client::release(&place.paths.root, &id) {
            Ok(Some((params, row))) => (params, Some(row)),
            Ok(None) => return Err(refuse(Msg::ActNoHold, &[("target", &id)])),
            Err(ClientError::Offline(_)) if matches!(answering(&place.paths.root), Ok(false)) => {
                return Err(refuse(Msg::SayNoManager, &[]));
            }
            Err(error) => {
                let why = say(locale(), why(&error), &[]);
                return Err(refuse(Msg::ActFailed, &[("why", &why)]));
            }
        },
    };
    let root = &place.paths.root;
    // It holds even where no manager answers (§11.2).
    if matches!(params, ActionParams::Stop { target: None, .. }) {
        agreed(&light::stop_question(root))?;
        return Ok(light::stop());
    }
    // This one asks by itself.
    if matches!(params, ActionParams::Resume { target: None, .. }) && place.stopped() {
        return Ok(resume(place));
    }
    // Nothing is asked that could not be done.
    if matches!(answering(root), Ok(false)) {
        return Err(refuse(Msg::SayNoManager, &[]));
    }
    // The row says which state the person was shown.
    let run = |params, row: Option<&_>| light::act(params, row, |_| Ok(()));
    if !matches!(params, ActionParams::Resume { target: None, .. }) {
        agreed(&light::question(&params)?)?;
        return Ok(run(params, row.as_ref()));
    }
    let standing = orch_client::standing(root)
        .map_err(|e| refuse(Msg::ActFailed, &[("why", &say(locale(), why(&e), &[]))]))?;
    let mut said = None;
    for (params, row) in standing {
        let before = said.map_or_else(String::new, |reply: Reply| reply.out);
        let asked = light::resume_question(&params, &row);
        let reply = match asked.and_then(|asked| agreed(&asked)) {
            Ok(()) => run(params, Some(&row)),
            Err(reply) => reply,
        };
        let reply = reply.after(before);
        if reply.code != 0 {
            return Ok(reply);
        }
        said = Some(reply);
    }
    said.ok_or_else(|| refuse(Msg::ActNothingStopped, &[]))
}

/// A report line in the words of the screens.
pub(crate) fn worded(message: &MessageRef) -> String {
    let parts = i18n::message(locale(), message).unwrap_or_default();
    let text: String = parts
        .iter()
        .map(|part| match part {
            Part::Literal(text) => (*text).to_owned(),
            Part::Value(value) => i18n::format_value(value).into_owned(),
            Part::Text(text) => light::short(text),
        })
        .collect();
    light::legible(&text.replace('\n', " "))
}

/// `orch login agy|codex` (§6.3): the CLI's own login in its managed folder `number`, or,
/// without one, only which folders are logged in. Exit code 0 when that folder, or one that the
/// turns use, is.
pub(crate) fn log_in(place: &Place, harness: &str, number: Option<u8>) -> Reply {
    let mut used = true;
    if let Some(number) = number {
        if !at_terminal() {
            return refuse(Msg::SayNoTerminal, &[]);
        }
        if under_agent() {
            return refuse(Msg::LoginAgentCli, &[]);
        }
        if let Err(reply) = place.login(harness, number) {
            return reply;
        }
        let homes = google_seats(&place.paths).unwrap_or(1);
        used = harness != "agy" || number <= homes;
        if !used {
            let (number, homes) = (number.to_string(), homes.to_string());
            let config = shown(&place.control.join("policy.toml"));
            let args = [
                ("used", homes.as_str()),
                ("config", &config),
                ("number", &number),
            ];
            tell(Msg::LoginUnusedHome, &args);
        }
    }
    let probe = place.probe();
    let cli = probe.cli_in(harness, number);
    let mut rows = cli_row(&cli, Msg::DoctorCli) + "\n";
    if number.is_none() {
        let there = |n: &u8| {
            place
                .paths
                .root
                .join(format!("{harness}-homes/{n}"))
                .is_dir()
        };
        let homes: Vec<u8> = (1..=8).filter(there).collect();
        // The first one alone is what the row above says.
        for n in homes.iter().filter(|_| homes != [1]) {
            let state = login(probe.cli_in(harness, Some(*n)).login);
            let args = [("number", n.to_string()), ("login", state)];
            let args = args.each_ref().map(|(k, v)| (*k, v.as_str()));
            rows += &line(locale(), Msg::LoginHome, &args);
        }
    }
    let _ = Reply::out(0, rows).emit();
    let ok = cli.login == LoginState::Ok;
    if number.is_some() && ok && used {
        place.take_back(harness);
        place.offer(&probe, &[cli], &mut ask);
    }
    Reply::out(u8::from(!ok), String::new())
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

/// What the work of the last days took, in tokens and shares of them (§12).
fn costs(spent: &install::Spent) -> Vec<String> {
    let share = |of: Option<f64>| of.map_or("-".to_owned(), |s| format!("{:.0}%", s * 100.0));
    let mut out = vec![say(
        locale(),
        Msg::DoctorSpent,
        &[
            ("days", &install::SPENT_DAYS.to_string()),
            ("cards", &spent.merged_cards.to_string()),
            ("waste", &share(spent.waste_share)),
            ("cache", &share(spent.cache_read_share)),
        ],
    )];
    if let Some(tokens) = spent.tokens_per_card {
        let tokens = if tokens >= 1_000_000.0 {
            format!("{:.1}M", tokens / 1_000_000.0)
        } else {
            format!("{:.0}K", (tokens / 1000.0).ceil())
        };
        out.push(say(locale(), Msg::DoctorSpentEach, &[("tokens", &tokens)]));
    }
    out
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
            Level::High => Msg::LevelHigh,
            Level::Warn => Msg::LevelWarn,
            _ => Msg::LevelInfo,
        };
        let level = say(locale(), level, &[]);
        let text = worded(&finding.message);
        out.push(say(
            locale(),
            Msg::DoctorFinding,
            &[("level", &level), ("text", &text)],
        ));
        if let Some(fix) = &finding.fix {
            out.push(say(locale(), Msg::DoctorFix, &[("text", &worded(fix))]));
        }
    }
    if report.findings.is_empty() {
        out.push(say(locale(), Msg::DoctorClear, &[]));
    }
    // A state that cannot be read is a finding above already.
    if let Ok(Some(spent)) = install::spent(&place.paths, now) {
        out.extend(costs(&spent));
    }
    let high = report.findings.iter().any(|f| f.level == Level::High);
    Reply::out(u8::from(high), out.join("\n") + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_contract::{ActionRequest, ActionResponse, EngineState, GoalPhase, UxEvent};
    use orch_engine::human::server::{
        EventSource, Handler, HumanServer, PeerContext, ServerOptions,
    };
    use orch_engine::human::wire::WireError;
    use orch_engine::peercheck::{PeerLevel, PeerVerdict};
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn picture() -> Snapshot {
        let text = include_str!("../../orch-mock/scenarios/exit_foreground_busy.json");
        let scenario: serde_json::Value = serde_json::from_str(text).unwrap();
        serde_json::from_value(scenario["snapshot"].clone()).unwrap()
    }

    /// A manager that shows `picture`, takes `answers` for an action and writes down in `seen`
    /// what it was asked.
    struct Manager {
        picture: Snapshot,
        answers: Duration,
        status: ActionStatus,
        seen: Arc<Mutex<Vec<&'static str>>>,
    }

    struct Stream(Arc<Mutex<Vec<&'static str>>>);

    impl EventSource for Stream {
        fn next(&mut self, wait: Duration) -> Option<UxEvent> {
            thread::sleep(wait.min(Duration::from_millis(20)));
            None
        }

        fn renew_lease(&mut self) -> bool {
            self.0.lock().unwrap().push("renewal");
            true
        }
    }

    impl Handler for Manager {
        fn query(
            &self,
            _: &str,
            _: &serde_json::Map<String, serde_json::Value>,
            _: &PeerContext,
        ) -> Result<serde_json::Value, WireError> {
            Ok(serde_json::to_value(&self.picture).unwrap())
        }

        fn act(&self, req: ActionRequest, _: &PeerContext) -> Result<ActionResponse, WireError> {
            thread::sleep(self.answers);
            self.seen.lock().unwrap().push(req.action.as_str());
            Ok(ActionResponse {
                request_id: req.request_id,
                status: self.status,
                receipt: None,
                error: None,
                challenge: None,
                effects: Vec::new(),
                result: None,
            })
        }

        fn subscribe(
            &self,
            _: Option<i64>,
            _: bool,
            _: &PeerContext,
        ) -> Result<Box<dyn EventSource>, WireError> {
            Ok(Box::new(Stream(Arc::clone(&self.seen))))
        }
    }

    /// Runs `with` on the state root of `manager`, which looks at who connected for `greets`
    /// on every connection after the first.
    fn managed(manager: Manager, greets: Duration, with: impl FnOnce(&Path)) {
        static ROOTS: AtomicUsize = AtomicUsize::new(0);
        let n = ROOTS.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!("/tmp/orch-leave-{}-{n}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let connections = AtomicUsize::new(0);
        let check = move |_: &UnixStream| {
            if connections.fetch_add(1, Ordering::SeqCst) > 0 {
                thread::sleep(greets);
            }
            let verdict = PeerVerdict {
                level: PeerLevel::Operate,
                reasons: Vec::new(),
                agent: None,
            };
            PeerContext::new(None, verdict)
        };
        let options = ServerOptions::new(Arc::new(check));
        let server = HumanServer::bind(&human_socket(&root), Arc::new(manager), options).unwrap();
        let stopper = server.stopper();
        let ran = thread::scope(|s| {
            s.spawn(|| server.serve().unwrap());
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| with(&root)));
            stopper.stop();
            ran
        });
        drop(server);
        std::fs::remove_dir_all(&root).unwrap();
        ran.unwrap_or_else(|e| std::panic::resume_unwind(e));
    }

    fn manager(picture: Snapshot, answers: Duration, status: ActionStatus) -> Manager {
        // The scenario is from an earlier minor version.
        let picture = Snapshot {
            contract_version: orch_contract::CONTRACT_VERSION.into(),
            ..picture
        };
        Manager {
            picture,
            answers,
            status,
            seen: Arc::default(),
        }
    }

    /// Neither the look at who connected nor the manager is out of time here, but both together
    /// take over five seconds.
    #[test]
    fn a_slow_switch_to_the_background_is_told_as_it_ended() {
        let slow = manager(picture(), Duration::from_millis(3_000), ActionStatus::Done);
        let seen = Arc::clone(&slow.seen);
        managed(slow, Duration::from_millis(2_500), |root| {
            let held = hold(root).expect("the lease");
            let told = to_background(&held.watch);
            drop(held);
            assert_eq!(seen.lock().unwrap().last(), Some(&"exit_choice"));
            assert_eq!(told, Msg::LeaveBackground);
        });
    }

    /// What the manager refused did not happen. What it did not answer may have.
    #[test]
    fn a_switch_to_the_background_without_an_answer_is_not_told_as_failed() {
        for (answers, status, expected) in [
            (0, ActionStatus::Rejected, Msg::LeaveUnclear),
            (5_500, ActionStatus::Done, Msg::LeaveUnknown),
        ] {
            let manager = manager(picture(), Duration::from_millis(answers), status);
            managed(manager, Duration::ZERO, |root| {
                let held = hold(root).expect("the lease");
                assert_eq!(to_background(&held.watch), expected);
            });
        }
    }

    /// The home of a person whose screen was lost while a goal ran.
    fn cut_off() -> Snapshot {
        let mut interrupted = picture();
        interrupted.engine.state = EngineState::Paused;
        interrupted.engine.paused_reason = Some("lease_lost".into());
        interrupted.goals[0].interrupted = true;
        interrupted.recovery = Some(orch_contract::RecoveryBanner {
            goal_ids: vec![interrupted.goals[0].goal_id.clone()],
            cards_left: 1,
            cause: "lease_lost".into(),
        });
        interrupted
    }

    #[test]
    fn a_resume_starts_and_ends_with_a_fresh_lease() {
        let manager = manager(cut_off(), Duration::ZERO, ActionStatus::Done);
        let seen = Arc::clone(&manager.seen);
        managed(manager, Duration::ZERO, |root| {
            let held = hold(root).expect("the lease");
            assert!(matches!(held.news, Some((Msg::OpenResumed, _))));
            let seen = seen.lock().unwrap().clone();
            assert_eq!(seen, ["renewal", "recovery_resume", "renewal"]);
        });
    }

    /// The manager may have gone on with the goals, so this is not told as a failure.
    #[test]
    fn a_resume_without_an_answer_is_told_as_unknown_and_not_sent_again() {
        let manager = manager(cut_off(), Duration::from_millis(5500), ActionStatus::Done);
        let seen = Arc::clone(&manager.seen);
        managed(manager, Duration::ZERO, |root| {
            let held = hold(root).expect("the lease");
            let told = held.news.map(|(msg, _)| msg);
            assert_eq!(told, Some(Msg::OpenResumeUnknown));
            // The manager notes a request as it answers, half a second after nobody waits.
            thread::sleep(Duration::from_millis(1500));
            let seen = seen.lock().unwrap().clone();
            let sent = seen.iter().filter(|s| **s == "recovery_resume").count();
            assert_eq!(sent, 1, "{seen:?}");
        });
    }

    #[test]
    fn the_cost_of_the_work_is_shares_and_tokens_for_each_task() {
        let mut spent = install::Spent {
            merged_cards: 0,
            tokens_per_card: None,
            cache_read_share: None,
            waste_share: Some(1.0),
        };
        let lines = costs(&spent);
        assert!(lines.len() == 1 && lines[0].contains("100%"), "{lines:?}");
        spent.merged_cards = 4;
        spent.cache_read_share = Some(0.934);
        spent.tokens_per_card = Some(1_240_000.0);
        let lines = costs(&spent);
        assert!(lines[0].contains("93%"), "{lines:?}");
        assert!(lines[1].contains("1.2M"), "{lines:?}");
    }

    #[test]
    fn a_cut_text_in_a_report_line_is_marked() {
        let line = |truncated: bool| {
            let file = serde_json::json!({"text": "po\nlicy", "origin": "human",
                "tainted": false, "truncated": truncated});
            worded(
                &serde_json::from_value(serde_json::json!({"key": "violation.control_file",
                    "args": {"code": "toml_syntax"}, "text_args": {"file": file}}))
                .unwrap(),
            )
        };
        assert!(line(false).contains("po licy"), "{}", line(false));
        assert!(!line(false).contains('\u{2026}'));
        assert!(line(true).contains("po licy\u{2026}"), "{}", line(true));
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
        let row = |harness: &str| CliDetect {
            adapter: "available".into(),
            login: LoginState::Ok,
            ..probe.cli(harness)
        };
        let clis = [row("claude"), row("codex")];
        let mut asked = Vec::new();
        for _ in 0..2 {
            place.offer(&probe, &clis, &mut |question| {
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
