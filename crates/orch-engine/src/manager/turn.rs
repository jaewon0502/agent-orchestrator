//! One managed subscription turn. The executable supplies adapter implementations.
//! Worker threads receive neither a database handle nor a credential value.

pub mod deadline;
mod events;
mod process;
mod seat;
#[cfg(test)]
mod tests;
mod watch;

use std::cell::Cell;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

use orch_harness::{Credential, Launch, LaunchError, LaunchSpec, Role, Stdin, WorkerAdapter};

use super::cli::{Adapter, Failure, Request, Response, Workspace, workspace_for};
use super::envcache::{Cache, Project};
use super::ports::WorkerFailure::{self, Drift, LoginRequired, Timeout, Transient};
use super::{applied, pinned, runtime};
use crate::router::Offering;
use crate::state::StatePaths;
pub(super) use seat::Seat;
pub(crate) use watch::RUNAWAY;
pub use watch::Watch;

type Result<T> = std::result::Result<T, WorkerFailure>;
type Observer<G> = fn(&Path, &str, &str, &Path, u32) -> Option<G>;
/// Hands each turn's leader, worker or judge, which leads its own process
/// group, to the supervisor right after the spawn so a stop or a shed can end
/// that group (§11.2, §17.5). The guard it returns leaves before the reap.
type Enter = Box<dyn Fn(u32) -> Option<Box<dyn Send>> + Send>;
/// Tells the supervisor, once, that the turn's init event passed the adapter's
/// init check: the §17.3 "stable" signal (schedule._on_attempt_init).
type Initialized = Box<dyn Fn() + Send>;
type Heard = Box<dyn Fn(super::live::Output) + Send>;

const PROBE_BUDGET: Duration = Duration::from_secs(30);
const USAGE: &[&str] = &["usage", "--output-format", "json"];
// envbuild.MANAGER_GITCONFIG: git that a CLI runs during a turn gets no
// credential helper, hooks or fsmonitor by default. A repository's own
// config can still turn them on: a guard rail for the turn, not a sandbox.
const GITCONFIG: &[u8] = b"\
# Written by agent-orchestrator. Workers use this file as GIT_CONFIG_GLOBAL.
# No credential.helper on purpose (DESIGN 7.2).
[core]
\thooksPath = /dev/null
\tfsmonitor = false
[credential]
\thelper =
";

/// Home checks and quota parsing belong to the agy adapter. The engine
/// enforces their ordering relative to the lease and child process.
#[derive(Clone, Copy)]
pub struct Google {
    pub prepare: fn(&Launch) -> std::result::Result<(), LaunchError>,
    pub finish: fn(&Launch) -> std::result::Result<(), LaunchError>,
    pub usage_ready: fn(&str) -> bool,
    pub usage_auth_error: fn(&str) -> bool,
    pub quota_headroom: fn(&str, &str, Option<&str>) -> Option<bool>,
    /// The windows of the model's quota group: name, used share and reset.
    pub quota_windows: fn(&str, &str, Option<&str>) -> Vec<Window>,
}

type Window = (String, f64, Option<f64>);

/// Read the seat count exclusively from applied policy, never draft files.
///
/// # Errors
/// An invalid installation, policy snapshot or seat count.
pub fn google_seats(paths: &StatePaths) -> Result<u8> {
    if !runtime::owned(&paths.root, true) || !runtime::owned(&paths.db(), false) {
        return Err(Drift);
    }
    let conn = orch_store::open_read_only(paths.db()).map_err(|_| Transient)?;
    let snapshot = applied::snapshot_of(&conn).ok_or(Drift)?;
    let policy = snapshot.files.get("policy.toml").ok_or(Drift)?;
    let table = toml::from_str::<toml::Table>(policy).map_err(|_| Drift)?;
    let Some(agy) = table.get("agy") else {
        return Ok(1);
    };
    let Some(n) = agy.as_table().ok_or(Drift)?.get("login_homes") else {
        return Ok(1);
    };
    n.as_integer()
        .filter(|n| (1..=8).contains(n))
        .map(|n| n as u8)
        .ok_or(Drift)
}

