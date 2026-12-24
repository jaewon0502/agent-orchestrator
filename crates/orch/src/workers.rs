//! Manager-side composition for pre-admitted R1 turns. Only the manager
//! selects routes, claims attempts, budgets memory and persists outcomes.
//! No database connection or manager lock crosses the thread boundary.

use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::Arc;
use std::thread::{Builder, JoinHandle};
use std::time::Duration;

use orch_adapter_codex::{CodexAdapter, Failure as CodexFailure, LaunchSpec, Role};
use orch_contract::LoginState;
use orch_engine::gitops::check_attempt_id;
use orch_engine::manager::claim::Claim;
use orch_engine::manager::cli::{Adapter, CliWorker, Failure, Request, Response, Workspace};
use orch_engine::manager::envcache::Project;
use orch_engine::manager::live::Output;
use orch_engine::manager::ports::{Work, WorkResult, Worker, WorkerFailure};
pub use orch_engine::manager::resident::Completion;
use orch_engine::manager::resident::Pool;
use orch_engine::manager::turn::{Google, Login, Subscription, Watch, google_seats};
use orch_engine::manager::{pinned, runtime};
use orch_engine::router::Offering;
use orch_engine::state::StatePaths;

use crate::codex::Codex;

pub mod group;
use WorkerFailure::{Drift, LoginRequired, Transient};
use group::Group;

/// How long one free login check of a managed home may take.
const LOGIN_LIMIT: Duration = Duration::from_secs(10);

/// A busy seat defers a claim. Missing implementations and invalid pins are
/// errors. A factory never launches a process just to check capacity.
pub type BindingResult = Result<Option<Box<dyn Adapter + Send>>, WorkerFailure>;
/// The group records the launched turn's process group (see [`group`]).
pub type Factory = fn(&StatePaths, &str, &Offering, &Arc<Group>) -> BindingResult;

/// Only trusted executable code supplies factories. Neither worker output nor
/// configuration can nominate a binary, a factory, or an alternate account.
pub struct Bindings {
    pub claude: Option<Factory>,
    pub agy: Option<Factory>,
    pub codex: Option<Factory>,
}

fn codex(paths: &StatePaths, card: &str, offering: &Offering, group: &Arc<Group>) -> BindingResult {
    let homes = runtime::codex_homes(paths).map_err(|_| LoginRequired)?;
    let exe = pinned::resolve(paths, &CodexAdapter)?;
    let worker = Codex::new(&exe, offering, &homes)?
        .with_monitor(&paths.root, card)
        .with_group(Arc::clone(group));
    Ok(worker.try_reserve_home()?.map(|w| Box::new(w) as _))
}

fn account() -> Result<std::path::PathBuf, WorkerFailure> {
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .filter(|home| home.is_absolute())
        .ok_or(LoginRequired)
}

/// Claude and agy turns, worker or judge, enter the group as Codex turns do.
fn entry(group: &Arc<Group>) -> impl Fn(u32) -> Option<Box<dyn Send>> + Send + 'static {
    let group = Arc::clone(group);
    move |leader| {
        group
            .enter(leader)
            .map(|entered| Box::new(entered) as Box<dyn Send>)
    }
}

/// Claude and agy turns mark the group only once their init event passed its
/// check; Codex turns mark it at spawn.
fn initialized(group: &Arc<Group>) -> impl Fn() + Send + 'static {
    let group = Arc::clone(group);
    move || group.mark_initialized()
}

/// Claude and agy turns pass on each line their checks took; Codex tells its limits at the end.
fn output(group: &Arc<Group>) -> impl Fn(Output) + Send + 'static {
    let group = Arc::clone(group);
    move |output| group.hear(output)
}

/// Registers a turn's leader for memory sampling until it is reaped.
type Observer<G> = fn(&Path, &str, &str, &Path, u32) -> Option<G>;

fn claude(
    paths: &StatePaths,
    card: &str,
    offering: &Offering,
    group: &Arc<Group>,
) -> BindingResult {
    let observe = orch_client::local::observe_agent;
    claude_with(paths, card, offering, group, &account()?, observe)
}

/// The Claude factory once its account and observer are chosen. Public so
/// the coupling test drives this wiring with a synthetic account and no
/// login rather than a copy of it.
pub fn claude_with<G: 'static>(
    paths: &StatePaths,
    card: &str,
    offering: &Offering,
    group: &Arc<Group>,
    account: &Path,
    observe: Observer<G>,
) -> BindingResult {
    Ok(Subscription::bind(
        paths,
        card,
        offering,
        orch_adapter_claude::ClaudeAdapter,
        account,
        Login::Claude,
        observe,
    )?
    .map(|worker| {
        let worker = worker.with_group(entry(group), initialized(group));
        Box::new(worker.with_output(output(group))) as _
    }))
}

