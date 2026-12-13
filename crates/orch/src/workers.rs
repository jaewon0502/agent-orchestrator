//! Manager-side composition for pre-admitted R1 turns. Only the manager
//! selects routes, claims attempts, budgets memory and persists outcomes.
//! No database connection or manager lock crosses the thread boundary.

use std::sync::Arc;
use std::thread::{Builder, JoinHandle};

use orch_adapter_codex::CodexAdapter;
use orch_engine::gitops::check_attempt_id;
use orch_engine::manager::claim::Claim;
use orch_engine::manager::cli::{Adapter, CliWorker, Failure, Request, Response, Workspace};
use orch_engine::manager::ports::{Work, WorkResult, Worker, WorkerFailure};
pub use orch_engine::manager::resident::Completion;
use orch_engine::manager::resident::Pool;
use orch_engine::manager::turn::{Google, Login, Subscription, google_seats};
use orch_engine::manager::{pinned, runtime};
use orch_engine::router::Offering;
use orch_engine::state::StatePaths;

use crate::codex::Codex;
use WorkerFailure::{Drift, LoginRequired, Transient};

/// A busy seat defers a claim. Missing implementations and invalid pins are
/// errors. A factory never launches a process just to check capacity.
pub type BindingResult = Result<Option<Box<dyn Adapter + Send>>, WorkerFailure>;
pub type Factory = fn(&StatePaths, &str, &Offering) -> BindingResult;

/// Only trusted executable code supplies factories. Neither worker output nor
/// configuration can nominate a binary, a factory, or an alternate account.
pub struct Bindings {
    pub claude: Option<Factory>,
    pub agy: Option<Factory>,
    pub codex: Option<Factory>,
}

fn codex(paths: &StatePaths, card: &str, offering: &Offering) -> BindingResult {
    let homes = runtime::codex_homes(paths).map_err(|_| LoginRequired)?;
    let exe = pinned::resolve(paths, &CodexAdapter)?;
    let worker = Codex::new(&exe, offering, &homes)?.with_monitor(&paths.root, card);
    Ok(worker.try_reserve_home()?.map(|w| Box::new(w) as _))
}

fn account() -> Result<std::path::PathBuf, WorkerFailure> {
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .filter(|home| home.is_absolute())
        .ok_or(LoginRequired)
}

fn claude(paths: &StatePaths, card: &str, offering: &Offering) -> BindingResult {
    Ok(Subscription::bind(
        paths,
        card,
        offering,
        orch_adapter_claude::ClaudeAdapter,
        &account()?,
        Login::Claude,
        orch_client::local::observe_agent,
    )?
    .map(|worker| Box::new(worker) as _))
}

fn agy(paths: &StatePaths, card: &str, offering: &Offering) -> BindingResult {
    let login = Login::Google {
        slots: google_seats(paths)?,
        adapter: Google {
            prepare: orch_adapter_agy::prepare_home,
            finish: orch_adapter_agy::finish_home,
            usage_ready: orch_adapter_agy::usage_ready,
            usage_auth_error: orch_adapter_agy::usage_auth_error,
            quota_headroom: orch_adapter_agy::quota_headroom,
        },
    };
    Ok(Subscription::bind(
        paths,
        card,
        offering,
        orch_adapter_agy::AgyAdapter,
        &account()?,
        login,
        orch_client::local::observe_agent,
    )?
    .map(|worker| Box::new(worker) as _))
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
        Ok(factory(paths, card, o)?.map(|adapter| Bound {
            paths: paths.clone(),
            card: card.to_owned(),
            offering: o.clone(),
            adapter: Some(adapter),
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
}

impl Bound {
    fn take(&mut self, offering: &Offering) -> Result<Box<dyn Adapter + Send>, Failure> {
        let adapter = self.adapter.take().ok_or(Failure::Infra(Drift))?;
        if offering != &self.offering {
            return Err(Failure::Infra(Drift));
        }
        // Materialization can outlast an intervening stop request.
        if runtime::pending_stop(&self.paths) {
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

    fn invoke(&mut self, request: Request<'_>) -> Result<Response, Failure> {
        self.take(request.offering)?.invoke(request)
    }

    fn invoke_verifier(&mut self, request: Request<'_>) -> Result<Response, Failure> {
        self.take(request.offering)?.invoke_verifier(request)
    }
}

struct Active {
    card_id: String,
    attempt_id: String,
    offering_id: String,
    harness: String,
    thread: JoinHandle<WorkResult>,
}

/// Measurements are tied to one pending claim. A missing registration
/// (e.g. while materializing or taking the snapshot) is not a zero reading.
pub struct Sample<'a> {
    pub card_id: &'a str,
    pub attempt_id: &'a str,
    pub bytes: Option<u64>,
}

#[cfg(target_os = "macos")]
impl Sample<'_> {
    /// Use the manager's admitted peak. With no footprint evidence keep
    /// the entire reservation outstanding. Linux RSS is not cgroup usage.
    #[must_use]
    pub fn mac_reservation(&self, expected_peak: i64) -> orch_engine::admission::Reservation {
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

    #[cfg(target_os = "macos")]
    fn measurements(&self) -> Vec<(String, i64)> {
        self.running
            .samples()
            .into_iter()
            .filter_map(|sample| {
                // The engine retains the admitted peak. Report only current
                // footprints so missing evidence leaves that peak reserved.
                let r = sample.mac_reservation(0);
                (r.current > 0).then_some((r.attempt_id, r.current))
            })
            .collect()
    }
}

/// One instance per manager lock. Start each job as admission permits, poll
/// completions on the manager thread, and drain before unlocking. Dropping
/// joins even during unwinding so a worker cannot outlive its supervisor.
pub struct InFlight {
    paths: StatePaths,
    active: Vec<Active>,
}

impl InFlight {
    #[must_use]
    pub fn new(paths: &StatePaths) -> Self {
        Self {
            paths: paths.clone(),
            active: Vec::new(),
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

    /// A slow first worker cannot prevent collection of another worker.
    pub fn try_join(&mut self) -> Option<Completion> {
        let done = self
            .active
            .iter()
            .position(|entry| entry.thread.is_finished())?;
        let active = self.active.swap_remove(done);
        Some(Completion {
            card_id: active.card_id,
            attempt_id: active.attempt_id,
            offering_id: active.offering_id,
            result: active.thread.join().unwrap_or(WorkResult::Infra(Transient)),
        })
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        for active in self.active.drain(..) {
            let _ = active.thread.join();
        }
    }
}

#[cfg(test)]
mod tests;