/// A trusted OS account or numbered Google subscription seats, 1 to 8.
pub enum Login {
    Claude,
    Google {
        homes: std::ops::RangeInclusive<u8>,
        adapter: Google,
    },
}

struct Session<A> {
    paths: StatePaths,
    config: PathBuf,
    exe: PathBuf,
    /// Keeps the copy `exe` in its place.
    _copy: fs::File,
    identity: (u64, u64),
    account: PathBuf,
    offering: Offering,
    adapter: A,
    live: std::sync::Arc<crate::redact::Redactor>,
}

pub struct Subscription<A, G> {
    session: Session<A>,
    card: String,
    observe: Observer<G>,
    enter: Option<Enter>,
    initialized: Option<Initialized>,
    output: Option<Heard>,
    google: Option<Reservation>,
    consumed: bool,
}

struct Reservation {
    provider: Google,
    seat: Seat,
    remaining: std::ops::RangeInclusive<u8>,
    busy: bool,
}

/// Where macOS keeps the login of `account`, unless Claude keeps it in a file.
fn keychains(account: &Path) -> Option<PathBuf> {
    let dir = account.join("Library/Keychains");
    (dir.is_dir() && !account.join(".claude/.credentials.json").exists()).then_some(dir)
}

// Match the manager's protected roots, including a non-default configuration
// directory. Never give the child the environment override itself.
fn config_root(account: &Path) -> Result<PathBuf> {
    let raw = std::env::var_os("ORCH_CONFIG_HOME").unwrap_or_default();
    let path = match raw.to_str().ok_or(Drift)? {
        "" => account.join(".config/agent-orchestrator"),
        "~" => account.to_owned(),
        other => match other.strip_prefix("~/") {
            Some(rest) => account.join(rest.trim_start_matches('/')),
            None => std::path::absolute(other).map_err(|_| Drift)?,
        },
    };
    Ok(orch_harness::paths::abspath(&path))
}

fn file_id(path: &Path) -> Result<(u64, u64)> {
    let m = path.symlink_metadata().map_err(|_| Drift)?;
    if !m.is_file() || m.nlink() != 1 {
        return Err(Drift);
    }
    Ok((m.dev(), m.ino()))
}

fn stop(paths: &StatePaths) -> Result<()> {
    if runtime::pending_stop(paths) {
        Err(Transient)
    } else {
        Ok(())
    }
}

impl<A: WorkerAdapter, G> Subscription<A, G> {
    /// Reserve the exact offering. A busy group of seats defers the card.
    /// Do not run a login probe on the scheduler thread.
    ///
    /// # Errors
    /// Invalid route, pin, home, authentication or probe result.
    pub fn bind(
        paths: &StatePaths,
        card: &str,
        offering: &Offering,
        adapter: A,
        account: &Path,
        login: Login,
        observe: Observer<G>,
    ) -> Result<Option<Self>> {
        let o = offering;
        if !account.is_absolute()
            || account.parent().is_none()
            || card.is_empty()
            || !account.is_dir()
            || adapter.harness() != o.harness
            || o.id != Offering::make_id(&o.harness, &o.route, &o.model_alias, o.effort.as_deref())
            || !matches!(
                (
                    &login,
                    o.harness.as_str(),
                    o.route.as_str(),
                    o.model_vendor.as_str(),
                    o.limit_owner.as_str()
                ),
                (
                    Login::Claude,
                    "claude",
                    "claude_plan",
                    "anthropic",
                    "anthropic:subscription"
                ) | (
                    Login::Google { .. },
                    "agy",
                    "google_plan",
                    "anthropic" | "google",
                    "google:subscription"
                )
            )
            || matches!(&login, Login::Google { homes, .. }
                if homes.is_empty() || !(1..=8).contains(homes.start()) || *homes.end() > 8)
        {
            return Err(Drift);
        }
        stop(paths)?;
        let exe = pinned::resolve(paths, &adapter)?;
        let session = Session {
            paths: paths.clone(),
            config: config_root(account)?,
            identity: file_id(&exe)?,
            _copy: pinned::hold(&exe)?,
            exe,
            account: account.to_owned(),
            offering: o.clone(),
            adapter,
            live: crate::redact::current(),
        };
        let google = match login {
            Login::Claude => None,
            Login::Google {
                homes: mut remaining,
                adapter,
            } => {
                let mut busy = false;
                let Some(seat) = session.reserve(&mut remaining, &mut busy)? else {
                    return Ok(None);
                };
                Some(Reservation {
                    provider: adapter,
                    seat,
                    remaining,
                    busy,
                })
            }
        };
        Ok(Some(Self {
            session,
            card: card.into(),
            observe,
            enter: None,
            initialized: None,
            output: None,
            google,
            consumed: false,
        }))
    }