fn agy(paths: &StatePaths, card: &str, offering: &Offering, group: &Arc<Group>) -> BindingResult {
    let slots = google_seats(paths)?;
    let observe = orch_client::local::observe_agent;
    agy_with(paths, card, offering, group, slots, &account()?, observe)
}

fn google(homes: RangeInclusive<u8>) -> Login {
    Login::Google {
        homes,
        adapter: Google {
            prepare: orch_adapter_agy::prepare_home,
            finish: orch_adapter_agy::finish_home,
            usage_ready: orch_adapter_agy::usage_ready,
            usage_auth_error: orch_adapter_agy::usage_auth_error,
            quota_headroom: orch_adapter_agy::quota_headroom,
            quota_windows: orch_adapter_agy::quota_windows,
        },
    }
}

/// What a login check names before a route is applied (§23.1): no model is called, so any
/// name does.
fn any_model(harness: &str, route: &str, vendor: &str) -> Offering {
    Offering {
        id: Offering::make_id(harness, route, "default", Some("medium")),
        harness: harness.into(),
        route: route.into(),
        model_alias: "default".into(),
        model: "default".into(),
        effort: Some("medium".into()),
        model_vendor: vendor.into(),
        limit_owner: format!("{vendor}:subscription"),
    }
}

/// Whether a managed agy home is logged in, by the check its turns start with (§23.1): the one
/// numbered `home`, or any that they use. It needs the pinned CLI; without it only a missing
/// home is certain.
pub(crate) fn agy_login(
    paths: &StatePaths,
    offering: Option<&Offering>,
    home: Option<u8>,
) -> LoginState {
    // Without an applied policy there is one home, the default.
    let used = || 1..=google_seats(paths).unwrap_or(1);
    let homes = home.map_or_else(used, |n| n..=n);
    let there = |n| paths.root.join(format!("agy-homes/{n}")).is_dir();
    if !homes.clone().any(there) {
        return LoginState::Missing;
    }
    let any = any_model("agy", "google_plan", "google");
    let check = || {
        let worker = Subscription::bind(
            paths,
            "doctor",
            offering.unwrap_or(&any),
            orch_adapter_agy::AgyAdapter,
            &account()?,
            google(homes.clone()),
            |_, _, _, _, _| None::<()>,
        )?;
        // Every home is in use by a turn: nothing is known of them now.
        worker.ok_or(Transient)?.check_login()
    };
    login_state(check())
}

/// What the usage check says of the login: one whose limit is used up is still logged in.
fn login_state(checked: Result<(), WorkerFailure>) -> LoginState {
    match checked {
        Ok(())
        | Err(
            WorkerFailure::LimitReached
            | WorkerFailure::LimitUntil(_)
            | WorkerFailure::ModelLimit(..),
        ) => LoginState::Ok,
        Err(LoginRequired) => LoginState::Missing,
        Err(_) => LoginState::Unknown,
    }
}

/// As [`agy_login`] for the managed Codex homes, which the turns use all.
pub(crate) fn codex_login(
    paths: &StatePaths,
    offering: Option<&Offering>,
    home: Option<u8>,
) -> LoginState {
    let mut homes = runtime::codex_homes(paths).unwrap_or_default();
    homes.retain(|path| home.is_none_or(|n| path.ends_with(n.to_string())));
    if homes.is_empty() {
        return LoginState::Missing;
    }
    let Ok(exe) = pinned::resolve(paths, &CodexAdapter) else {
        return LoginState::Unknown;
    };
    let any = any_model("codex", "codex_chatgpt", "openai");
    let offering = offering.unwrap_or(&any);
    let states: Vec<_> = homes
        .iter()
        .map(|home| {
            LaunchSpec {
                executable: &exe,
                workdir: &paths.root.join("artifacts"),
                login_home: home,
                role: Role::ReadOnly,
                model: &offering.model,
                effort: offering.effort.as_deref().unwrap_or("medium"),
            }
            .check_login(LOGIN_LIMIT)
        })
        .collect();
    if states.iter().any(Result::is_ok) {
        LoginState::Ok
    } else if states
        .iter()
        .all(|s| matches!(s, Err(CodexFailure::LoginRequired)))
    {
        LoginState::Missing
    } else {
        LoginState::Unknown
    }
}