    /// Whether a reserved Google seat is logged in, by the check each turn starts with. No
    /// model is called. The operating system's Claude login has no such check: always `Ok`.
    ///
    /// # Errors
    /// `LoginRequired` when no seat is logged in; a limit is a login without quota.
    pub fn check_login(mut self) -> Result<()> {
        match self.google.as_mut() {
            Some(reserved) => self
                .session
                .authenticate(reserved, PROBE_BUDGET)
                .map(|_| ()),
            None => Ok(()),
        }
    }

    /// Call `enter` with each turn's leader right after it spawns. Its guard
    /// drops before the leader is reaped. Call `initialized` once the turn's
    /// init event passed its check, never for a refused or missing one.
    #[must_use]
    pub fn with_group(
        mut self,
        enter: impl Fn(u32) -> Option<Box<dyn Send>> + Send + 'static,
        initialized: impl Fn() + Send + 'static,
    ) -> Self {
        self.enter = Some(Box::new(enter));
        self.initialized = Some(Box::new(initialized));
        self
    }

    /// Hear each line of the turn once its own checks took it, on the turn's thread.
    #[must_use]
    pub fn with_output(mut self, heard: impl Fn(super::live::Output) + Send + 'static) -> Self {
        self.output = Some(Box::new(heard));
        self
    }

    /// Supply other registered secrets for live output checks than the process's (§6.4).
    /// Pattern-only matches in repository fixtures never abort a running turn.
    #[must_use]
    pub fn with_redactor(mut self, live: crate::redact::Redactor) -> Self {
        self.session.live = std::sync::Arc::new(live);
        self
    }

    fn invoke_role(
        &mut self,
        req: Request<'_>,
        role: Role,
        schema: Option<&str>,
    ) -> std::result::Result<Response, Failure> {
        if std::mem::replace(&mut self.consumed, true) || req.offering != &self.session.offering {
            return Err(Failure::Infra(Drift));
        }
        let run = &self.session;
        let started = Instant::now();
        let mut lease = self.google.take();
        if let Some(reserved) = &mut lease {
            let limits = run
                .authenticate(reserved, req.timeout.min(PROBE_BUDGET))
                .map_err(Failure::Infra)?;
            if let Some(heard) = &self.output {
                let harness = run.adapter.harness();
                heard(super::live::Output::limits(harness, limits));
            }
        }
        let google = lease.as_ref().map(|r| (r.provider, &r.seat));
        let temp = run.scratch().map_err(Failure::Infra)?;
        let launch = run
            .launch(&req, role, schema, temp.path(), google.map(|(_, s)| s))
            .map_err(Failure::Infra)?;
        let mut input = run.adapter.encode_user_message(req.prompt);
        if input.is_empty() || input.contains(['\r', '\n']) {
            return Err(Failure::Infra(Drift));
        }
        input.push('\n');
        let mut stream = events::Stream::new(role, req.timeout);
        let seen = Cell::new(false);
        let result = run.supervise(&launch, google, || {
            // A stop that arrived during preparation prevents the last
            // handoff. Once spawned, drain this turn under its own deadline
            // unless the supervisor ends the group it entered.
            stop(&run.paths)?;
            let left = req.timeout.saturating_sub(started.elapsed());
            let mut cmd = run.command(&launch);
            cmd.args(&launch.argv[1..]);
            let mut cmd = deadline::wrap(cmd, left).map_err(|_| Transient)?;
            Ok(process::run_turn(
                &mut cmd,
                input.as_bytes(),
                left,
                |pid| {
                    let entered = self.enter.as_ref().and_then(|enter| enter(pid));
                    let observed = if role == Role::R1 {
                        (self.observe)(
                            &run.paths.root,
                            run.adapter.harness(),
                            &self.card,
                            req.workdir,
                            pid,
                        )
                    } else {
                        None
                    };
                    (observed, entered)
                },
                |line, late| {
                    if late {
                        stream.late(&run.adapter, line, &run.live);
                        return Ok(());
                    }
                    let checked = stream.line(&run.adapter, &launch, line, &run.live);
                    // The call past the cap is told too: the watch names the runaway by it.
                    if matches!(checked, Ok(()) | Err(Timeout))
                        && let Some(heard) = &self.output
                    {
                        let events = run.adapter.parse_stdout_line(line);
                        heard(super::live::Output::now(line, events));
                    }
                    checked?;
                    // Only an init that passed its check sets this (a failed
                    // one fails the turn); `seen` reports it once.
                    if stream.initialized
                        && !seen.replace(true)
                        && let Some(initialized) = &self.initialized
                    {
                        initialized();
                    }
                    Ok(())
                },
                |s| run.check_stderr(s),
                || {
                    if !seen.get() && started.elapsed() >= Duration::from_secs(300) {
                        return Err(Timeout);
                    }
                    files_intact(&launch)
                },
            ))
        });
        // A refused turn still used what its result says (§12).
        let spent = stream.spent(&req.offering.model);
        run.reply(&launch, google, stream, result)
            .map_err(|refused| match spent {
                Some(usage) => Failure::Spent(Box::new(refused), usage),
                None => refused,
            })
    }
}

impl<A: WorkerAdapter, G> Adapter for Subscription<A, G> {
    fn workspace(&self, offering: &Offering) -> Result<Workspace> {
        if self.consumed || offering != &self.session.offering {
            return Err(Drift);
        }
        // Reject links to manager data, including scratch and sibling
        // attempts. Collection exempts targets inside the current worktree.
        let mut guard = vec![self.session.paths.root.clone(), self.session.config.clone()];
        if let Some(reserved) = &self.google {
            reserved.seat.check()?;
        }
        guard.extend(orch_harness::paths::home_secret_paths(
            &self.session.account,
            &[],
            &[],
        ));
        workspace_for(&self.session.adapter, offering, guard)
    }

    fn project(&self, workdir: &Path) -> Project {
        Cache::of(&self.session.paths).project(workdir)
    }

    fn invoke(&mut self, req: Request<'_>) -> std::result::Result<Response, Failure> {
        self.invoke_role(req, Role::R1, None)
    }

    fn invoke_verifier(&mut self, req: Request<'_>) -> std::result::Result<Response, Failure> {
        self.invoke_role(req, Role::R0, None)
    }

    fn invoke_plan(
        &mut self,
        req: Request<'_>,
        schema: &str,
    ) -> std::result::Result<Response, Failure> {
        self.invoke_role(req, Role::R0, Some(schema))
    }
}

fn create(path: &Path, contents: &[u8]) -> Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| Transient)?;
    f.write_all(contents).map_err(|_| Transient)
}

fn files_intact(launch: &Launch) -> Result<()> {
    for (path, text) in &launch.files {
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| Drift)?;
        let meta = f.metadata().map_err(|_| Drift)?;
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.mode() & 0o077 != 0
            || meta.len() != text.len() as u64
        {
            return Err(Drift);
        }
        let mut actual = Vec::new();
        f.take(text.len() as u64 + 1)
            .read_to_end(&mut actual)
            .map_err(|_| Drift)?;
        if actual != text.as_bytes() {
            return Err(Drift);
        }
    }
    Ok(())
}