/// The agy factory once its seat count, account and observer are chosen
/// (see [`claude_with`]).
pub fn agy_with<G: 'static>(
    paths: &StatePaths,
    card: &str,
    offering: &Offering,
    group: &Arc<Group>,
    slots: u8,
    account: &Path,
    observe: Observer<G>,
) -> BindingResult {
    Ok(Subscription::bind(
        paths,
        card,
        offering,
        orch_adapter_agy::AgyAdapter,
        account,
        google(1..=slots),
        observe,
    )?
    .map(|worker| {
        let worker = worker.with_group(entry(group), initialized(group));
        Box::new(worker.with_output(output(group))) as _
    }))
}

impl Bindings {
    /// Resolve only pinned copies under the selected installation.
    #[must_use]
    pub fn managed() -> Self {
        Self {
            claude: Some(claude),
            agy: Some(agy),
            codex: Some(codex),
        }
    }

    /// Call with a route from the manager's applied configuration only.
    /// A Google-plan Anthropic model is still launched and billed via agy.
    pub fn bind(
        &self,
        paths: &StatePaths,
        card: &str,
        offering: &Offering,
    ) -> Result<Option<Bound>, WorkerFailure> {
        let o = offering;
        if card.is_empty()
            || o.id != Offering::make_id(&o.harness, &o.route, &o.model_alias, o.effort.as_deref())
        {
            return Err(Drift);
        }
        let factory = match (
            o.harness.as_str(),
            o.route.as_str(),
            o.model_vendor.as_str(),
            o.limit_owner.as_str(),
        ) {
            ("claude", "claude_plan", "anthropic", "anthropic:subscription") => self.claude,
            ("agy", "google_plan", "google" | "anthropic", "google:subscription") => self.agy,
            ("codex", "codex_chatgpt", "openai", "openai:subscription") => self.codex,
            _ => return Err(Drift),
        }
        .ok_or(Drift)?;
        if runtime::pending_stop(paths) {
            return Ok(None);
        }
        let group = Arc::new(Group::default());
        Ok(factory(paths, card, o, &group)?.map(|adapter| Bound {
            paths: paths.clone(),
            card: card.to_owned(),
            offering: o.clone(),
            adapter: Some(adapter),
            group,
        }))
    }
}

/// A single-use adapter. The engine may adjust effort along its ladder but
/// cannot swap the selected model or quota owner after a seat was reserved.
pub struct Bound {
    paths: StatePaths,
    card: String,
    offering: Offering,
    adapter: Option<Box<dyn Adapter + Send>>,
    group: Arc<Group>,
}

impl Bound {
    /// The process group of the turn this binding launches.
    #[must_use]
    pub fn group(&self) -> Arc<Group> {
        Arc::clone(&self.group)
    }

    fn take(&mut self, offering: &Offering) -> Result<Box<dyn Adapter + Send>, Failure> {
        let adapter = self.adapter.take().ok_or(Failure::Infra(Drift))?;
        if offering != &self.offering {
            return Err(Failure::Infra(Drift));
        }
        // Materialization can outlast an intervening stop request.
        if runtime::pending_stop(&self.paths) || self.group.stop_requested() {
            return Err(Failure::Infra(Transient));
        }
        Ok(adapter)
    }
}

impl Adapter for Bound {
    fn workspace(&self, offering: &Offering) -> Result<Workspace, WorkerFailure> {
        if offering != &self.offering {
            return Err(Drift);
        }
        self.adapter.as_ref().ok_or(Drift)?.workspace(offering)
    }

    fn project(&self, workdir: &Path) -> Project {
        let adapter = self.adapter.as_ref();
        adapter.map(|a| a.project(workdir)).unwrap_or_default()
    }

    fn watch(&mut self, watch: &Arc<Watch>) {
        self.group.watch(watch);
    }

    fn invoke(&mut self, request: Request<'_>) -> Result<Response, Failure> {
        self.take(request.offering)?.invoke(request)
    }

    fn invoke_verifier(&mut self, request: Request<'_>) -> Result<Response, Failure> {
        self.take(request.offering)?.invoke_verifier(request)
    }

    fn invoke_plan(&mut self, request: Request<'_>, schema: &str) -> Result<Response, Failure> {
        self.take(request.offering)?.invoke_plan(request, schema)
    }
}

struct Active {
    card_id: String,
    attempt_id: String,
    offering_id: String,
    harness: String,
    group: Arc<Group>,
    thread: JoinHandle<WorkResult>,
}