impl<A: WorkerAdapter> Session<A> {
    fn scratch(&self) -> Result<tempfile::TempDir> {
        stop(&self.paths)?;
        tempfile::Builder::new()
            .prefix("turn-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.paths.root)
            .map_err(|_| Transient)
    }

    fn launch(
        &self,
        req: &Request<'_>,
        role: Role,
        schema: Option<&str>,
        tmp: &Path,
        seat: Option<&Seat>,
    ) -> Result<Launch> {
        let mut spec = LaunchSpec::new(
            role,
            &self.exe,
            req.workdir,
            &req.offering.model,
            Credential {
                kind: if seat.is_some() {
                    "agy_os_login"
                } else {
                    "claude_os_login"
                }
                .into(),
                value: None,
            },
        );
        spec.login_home = Some(seat.map_or(&self.account, |s| &s.path).clone());
        spec.home = tmp.join("home");
        spec.state_dir = tmp.join("state");
        spec.tmpdir = tmp.join("tmp");
        spec.git_config_global = tmp.join("gitconfig");
        for dir in [&spec.home, &spec.state_dir, &spec.tmpdir] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(dir)
                .map_err(|_| Transient)?;
        }
        create(&spec.git_config_global, GITCONFIG)?;
        spec.effort = req.effort.map(str::to_owned);
        spec.stream_input = true;
        spec.write_deny = req.write_deny.to_vec();
        spec.json_schema = Some(schema.map_or_else(|| events::schema(role), str::to_owned));
        let version =
            pinned::version_at(&self.paths, self.adapter.harness(), &self.exe).ok_or(Drift)?;
        spec.allowed_cli_versions.insert(version.into());
        for (key, path) in [
            ("HOME", &self.account),
            ("ORCH_STATE_DIR", &self.paths.root),
            ("ORCH_CONTROL_DIR", &self.config),
        ] {
            spec.source_env
                .insert(key.into(), path.to_str().ok_or(Drift)?.into());
        }
        for key in ["LANG", "LC_ALL", "LC_CTYPE", "PATH"] {
            if let Ok(value) = std::env::var(key) {
                spec.source_env.insert(key.into(), value);
            }
        }
        if seat.is_none()
            && let Some(keychains) = keychains(&self.account)
        {
            // The CLI looks for the login's keychain under HOME.
            let library = spec.home.join("Library");
            fs::create_dir(&library)
                .and_then(|()| symlink(&keychains, library.join("Keychains")))
                .map_err(|_| Transient)?;
            spec.source_env.insert(
                "ORCH_LOGIN_KEYCHAINS".into(),
                keychains.to_str().ok_or(Drift)?.into(),
            );
            if let Ok(user) = std::env::var("USER") {
                spec.source_env.insert("USER".into(), user);
            }
        }
        let mut launch = self.adapter.build_launch(&spec).map_err(|_| Drift)?;
        if launch.argv.first().map(Path::new) != Some(self.exe.as_path())
            || launch.cwd != req.workdir
            || launch.stdin != Stdin::Pipe
            || launch.home_lock.as_deref() != seat.map(|s| s.path.as_path())
            || launch.role != Some(role)
            || !self.adapter.precheck(&launch).is_empty()
            || launch
                .watched_files
                .iter()
                .any(|p| !launch.files.contains_key(p))
        {
            return Err(Drift);
        }
        for (path, text) in &launch.files {
            if path.parent() != Some(spec.state_dir.as_path()) {
                return Err(Drift);
            }
            create(path, text.as_bytes())?;
        }
        if role == Role::R1 {
            let search = launch.env.get("PATH").cloned().unwrap_or_default();
            let vars = req.project.vars(OsStr::new(&search));
            let tools = crate::stacks::toolchain_env().into_iter();
            launch.env.extend(
                tools
                    .map(|(name, value)| (name.to_owned(), value))
                    .chain(vars)
                    .filter_map(|(name, value)| Some((name, value.into_string().ok()?))),
            );
        }
        Ok(launch)
    }

    fn command(&self, launch: &Launch) -> Command {
        let mut cmd = Command::new(&self.exe);
        cmd.current_dir(&launch.cwd).env_clear().envs(&launch.env);
        cmd
    }

    /// What a turn that ran, or was refused before, comes to.
    fn reply(
        &self,
        launch: &Launch,
        google: Option<(Google, &Seat)>,
        stream: events::Stream,
        ended: Result<process::Ended>,
    ) -> std::result::Result<Response, Failure> {
        let headroom = || {
            let (provider, seat) = google?;
            self.quota_after_limit(provider, seat)
        };
        let (status, stderr) = match ended {
            // A delivered answer counts, whatever ended a CLI that did not end by itself
            // after it: the time limit, the watch, another signal or a later turn that failed.
            Ok(Err((Timeout, stderr))) if stream.delivered() => (ExitStatus::default(), stderr),
            Ok(Ok((status, stderr))) if stream.delivered_before(status) => {
                (ExitStatus::default(), stderr)
            }
            Ok(Ok(done)) => done,
            Ok(Err((error, stderr))) => {
                if !error.is_drift() && self.has_registered_secret(&stderr) {
                    return Err(Failure::Infra(WorkerFailure::SensitiveOutput));
                }
                return Err(stream.finish_error(&self.adapter, error, &stderr, headroom));
            }
            Err(error) => return Err(stream.failure(error)),
        };
        if self.has_registered_secret(&stderr) {
            return Err(Failure::Infra(WorkerFailure::SensitiveOutput));
        }
        let model = &self.offering.model;
        let response = stream.finish(&self.adapter, launch, model, status, &stderr, headroom)?;
        if self.has_registered_secret(&response.message) {
            return Err(Failure::Infra(WorkerFailure::SensitiveOutput));
        }
        Ok(response)
    }

    fn has_registered_secret(&self, text: &str) -> bool {
        events::contains_registered_secret(text, &self.live)
    }

    fn check_stderr(&self, text: &str) -> Result<()> {
        if self.has_registered_secret(text) {
            return Err(WorkerFailure::SensitiveOutput);
        }
        if self.adapter.login_prompt(text) {
            Err(LoginRequired)
        } else {
            Ok(())
        }
    }

    fn supervise<T>(
        &self,
        launch: &Launch,
        google: Option<(Google, &Seat)>,
        run: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        stop(&self.paths)?;
        if pinned::resolve(&self.paths, &self.adapter)? != self.exe {
            // Another version was taken since this one was chosen; the next turn runs it.
            return Err(Transient);
        }
        if file_id(&self.exe)? != self.identity {
            return Err(Drift);
        }
        files_intact(launch)?;
        if let Some((agent, seat)) = google {
            seat.check()?;
            (agent.prepare)(launch).map_err(|_| Drift)?;
        }
        let result = run();
        if let Some((agent, seat)) = google {
            seat.check()?;
            (agent.finish)(launch).map_err(|_| Drift)?;
        }
        files_intact(launch)?;
        result
    }

    fn reserve(
        &self,
        remaining: &mut std::ops::RangeInclusive<u8>,
        busy: &mut bool,
    ) -> Result<Option<Seat>> {
        for i in remaining {
            match Seat::acquire(&self.paths, i) {
                Ok(Some(seat)) => return Ok(Some(seat)),
                Ok(None) => *busy = true,
                Err(LoginRequired) => continue,
                Err(e) => return Err(e),
            }
        }
        if *busy { Ok(None) } else { Err(LoginRequired) }
    }