/// Measurements are tied to one pending claim. A missing registration
/// (e.g. while materializing or taking the snapshot) is not a zero reading.
pub struct Sample<'a> {
    pub card_id: &'a str,
    pub attempt_id: &'a str,
    pub bytes: Option<u64>,
}

impl Sample<'_> {
    /// Use the manager's admitted peak. With no reading keep the entire reservation
    /// outstanding. On Linux the reading is the group's resident memory, for a worker here
    /// has no cgroup of its own.
    #[must_use]
    pub fn reservation(&self, expected_peak: i64) -> orch_engine::admission::Reservation {
        orch_engine::admission::Reservation {
            attempt_id: self.attempt_id.to_owned(),
            expected_peak,
            current: self
                .bytes
                .and_then(|bytes| i64::try_from(bytes).ok())
                .unwrap_or(0),
            memory_max: None,
        }
    }
}

/// One installation's resident worker bindings and running turns.
pub struct ManagedPool {
    bindings: Bindings,
    running: InFlight,
}

impl ManagedPool {
    #[must_use]
    pub fn new(paths: &StatePaths) -> Self {
        Self::with_bindings(paths, Bindings::managed())
    }

    #[must_use]
    pub fn with_bindings(paths: &StatePaths, bindings: Bindings) -> Self {
        Self {
            bindings,
            running: InFlight::new(paths),
        }
    }
}

impl Pool for ManagedPool {
    type Bound = Bound;

    fn bind(&mut self, card: &str, offering: &Offering) -> Result<Option<Bound>, WorkerFailure> {
        self.bindings.bind(&self.running.paths, card, offering)
    }

    fn start(&mut self, bound: Bound, claim: Arc<Claim>) -> Result<(), WorkerFailure> {
        self.running.start(bound, claim, Claim::work)
    }

    fn try_join(&mut self) -> Option<Completion> {
        self.running.try_join()
    }

    fn spawned(&mut self) -> Vec<(String, i64)> {
        self.running.spawned()
    }

    fn initialized(&mut self) -> Vec<String> {
        self.running.initialized()
    }

    fn heard(&mut self) -> Vec<(String, Output)> {
        self.running.heard()
    }

    fn cancel(&mut self, attempt_id: &str) {
        self.running.cancel(attempt_id);
    }

    fn measurements(&self) -> Vec<(String, i64)> {
        self.running
            .samples()
            .into_iter()
            .filter_map(|sample| {
                // The engine retains the admitted peak. Report only current
                // footprints so missing evidence leaves that peak reserved.
                let r = sample.reservation(0);
                (r.current > 0).then_some((r.attempt_id, r.current))
            })
            .collect()
    }
}

/// One instance per manager lock. Start each job as admission permits, poll
/// completions on the manager thread, and drain before unlocking. Dropping
/// stops each worker's group first and then joins, even during unwinding, so
/// a worker cannot outlive its supervisor.
pub struct InFlight {
    paths: StatePaths,
    active: Vec<Active>,
    /// The last output of joined workers, for the next [`Self::heard`].
    last: Vec<(String, Output)>,
}

impl InFlight {
    #[must_use]
    pub fn new(paths: &StatePaths) -> Self {
        Self {
            paths: paths.clone(),
            active: Vec::new(),
            last: Vec::new(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.active.is_empty()
    }

    /// Share a frozen owned claim with the manager. The view borrows its
    /// fields, including the canonical repository and the card snapshot.
    /// The manager keeps its Arc to finish the attempt or handle spawn errors.
    pub fn start<T: Send + Sync + 'static>(
        &mut self,
        bound: Bound,
        job: Arc<T>,
        view: fn(&T) -> Work<'_>,
    ) -> Result<(), WorkerFailure> {
        let work = view(&job);
        if work.card.id != bound.card || work.offering != &bound.offering {
            return Err(Drift);
        }
        let attempt = work.attempt_id.to_owned();
        let worktrees = self.paths.root.join("worktrees");
        self.launch(bound, &attempt, move |adapter, id| {
            let work = view(&job);
            if work.card.id != adapter.card
                || work.offering != &adapter.offering
                || work.attempt_id != id
            {
                return WorkResult::Infra(Drift);
            }
            CliWorker { adapter, worktrees }.run(work)
        })
    }

    fn launch(
        &mut self,
        bound: Bound,
        attempt_id: &str,
        run: impl FnOnce(Bound, &str) -> WorkResult + Send + 'static,
    ) -> Result<(), WorkerFailure> {
        if bound.paths != self.paths || check_attempt_id(attempt_id).is_err() {
            return Err(Drift);
        }
        if runtime::pending_stop(&self.paths)
            || self
                .active
                .iter()
                .any(|a| a.card_id == bound.card || a.attempt_id == attempt_id)
        {
            return Err(Transient);
        }
        let card_id = bound.card.clone();
        let offering_id = bound.offering.id.clone();
        let harness = bound.offering.harness.clone();
        let group = Arc::clone(&bound.group);
        let id = attempt_id.to_owned();
        let thread = Builder::new()
            .name("orch-worker".into())
            .spawn(move || run(bound, &id))
            .map_err(|_| Transient)?;
        self.active.push(Active {
            card_id,
            attempt_id: attempt_id.to_owned(),
            offering_id,
            harness,
            group,
            thread,
        });
        Ok(())
    }

    /// Sample all trees together, including children. No database query,
    /// process-name lookup or per-worker polling threads are needed.
    #[must_use]
    pub fn samples(&self) -> Vec<Sample<'_>> {
        let keys: Vec<_> = self
            .active
            .iter()
            .map(|a| {
                (
                    a.card_id.as_str(),
                    a.attempt_id.as_str(),
                    a.harness.as_str(),
                )
            })
            .collect();
        let bytes = orch_client::local::registered_memory(&self.paths.root, &keys);
        keys.into_iter()
            .zip(bytes)
            .map(|((card_id, attempt_id, _), bytes)| Sample {
                card_id,
                attempt_id,
                bytes,
            })
            .collect()
    }

    /// Each started worker's process group, once, for orphan cleanup (§7.3).
    pub fn spawned(&mut self) -> Vec<(String, i64)> {
        self.active
            .iter()
            .filter_map(|a| Some((a.attempt_id.clone(), a.group.take_spawned()?)))
            .collect()
    }

    /// Each worker whose turn started and passed its init check, once, so the
    /// admission gate (§17.3) can settle 30 s later instead of waiting out its
    /// 2 minutes (schedule._on_attempt_init). Claude and agy turns are marked
    /// once their stream's init event passed the adapter's check; a refused or
    /// missing init never marks them. Codex's first event, `thread.started`,
    /// carries only a thread id, which the live launcher validates; no init
    /// check runs on it in this path, so a Codex turn is marked when its leader
    /// enters the group, after the launcher checked the pin, the settings and
    /// the login. Every leader's group still comes at spawn ([`Self::spawned`]).
    pub fn initialized(&mut self) -> Vec<String> {
        self.active
            .iter()
            .filter(|a| a.group.take_initialized())
            .map(|a| a.attempt_id.clone())
            .collect()
    }

    /// What the CLIs printed since the last call, in each attempt's order.
    pub fn heard(&mut self) -> Vec<(String, Output)> {
        let mut heard = std::mem::take(&mut self.last);
        for active in &self.active {
            heard.extend(told(active));
        }
        heard
    }

    /// End this attempt's worker with the reference's stop sequence. The
    /// completion still arrives through [`Self::try_join`].
    pub fn cancel(&mut self, attempt_id: &str) {
        if let Some(active) = self.active.iter().find(|a| a.attempt_id == attempt_id) {
            active.group.stop();
        }
    }

    /// A slow first worker cannot prevent collection of another worker.
    pub fn try_join(&mut self) -> Option<Completion> {
        let done = self
            .active
            .iter()
            .position(|entry| entry.thread.is_finished())?;
        let active = self.active.swap_remove(done);
        self.last.extend(told(&active));
        Some(Completion {
            card_id: active.card_id,
            attempt_id: active.attempt_id,
            offering_id: active.offering_id,
            result: active.thread.join().unwrap_or(WorkResult::Infra(Transient)),
        })
    }
}

fn told(active: &Active) -> impl Iterator<Item = (String, Output)> {
    let id = active.attempt_id.clone();
    let outputs = active.group.outbox().take().into_iter();
    outputs.map(move |output| (id.clone(), output))
}

impl Drop for InFlight {
    fn drop(&mut self) {
        // Workers still run here only when the supervisor ends early (a panic
        // or an early return). End them all first (SIGINT and its 30 s grace,
        // then SIGTERM and its 10 s grace, then SIGKILL) so the join does not
        // wait out whole turns while the installation lock is still held. The
        // stops run side by side: a turn that ignores SIGINT and SIGTERM holds
        // the drop for about 40 s, not until it ends.
        for active in &self.active {
            active.group.stop();
        }
        for active in self.active.drain(..) {
            let _ = active.thread.join();
        }
    }
}

#[cfg(test)]
mod tests;