    // One budget across all candidate seats. A busy seat may still be
    // logged in, so never disable the route based on the other seats.
    // Returns what the account has used.
    fn authenticate(&self, reserved: &mut Reservation, budget: Duration) -> Result<Vec<Window>> {
        let started = Instant::now();
        let provider = reserved.provider;
        loop {
            let left = budget.checked_sub(started.elapsed()).ok_or(Transient)?;
            match self.probe(provider, &reserved.seat, USAGE, left) {
                Ok(text) => {
                    let model = &self.offering.model;
                    let mut room = (provider.quota_headroom)(&text, model, None);
                    let mut catalog = None;
                    if room.is_none()
                        && let Some(left) = budget.checked_sub(started.elapsed())
                    {
                        // An opaque model id is in its group by the label of the catalog. Without
                        // one the turn starts all the same.
                        catalog = (self.probe(provider, &reserved.seat, &["models"], left)).ok();
                        room = (provider.quota_headroom)(&text, model, catalog.as_deref());
                    }
                    let windows = (provider.quota_windows)(&text, model, catalog.as_deref());
                    if room == Some(false) {
                        return Err(super::live::used_up(&self.offering, &windows));
                    }
                    return Ok(super::live::by_vendor(&self.offering, windows));
                }
                Err(LoginRequired) => (),
                // A probe that printed past a cap says nothing about the account.
                Err(Transient | Timeout | WorkerFailure::OutputCap) => reserved.busy = true,
                Err(e) => return Err(e),
            }
            reserved.seat = self
                .reserve(&mut reserved.remaining, &mut reserved.busy)?
                .ok_or(Transient)?;
        }
    }

    // DN-12. For opaque model ids ask the same pinned CLI for its catalog
    // on the same leased seat. Unknown is never evidence of exhaustion.
    fn quota_after_limit(&self, provider: Google, seat: &Seat) -> Option<bool> {
        let started = Instant::now();
        let usage = self.probe(provider, seat, USAGE, PROBE_BUDGET).ok()?;
        let check = |catalog| (provider.quota_headroom)(&usage, &self.offering.model, catalog);
        if let Some(known) = check(None) {
            return Some(known);
        }
        let left = PROBE_BUDGET.checked_sub(started.elapsed())?;
        let catalog = self.probe(provider, seat, &["models"], left).ok()?;
        check(Some(&catalog))
    }

    // Check login outside the working tree, under the same lock as the run.
    // Empty quota buckets and a bare HTTP status never prove authentication.
    fn probe(
        &self,
        provider: Google,
        seat: &Seat,
        args: &[&str],
        timeout: Duration,
    ) -> Result<String> {
        let temp = self.scratch()?;
        let work = temp.path().join("probe");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&work)
            .map_err(|_| Transient)?;
        let req = Request {
            workdir: &work,
            offering: &self.offering,
            effort: self.offering.effort.as_deref(),
            prompt: "",
            write_deny: &[],
            project: &Project::default(),
            timeout,
        };
        let launch = self.launch(&req, Role::R0, None, temp.path(), Some(seat))?;
        let mut cmd = self.command(&launch);
        cmd.args(args);
        let mut text = String::new();
        let (status, stderr) = self.supervise(&launch, Some((provider, seat)), || {
            process::run(
                &mut cmd,
                &[],
                req.timeout,
                |_| (),
                |line| {
                    if text.len() + line.len() > 1 << 20 {
                        return Err(Transient);
                    }
                    text.push_str(line);
                    text.push('\n');
                    Ok(())
                },
                |s| self.check_stderr(s),
                || stop(&self.paths),
            )
            .map_err(|(error, stderr)| {
                if matches!(error, Timeout | Transient)
                    && (self.adapter.login_prompt(&stderr) || (provider.usage_auth_error)(&stderr))
                {
                    LoginRequired
                } else {
                    error
                }
            })
        })?;
        if status.success() && (args != USAGE || (provider.usage_ready)(&text)) {
            return Ok(text);
        }
        if [&text, &stderr]
            .iter()
            .any(|s| self.adapter.login_prompt(s) || (provider.usage_auth_error)(s))
        {
            return Err(LoginRequired);
        }
        Err(Transient)
    }
}
