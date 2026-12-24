//! The manager works through screens 0 to 3 by itself (DESIGN.md §25.1-§25.4): the questions,
//! the design, the preparation, the cards and the launch. A person answers, confirms or
//! changes; everything between is a step here.
//!
//! The model calls are read-only (R0) and run one at a time on a thread of their own, so the
//! manager goes on answering people and collecting workers. Their answers are data: the engine
//! assembles the design and the card file, and checks both before a screen shows them.

mod brief;
mod draft;
mod prompt;

pub(super) use brief::{BRIEF_MAX, goal_brief};

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use orch_contract::{
    ActionKind, ApprovalMode, Blueprint, BlueprintRef, FolderInfo, GoalPhase, LimitSafety,
    MessageKey, MessageRef, PackageChange, Phase0Session, PlanPreview, PlaybookKind,
    PrepareProgress, PrepareStep, ProofBundle, Scalar, StepStatus, Violation,
};
use orch_store::write::kv_set;
use orch_store::{Connection, read, v4, work};
use serde_json::json;

use super::applied;
use super::blind::{Snapshot, refusal};
use super::cli::{Failure, Request, Response, Usage, Workspace};
use super::codec;
use super::engine::{Engine, Error, Result};
use super::envcache::{Cache, Failure as NotInstalled, Installer, Project, Recipe, Written};
use super::ports::{Clock, WorkerFailure};
use super::worker_status::MissingDependency;
use crate::cards::IntakeError;
use crate::gitops::Canonical;
use crate::model::{CardKind, CardSpec};
use crate::phase0::blueprint::{
    BlueprintError, ConfirmBlueprintOutcome, confirm_blueprint, load_blueprint, save_blueprint,
    validate_blueprint,
};
use crate::phase0::drive::{self, COUNTDOWN_S, Drive, Step};
use crate::phase0::folder::{self, FolderGuard};
use crate::phase0::gate;
use crate::phase0::proof::metric::Datasets;
use crate::phase0::proof::{ProofSelector, load_bundle};
use crate::phase0::seed::{self, SeedError, SeedRequest, initial_steps, prepare_seed_in, set_step};
use crate::phase0::session::{self, LaunchMode, SessionError};
use crate::router::{Offering, same_model};
use crate::stacks::{Stack, Tools};
use crate::state::StatePaths;
use crate::uxview::EngineFacts;

/// Answers of one step the engine refuses before it stops asking (§25.1, §25.2: a second one).
const DRAFT_TRIES: u32 = 2;
/// Card files the engine refuses before a person is asked (§25.4).
const PLAN_ROUNDS: u32 = 3;
const CALL_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// How long a route that failed is left out, and how long a goal waits after any failure.
const ROUTE_REST_S: f64 = 900.0;
const RETRY_S: f64 = 60.0;
/// Failed readings of the person's repository before the goal goes on to where a person sees it.
const SOURCE_TRIES: u32 = 3;

/// One read-only model call.
pub struct PlanCall {
    git: Arc<Canonical>,
    /// The tree the model reads; none for a new project.
    tree: Option<String>,
    pub goal_id: String,
    pub offering: Offering,
    /// The JSON schema of the answer.
    pub schema: String,
    prompt: String,
    cancel: Arc<AtomicBool>,
}

impl PlanCall {
    /// Nobody waits for the answer any more: end the CLI.
    #[must_use]
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// What a call gave: the answer's text, and the usage whenever the CLI reported one (§12).
pub struct PlanReply {
    pub answer: std::result::Result<String, WorkerFailure>,
    pub usage: Option<Usage>,
}

/// Runs a [`PlanCall`] on the offering it names, never on another account. It is called on a
/// thread the manager joins before it lets its lock go.
pub trait Planner: Send {
    fn plan(&mut self, call: &PlanCall) -> PlanReply;
}

/// Run `call` through one read-only adapter turn over a private copy of its tree. No text of
/// the model is in an error.
pub fn run_measured(
    call: &PlanCall,
    workspace: &Workspace,
    invoke: impl FnOnce(Request<'_>, &str) -> std::result::Result<Response, Failure>,
) -> PlanReply {
    let mut usage = None;
    let answer = run(call, workspace, |request, schema| {
        let reply = invoke(request, schema);
        usage = match &reply {
            Ok(response) => Some(response.usage.clone()),
            Err(Failure::Spent(_, spent)) => Some(spent.clone()),
            Err(_) => None,
        };
        reply
    });
    PlanReply { answer, usage }
}

fn run(
    call: &PlanCall,
    workspace: &Workspace,
    invoke: impl FnOnce(Request<'_>, &str) -> std::result::Result<Response, Failure>,
) -> std::result::Result<String, WorkerFailure> {
    let snapshot = Snapshot::of_tree(&call.git, call.tree.as_deref(), "plan-", workspace)?;
    let before = snapshot
        .fingerprint(true)
        .map_err(|_| WorkerFailure::Transient)?;
    let reply = invoke(
        Request {
            workdir: snapshot.path(),
            offering: &call.offering,
            effort: call.offering.effort.as_deref(),
            prompt: &call.prompt,
            write_deny: &[],
            project: &Project::default(),
            timeout: CALL_TIMEOUT,
        },
        &call.schema,
    );
    if snapshot
        .fingerprint(false)
        .map_err(|_| WorkerFailure::Drift)?
        != before
    {
        return Err(WorkerFailure::Drift);
    }
    let response = reply.map_err(refusal)?;
    if response
        .usage
        .served_model
        .as_deref()
        .is_some_and(|m| !same_model(m, &call.offering.model))
    {
        return Err(WorkerFailure::Drift);
    }
    Ok(response.message)
}

/// No reply when the person's repository could not be read, and no model was asked.
type Reply = (Box<dyn Planner>, Option<PlanReply>);

struct Task {
    goal_id: String,
    step: Step,
    /// What the answer is for ([`stamp`]). An answer to anything older is dropped.
    stamp: String,
    offering: Offering,
    cancel: Arc<AtomicBool>,
    started: Instant,
    /// The newest event when the call started.
    since: i64,
    thread: JoinHandle<Reply>,
}

/// An installation of the packages of a project that is being prepared (§25.3, step 3).
struct Installation {
    cancel: Arc<AtomicBool>,
    /// Nothing when it was stopped.
    thread: JoinHandle<Option<Installed>>,
}

/// What a preparation adds to the packages of the project.
#[derive(Clone, PartialEq)]
struct Wanted {
    stack: Stack,
    /// The packages of the design.
    packages: Vec<MissingDependency>,
    /// The first goal of a repository chooses its test runner.
    first: bool,
}

impl Wanted {
    fn of(stack: Stack, bp: &Blueprint, first: bool) -> Self {
        let packages = &bp.contracts.environment.packages;
        Self {
            stack,
            packages: packages
                .iter()
                .filter(|p| p.source == draft::FROM_DESIGN)
                .map(draft::added)
                .collect(),
            first,
        }
    }

    /// The packages to add to the project in `folder`.
    fn missing(&self, folder: &Path) -> Vec<MissingDependency> {
        let mut missing = self.packages.clone();
        if self.first && self.stack.lacks_runner(folder) {
            missing.push(MissingDependency {
                ecosystem: self.stack.ecosystem(),
                name: self.stack.runner().to_owned(),
                version_spec: None,
                change: PackageChange::Add,
                reason: String::new(),
            });
        }
        missing
    }
}

/// How an installation went.
struct Installed {
    wanted: Wanted,
    /// The dependency files that differ with them, for the seed commit.
    files: Written,
    /// What the project is installed from, these files included.
    recipes: Vec<Recipe>,
    result: std::result::Result<(), (&'static str, NotInstalled)>,
}

impl Installation {
    fn start(cx: &Context<'_>, wanted: Wanted, dir: &Path) -> std::io::Result<Self> {
        let tmp = tempfile::tempdir()?;
        let folder = tmp.path().join("project");
        std::fs::rename(dir, &folder)?;
        let cancel = Arc::new(AtomicBool::new(false));
        let (paths, python) = (cx.paths.clone(), cx.python.to_owned());
        let (tools, stop) = (cx.tools.clone(), Arc::clone(&cancel));
        let stack = wanted.stack;
        let run = move || {
            let _tmp = tmp;
            let mut done = Installed {
                recipes: Recipe::all(&folder),
                files: Vec::new(),
                result: Ok(()),
                wanted,
            };
            let manager = || {
                Installer::keeps(stack.ecosystem(), &folder).map_or(stack.runner(), Installer::name)
            };
            let Ok(local) = super::runtime::runner(&paths, &python, Vec::new()) else {
                done.result = Err((manager(), NotInstalled { log: Vec::new() }));
                return Some(done);
            };
            let local = local.with_tools(tools);
            let stopped = || stop.load(Ordering::Relaxed) || local.interrupted();
            Cache::of(&paths).forget_failures();
            let mut files = BTreeMap::new();
            for asked in done.wanted.missing(&folder) {
                match local.change(&asked, &folder, &stopped) {
                    Ok((_, written)) => files.extend(written),
                    Err(failure) => {
                        done.result = Err((manager(), failure));
                        return (!stopped()).then_some(done);
                    }
                }
            }
            if !files.is_empty() {
                done.files = files.into_iter().collect();
                done.recipes = Recipe::all(&folder);
            }
            for recipe in &done.recipes {
                let made = local.install(recipe, &folder, &stopped);
                // Another language of the project does without: no check needs its packages.
                if let Err(failure) = made
                    && recipe.installer().serves(stack)
                {
                    done.result = Err((recipe.installer().name(), failure));
                }
            }
            (!stopped()).then_some(done)
        };
        let thread = std::thread::Builder::new()
            .name("orch-packages".to_owned())
            .spawn(run)?;
        Ok(Self { cancel, thread })
    }
}

/// The manager's planner and what it works on. Empty until one is connected: a manager
/// without a planner leaves screens 0 to 3 to the person, as before.
#[derive(Default)]
pub(super) struct Planning {
    planner: Option<Box<dyn Planner>>,
    task: Option<Task>,
    installing: Option<Installation>,
    /// The last installation, until the preparation goes on with it.
    installed: Option<Installed>,
    connected: bool,
    /// When a goal may be tried again after a failure that was not its own.
    retry_at: BTreeMap<String, f64>,
    /// How often in a row the person's repository could not be read, by goal.
    unread: BTreeMap<String, u32>,
    /// Routes left out for a while, by offering.
    resting: BTreeMap<String, f64>,
}

/// What the steps use of the resident.
pub(super) struct Context<'a> {
    pub git: &'a Arc<Canonical>,
    pub paths: &'a StatePaths,
    pub repo: &'a str,
    pub python: &'a Path,
    /// Where the test runners other than pytest are looked for.
    pub tools: &'a Tools,
    pub guard: &'a FolderGuard,
    pub clock: &'a dyn Clock,
    /// Whether a screen holds the lease: without one only Auto goes on by itself (§24.3).
    pub watched: bool,
    /// Whether an undo runs its checks, for the main there is now: nothing else moves main.
    pub undoing: bool,
    pub facts: Option<&'a EngineFacts>,
}

/// One goal in screens 0 to 3.
struct Goal {
    session: Phase0Session,
    blueprint: Option<Blueprint>,
}

impl Drop for Planning {
    fn drop(&mut self) {
        // The lock goes after this: no CLI of ours may outlive it.
        if let Some(task) = self.task.take() {
            task.cancel.store(true, Ordering::Relaxed);
            let _ = task.thread.join();
        }
        if let Some(running) = self.installing.take() {
            running.cancel.store(true, Ordering::Relaxed);
            let _ = running.thread.join();
        }
    }
}

impl Planning {
    pub(super) fn connect(&mut self, planner: Box<dyn Planner>) {
        self.planner = Some(planner);
        self.connected = true;
    }

    pub(super) fn busy(&self) -> bool {
        self.task.is_some() || self.installing.is_some()
    }

    /// End the running call; [`Self::collect`] still joins it.
    pub(super) fn cancel(&self) {
        if let Some(task) = &self.task {
            task.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(running) = &self.installing {
            running.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Take the finished call's answer, if one finished.
    pub(super) fn collect(&mut self, conn: &mut Connection, cx: &Context<'_>) -> Result<bool> {
        let installed = self.collect_packages();
        if !self.task.as_ref().is_some_and(|t| t.thread.is_finished()) {
            // A call whose goal went away or changed is paid for nothing: end it.
            if let Some(task) = &self.task
                && !task.cancel.load(Ordering::Relaxed)
                && current(conn, &task.goal_id, task.step)?.is_none_or(|s| s != task.stamp)
            {
                task.cancel.store(true, Ordering::Relaxed);
            }
            return Ok(installed);
        }
        let Some(task) = self.task.take() else {
            return Ok(installed);
        };
        let elapsed = task.started.elapsed().as_secs_f64();
        let Ok((planner, reply)) = task.thread.join() else {
            // A planner that panicked is gone with its thread.
            return Err(Error::Invalid("the planning thread failed"));
        };
        self.planner = Some(planner);
        let now = cx.clock.now();
        if let Some(usage) = reply
            .as_ref()
            .and_then(|r| r.usage.as_ref())
            .and_then(Usage::ledger)
        {
            let row = work::LedgerRow {
                attempt_id: None,
                offering_id: &task.offering.id,
                usage,
                duration_s: Some(elapsed),
            };
            orch_store::write(conn, |tx| {
                let id = work::ledger_append(tx, &row, now)?;
                v4::set_ledger_role_tag(tx, id, Some("plan")).map(|_| ())
            })?;
        }
        if task.cancel.load(Ordering::Relaxed)
            || current(conn, &task.goal_id, task.step)?.is_none_or(|s| s != task.stamp)
        {
            return Ok(true);
        }
        let Some(reply) = reply else {
            self.unreadable_source(conn, cx, &task.goal_id, task.step, now)?;
            return Ok(true);
        };
        self.unread.remove(&task.goal_id);
        let answer = match reply.answer {
            Ok(answer) => answer,
            // The stop ended the call, and a person lifted it before this step.
            Err(_) if crate::control::full_stop_since(conn, task.since)? => return Ok(true),
            Err(failure) => {
                self.failed(conn, &task.goal_id, &task.offering, failure, now)?;
                return Ok(true);
            }
        };
        let Some(goal) = load(conn, &task.goal_id)? else {
            return Ok(true);
        };
        match task.step {
            Step::Questions => take_questions(conn, &goal, &answer, now)?,
            Step::Blueprint => take_blueprint(conn, cx, &goal, &answer, now)?,
            Step::Cards => take_cards(conn, cx, &goal, &answer, now)?,
            Step::Fix => take_fix(conn, cx, &goal, &answer, now)?,
        }
        Ok(true)
    }

    /// A call that gave no answer is no fault of the goal: rest the route and try again.
    fn failed(
        &mut self,
        conn: &mut Connection,
        goal_id: &str,
        used: &Offering,
        failure: WorkerFailure,
        now: f64,
    ) -> Result<()> {
        self.retry_at.insert(goal_id.to_owned(), now + RETRY_S);
        match failure {
            WorkerFailure::LimitReached
            | WorkerFailure::LimitUntil(_)
            | WorkerFailure::BillingBlocked
            | WorkerFailure::ModelUnavailable => {
                let workers = applied::routes(conn, "plan")
                    .map(|c| c.workers)
                    .unwrap_or_default();
                orch_store::write(conn, |tx| {
                    failure.apply_route(tx, used, workers.iter(), now)
                })?;
            }
            WorkerFailure::Transient | WorkerFailure::NotStarted => {}
            // As for a verifier: the failure may repeat, but says nothing about the workers
            // on the same route.
            _ => {
                self.resting.insert(used.id.clone(), now + ROUTE_REST_S);
            }
        }
        blocked(conn, "planning call failed", now)
    }

    /// The person's repository could not be read and there is no `main` to plan from. Try it
    /// again a few times. After that the goal goes on without a model, by the engine's plain
    /// design, to the preparation: that needs the same commit and shows which step fails.
    fn unreadable_source(
        &mut self,
        conn: &mut Connection,
        cx: &Context<'_>,
        goal_id: &str,
        step: Step,
        now: f64,
    ) -> Result<()> {
        blocked(conn, "the repository could not be read", now)?;
        let tries = self.unread.entry(goal_id.to_owned()).or_default();
        *tries += 1;
        if *tries < SOURCE_TRIES {
            self.retry_at.insert(goal_id.to_owned(), now + RETRY_S);
            return Ok(());
        }
        if step == Step::Questions {
            session::set_questions(conn, goal_id, Vec::new(), now).map_err(refused)?;
            return forget(conn, goal_id);
        }
        let Some(goal) = load(conn, goal_id)? else {
            return Ok(());
        };
        let base = base(conn, cx, &goal, now)?;
        stand_in(conn, &goal, &base)
    }

    /// Take every goal in screens 0 to 3 one step further where nothing waits for a person.
    pub(super) fn advance(&mut self, conn: &mut Connection, cx: &Context<'_>) -> Result<bool> {
        if !self.connected || orch_store::user_version(conn)? < 4 {
            return Ok(false);
        }
        let now = cx.clock.now();
        self.retry_at.retain(|_, at| *at > now);
        self.resting.retain(|_, at| *at > now);
        let mut ids = Vec::new();
        for s in session::list_active_sessions(conn, |_| None).map_err(refused)? {
            if read::get_goal(conn, &s.goal_id)?.is_some_and(|g| g.repo_id == cx.repo) {
                ids.push(s.goal_id);
            }
        }
        let mut changed = false;
        for id in ids {
            let Some(goal) = load(conn, &id)? else {
                continue;
            };
            changed |= self.step(conn, cx, &goal, now)?;
        }
        for id in gate::running_goals(conn, cx.repo)? {
            if drive::load(conn, &id, Step::Fix)?.ask.is_none() {
                continue;
            }
            let Some(goal) = load(conn, &id)? else {
                continue;
            };
            changed |= self.call(conn, cx, &goal, Step::Fix, now)?;
        }
        Ok(changed)
    }

    fn step(
        &mut self,
        conn: &mut Connection,
        cx: &Context<'_>,
        goal: &Goal,
        now: f64,
    ) -> Result<bool> {
        let s = &goal.session;
        match s.phase {
            // Screen 0 is open and nobody wrote a goal yet.
            GoalPhase::Intake if s.input_text.text.trim().is_empty() => Ok(false),
            GoalPhase::Intake => self.call(conn, cx, goal, Step::Questions, now),
            GoalPhase::Blueprint => {
                let state = drive::load(conn, &s.goal_id, Step::Blueprint)?;
                match &goal.blueprint {
                    Some(bp) if state.ask.is_none() && state.problems.is_empty() => {
                        // The engine's own stand-in is for a person to read (§25.2).
                        if s.approval_mode != ApprovalMode::Auto || state.tries >= DRAFT_TRIES {
                            return Ok(false);
                        }
                        confirm_in_time(conn, s, bp, now)
                    }
                    _ => self.call(conn, cx, goal, Step::Blueprint, now),
                }
            }
            GoalPhase::Preparing if self.waiting(&s.goal_id) => Ok(false),
            GoalPhase::Preparing => self.prepare(conn, cx, goal, now),
            GoalPhase::Planning if s.failure.is_none() => {
                self.call(conn, cx, goal, Step::Cards, now)
            }
            GoalPhase::Launching => launch_in_time(conn, cx, goal, now),
            _ => Ok(false),
        }
    }

    /// Screen 2 (§25.3): the seed commit and the baseline check.
    fn prepare(
        &mut self,
        conn: &mut Connection,
        cx: &Context<'_>,
        goal: &Goal,
        now: f64,
    ) -> Result<bool> {
        let s = &goal.session;
        // The next commit on main is made from the main this one, or an undo, leaves.
        if self.installing.is_some()
            || cx.undoing
            || !work::get_committing(conn, Some(cx.repo))?.is_empty()
        {
            return Ok(false);
        }
        let Some(bp) = goal.blueprint.as_ref().filter(|b| b.confirmed.is_some()) else {
            return Ok(false);
        };
        let repo = work::get_repo(conn, cx.repo)?.ok_or(Error::Invalid("unknown repository"))?;
        let stack = Stack::designed(bp);
        if !stacks(conn, cx, &s.folder)?.contains(&stack) {
            return refuse_unchecked(conn, &s.goal_id, now);
        }
        let first = super::runtime::full_test(conn, cx.repo)?.is_none();
        let wanted = Wanted::of(stack, bp, first);
        let done = self.installed.as_ref().filter(|i| i.wanted == wanted);
        let dependencies = done.map_or_else(Vec::new, |i| i.files.clone());
        let request = SeedRequest {
            repo_id: cx.repo,
            // A plain folder became a repository when the person chose `git_init` (§25.1).
            source_kind: match s.folder.kind {
                orch_contract::FolderKind::Plain => orch_contract::FolderKind::Git,
                kind => kind,
            },
            source_repo: Path::new(&repo.source_path),
            canonical_repo: Path::new(&repo.canonical_path),
            default_branch: &repo.default_branch,
            blueprint: bp,
            languages: &s.folder.languages,
            manifests: &s.folder.manifests,
            guard: cx.guard,
            dependencies: &dependencies,
        };
        let spec = &bp.contracts.verification;
        let environment = |dir: &Path| self.environment(cx, wanted, dir);
        let baseline = |dir: &Path| Ok(super::undo::run_seed_check(dir, spec));
        let progress = match prepare_seed_in(conn, &request, now, environment, baseline) {
            Ok(outcome) => {
                let progress = finished(outcome.progress);
                let key = format!("repo:{}:full_test", cx.repo);
                let known = read::kv_get(conn, &key)?.is_some();
                let mocks = &bp.contracts.environment.external_api_mocks;
                orch_store::write(conn, |tx| {
                    if !known {
                        let full = codec::criterion_value(&stack.full_test());
                        kv_set(tx, &key, &full, now)?;
                    }
                    crate::loopback::keep_mocks(tx, cx.repo, mocks, now)
                })?;
                session::update_prepare(conn, &s.goal_id, &progress, None, now).map_err(refused)?;
                return Ok(true);
            }
            Err(SeedError::Store(e)) => return Err(Error::Store(e)),
            Err(SeedError::Installing(progress)) => {
                session::update_prepare(conn, &s.goal_id, &progress, None, now).map_err(refused)?;
                return Ok(true);
            }
            Err(SeedError::EnvironmentFailed(progress) | SeedError::BaselineFailed(progress)) => {
                *progress
            }
            Err(error) => {
                let step = match error {
                    SeedError::InvalidSkeletonPath(_) => PrepareStep::SeedTree,
                    _ => PrepareStep::Canonical,
                };
                let mut steps = initial_steps();
                set_step(&mut steps, step, StepStatus::Failed);
                PrepareProgress {
                    steps,
                    failed_detail: None,
                    log_tail: Vec::new(),
                    skipped_detail: None,
                }
            }
        };
        session::update_prepare(
            conn,
            &s.goal_id,
            &progress,
            Some(&drive::prepare_menu()),
            now,
        )
        .map_err(refused)?;
        Ok(true)
    }

    /// The packages of the project in `dir`, a checkout of its own, and those the design adds
    /// to them. What is missing is installed on a thread, which takes the checkout with it
    /// (§24.2).
    fn environment(&mut self, cx: &Context<'_>, wanted: Wanted, dir: &Path) -> seed::Environment {
        let recipes = Recipe::all(dir);
        let own = wanted.missing(dir).is_empty();
        if recipes.is_empty() && own {
            return seed::Environment::Unneeded;
        }
        if let Some(done) = self.installed.take()
            && done.wanted == wanted
            && done.recipes == recipes
        {
            return match done.result {
                Ok(()) => seed::Environment::Ready,
                Err((manager, NotInstalled { log })) => seed::Environment::Failed { manager, log },
            };
        }
        let manager = wanted.stack.runner();
        match Installation::start(cx, wanted, dir) {
            Ok(running) => {
                self.installing = Some(running);
                seed::Environment::Installing
            }
            // The first check tries again.
            Err(_) if own => seed::Environment::Unneeded,
            Err(_) => seed::Environment::Failed {
                manager,
                log: Vec::new(),
            },
        }
    }

    /// Take the result of a finished installation.
    fn collect_packages(&mut self) -> bool {
        if !self
            .installing
            .as_ref()
            .is_some_and(|i| i.thread.is_finished())
        {
            return false;
        }
        if let Some(done) = self.installing.take()
            && let Ok(installed) = done.thread.join()
        {
            self.installed = installed;
        }
        true
    }

    fn waiting(&self, goal_id: &str) -> bool {
        self.retry_at.contains_key(goal_id)
    }

    /// Start the model call of `step`, when none runs and a route is free.
    fn call(
        &mut self,
        conn: &mut Connection,
        cx: &Context<'_>,
        goal: &Goal,
        step: Step,
        now: f64,
    ) -> Result<bool> {
        let s = &goal.session;
        if self.planner.is_none() || self.waiting(&s.goal_id) {
            return Ok(false);
        }
        let Some(stamp) = current(conn, &s.goal_id, step)? else {
            return Ok(false);
        };
        let state = drive::load(conn, &s.goal_id, step)?;
        let root = &cx.paths.root;
        let (schema, prompt) = match step {
            Step::Questions => (
                draft::questions_schema(),
                prompt::questions(s, root, draft::question_limit(s.approval_mode), &state),
            ),
            Step::Blueprint => {
                let playbook = goal_playbook(conn, goal)?.0;
                let stacks = design_stacks(conn, cx, &s.folder)?;
                let datasets = datasets(cx, playbook);
                let last = goal.blueprint.as_ref();
                let kind = playbook.as_str();
                (
                    draft::blueprint_schema(&stacks, &datasets),
                    prompt::design(s, root, kind, &stacks, &datasets, last, &state),
                )
            }
            Step::Cards => {
                let Some(bp) = &goal.blueprint else {
                    return Ok(false);
                };
                (draft::cards_schema(), prompt::cards(s, root, bp, &state))
            }
            Step::Fix => {
                let (Some(bp), Some(failed)) = (&goal.blueprint, failed_bundle(conn, &state)?)
                else {
                    // Nothing is left to repair.
                    forget(conn, &s.goal_id)?;
                    return Ok(true);
                };
                let slugs: Vec<String> = read::list_cards(
                    conn,
                    read::CardFilter {
                        goal_id: Some(&s.goal_id),
                        ..Default::default()
                    },
                )?
                .into_iter()
                .map(|c| c.slug)
                .collect();
                (
                    draft::cards_schema(),
                    prompt::fix(s, root, bp, &failed, &slugs, &state.problems),
                )
            }
        };
        let Some(offering) = self.route(conn, cx)? else {
            self.retry_at.insert(s.goal_id.clone(), now + RETRY_S);
            return Ok(false);
        };
        let cancel = Arc::new(AtomicBool::new(false));
        // The cards run on `main`, so they are planned from it.
        let source = match step {
            Step::Questions | Step::Blueprint => Source::to_read(conn, cx, s)?,
            Step::Cards | Step::Fix => None,
        };
        let mut call = PlanCall {
            git: Arc::clone(cx.git),
            tree: main_tree(cx.git),
            goal_id: s.goal_id.clone(),
            offering: offering.clone(),
            schema,
            prompt,
            cancel: Arc::clone(&cancel),
        };
        let since = crate::control::newest_event(conn)?;
        let Some(mut planner) = self.planner.take() else {
            return Ok(false);
        };
        let thread = std::thread::Builder::new()
            .name("orch-plan".to_owned())
            .spawn(move || {
                if let Some(source) = source {
                    // With a `main` already there the goal is planned from that, and the seed
                    // says what is wrong with the person's branch.
                    match source.tree(&call.git) {
                        Some(tree) => call.tree = Some(tree),
                        None if call.tree.is_none() => return (planner, None),
                        None => {}
                    }
                }
                let reply = planner.plan(&call);
                (planner, Some(reply))
            })
            .map_err(|_| Error::Invalid("cannot start the planning thread"))?;
        self.task = Some(Task {
            goal_id: s.goal_id.clone(),
            step,
            stamp,
            offering,
            cancel,
            started: Instant::now(),
            since,
            thread,
        });
        Ok(true)
    }

    fn route(&self, conn: &mut Connection, cx: &Context<'_>) -> Result<Option<Offering>> {
        let Ok(config) = applied::routes(conn, "plan") else {
            return Ok(None);
        };
        let mut engine = Engine::for_phase(conn, cx.repo, cx.git, &[], None, cx.clock);
        engine.refresh_routes()?;
        Ok(config
            .workers
            .into_iter()
            .find(|o| !self.resting.contains_key(&o.id) && engine.available(o)))
    }
}

// ----------------------------------------------------------------------------- the goal's state

fn refused(error: SessionError) -> Error {
    match error {
        SessionError::Store(e) => Error::Store(e),
        _ => Error::Invalid("a goal's screen state is not valid"),
    }
}

fn unreadable(error: BlueprintError) -> Error {
    match error {
        BlueprintError::Store(e) => Error::Store(e),
        BlueprintError::Invalid(m) => Error::Invalid(m),
    }
}

fn load(conn: &Connection, goal_id: &str) -> Result<Option<Goal>> {
    let blueprint = load_blueprint(conn, goal_id, None).map_err(unreadable)?;
    Ok(session::load_session(conn, goal_id, blueprint.clone())
        .map_err(refused)?
        .map(|session| Goal { session, blueprint }))
}

/// Names everything the answer of `step` depends on; `None` when the goal is not at that step.
fn current(conn: &Connection, goal_id: &str, step: Step) -> Result<Option<String>> {
    let phase = match step {
        Step::Questions => "intake",
        Step::Blueprint => "blueprint",
        Step::Cards => "planning",
        Step::Fix => "running",
    };
    let Some(meta) = v4::get_goal_v4_meta(conn, goal_id)?.filter(|m| m.phase == phase) else {
        return Ok(None);
    };
    // The last milestone fails its proofs after the goal's cards are all done.
    let open = |state: &str| state == "active" || (step == Step::Fix && state == "done");
    if read::get_goal(conn, goal_id)?.is_none_or(|g| !open(&g.state)) {
        return Ok(None);
    }
    let Some(row) = v4::get_phase0_session(conn, goal_id)? else {
        return Ok(None);
    };
    let blueprint = v4::latest_blueprint(conn, goal_id)?.map(|b| (b.version, b.hash));
    let state = drive::load(conn, goal_id, step)?;
    Ok(Some(
        json!([
            row.updated_at,
            meta.playbook,
            meta.approval_mode,
            blueprint,
            state
        ])
        .to_string(),
    ))
}

/// The person's repository, while no other goal's work goes onto the canonical `main`.
struct Source {
    folder: PathBuf,
    branch: String,
    guard: FolderGuard,
}

impl Source {
    /// Nothing for a new project, or while the merges of another goal go onto `main`.
    fn to_read(
        conn: &Connection,
        cx: &Context<'_>,
        session: &Phase0Session,
    ) -> Result<Option<Self>> {
        if session.folder.kind == orch_contract::FolderKind::Empty {
            return Ok(None);
        }
        let taken: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM goals WHERE repo_id = ?1 AND id != ?2 \
                 AND state = 'active' AND phase IN ('preparing', 'launching', 'running'))",
                [cx.repo, &session.goal_id],
                |r| r.get(0),
            )
            .map_err(orch_store::StoreError::from)?;
        if taken {
            return Ok(None);
        }
        let repo = work::get_repo(conn, cx.repo)?.ok_or(Error::Invalid("unknown repository"))?;
        let folder = PathBuf::from(repo.source_path);
        // A branch that is gone from a repository with commits is no new project.
        let holds_code = folder.join(".git").exists() && !folder::has_no_commit(&folder);
        Ok(holds_code.then(|| Self {
            folder,
            branch: repo.default_branch,
            guard: cx.guard.clone(),
        }))
    }

    /// What the goal is planned from. `main` stays where it is until the preparation.
    fn tree(&self, git: &Canonical) -> Option<String> {
        let commit =
            seed::planning_commit(&git.path, &self.folder, &self.branch, &self.guard).ok()?;
        git.tree_of(&commit).ok()
    }
}

fn main_tree(git: &Canonical) -> Option<String> {
    let main = git.rev_parse("refs/heads/main").ok()?;
    git.tree_of(&main).ok()
}

fn goal_playbook(
    conn: &Connection,
    goal: &Goal,
) -> Result<(orch_contract::PlaybookKind, MessageRef, bool)> {
    if let Some(bp) = &goal.blueprint {
        return Ok((bp.playbook, bp.playbook_reason.clone(), bp.playbook_auto));
    }
    let s = &goal.session;
    let picked = session::select_playbook(&s.input_text.text, &[], s.folder.kind, false, false);
    let stored = v4::get_goal_v4_meta(conn, &s.goal_id)?.and_then(|m| m.playbook);
    let kind = orch_contract::PlaybookKind::ALL
        .into_iter()
        .find(|k| stored.as_deref() == Some(k.as_str()))
        .unwrap_or(picked.playbook);
    Ok((kind, picked.reason, true))
}

/// Say in the log why no planning call gave an answer.
fn blocked(conn: &mut Connection, reason: &str, now: f64) -> Result<()> {
    orch_store::write(conn, |tx| {
        super::engine::event(
            tx,
            "admission_blocked",
            crate::events::Level::Warn,
            &[("host", "mac")],
            json!({"reasons": [reason]}),
            now,
        )
    })?;
    Ok(())
}

/// Remember that an answer was refused and why.
fn note(
    conn: &mut Connection,
    goal_id: &str,
    state: Drive,
    problems: Vec<String>,
    now: f64,
) -> Result<()> {
    let next = Drive {
        tries: state.tries + 1,
        problems,
        ..state
    };
    orch_store::write(conn, |tx| drive::save(tx, goal_id, &next, now))?;
    Ok(())
}

fn forget(conn: &mut Connection, goal_id: &str) -> Result<()> {
    orch_store::write(conn, |tx| drive::clear(tx, goal_id))?;
    Ok(())
}

fn malformed(why: &draft::Malformed) -> Vec<String> {
    vec![format!("the answer does not fit: {}", why.0)]
}

/// A card refusal as a repair hint: its code and place, and what the rule found. The planner's
/// own names and paths are all it can quote.
fn reason(e: &IntakeError) -> String {
    let card = e
        .slug
        .as_ref()
        .map_or_else(String::new, |s| format!(".{s}"));
    format!("{} at cards{card}: {:?}", e.code.as_str(), e.why)
}

/// A violation as a repair hint: its code and place.
fn hint(v: &Violation) -> String {
    format!("{} at {}", v.code, v.field_path)
}

// ------------------------------------------------------------------------------- the answers

fn take_questions(conn: &mut Connection, goal: &Goal, answer: &str, now: f64) -> Result<()> {
    let s = &goal.session;
    let questions = match draft::questions(answer, draft::question_limit(s.approval_mode)) {
        Ok(questions) if session::valid_questions(&questions) => questions,
        bad => {
            let state = drive::load(conn, &s.goal_id, Step::Questions)?;
            if state.tries + 1 < DRAFT_TRIES {
                let why = bad.err().unwrap_or(draft::Malformed("invalid questions"));
                return note(conn, &s.goal_id, state, malformed(&why), now);
            }
            // A goal can be designed without questions (§25.1).
            Vec::new()
        }
    };
    session::set_questions(conn, &s.goal_id, questions, now).map_err(refused)?;
    forget(conn, &s.goal_id)
}

/// What every design of `goal` starts from.
fn base<'a>(
    conn: &Connection,
    cx: &Context<'a>,
    goal: &'a Goal,
    now: f64,
) -> Result<draft::Base<'a>> {
    let (playbook, playbook_reason, playbook_auto) = goal_playbook(conn, goal)?;
    Ok(draft::Base {
        goal_id: &goal.session.goal_id,
        version: goal.blueprint.as_ref().map_or(1, |b| b.version + 1),
        approval_mode: goal.session.approval_mode,
        playbook,
        playbook_reason,
        playbook_auto,
        python: cx.python,
        stacks: design_stacks(conn, cx, &goal.session.folder)?,
        datasets: datasets(cx, playbook),
        now,
    })
}

/// What a metric of the design can be scored with (§8.7).
fn datasets(cx: &Context<'_>, playbook: PlaybookKind) -> Datasets {
    match playbook {
        PlaybookKind::Hillclimb => Datasets::of(cx.paths),
        _ => Datasets::default(),
    }
}

/// The screen needs a design to act on. A person changes the one they have, or the engine's
/// plain one; Auto does not confirm it (`tries`).
fn stand_in(conn: &mut Connection, goal: &Goal, base: &draft::Base<'_>) -> Result<()> {
    let s = &goal.session;
    if goal.blueprint.is_none() {
        let plain = draft::plain_blueprint(&s.input_text.text, base)
            .map_err(|_| Error::Invalid("cannot assemble a plain design"))?;
        save_blueprint(conn, &plain).map_err(unreadable)?;
    }
    let given_up = Drive {
        tries: DRAFT_TRIES,
        ..Drive::new(Step::Blueprint)
    };
    orch_store::write(conn, |tx| drive::save(tx, &s.goal_id, &given_up, base.now))?;
    Ok(())
}

fn take_blueprint(
    conn: &mut Connection,
    cx: &Context<'_>,
    goal: &Goal,
    answer: &str,
    now: f64,
) -> Result<()> {
    let s = &goal.session;
    let base = base(conn, cx, goal, now)?;
    let state = drive::load(conn, &s.goal_id, Step::Blueprint)?;
    let last_try = state.tries + 1 >= DRAFT_TRIES;
    let mut next = match draft::blueprint(answer, &base) {
        Ok(next) => next,
        Err(why) if !last_try => {
            return note(conn, &s.goal_id, state, malformed(&why), now);
        }
        Err(_) => return stand_in(conn, goal, &base),
    };
    if let Some(last) = &goal.blueprint {
        // What the person set on screen 1 is not the model's to change.
        next.contracts.work.landing = last.contracts.work.landing.clone();
        next.contracts.work.limits = last.contracts.work.limits.clone();
        next.guardrails.clone_from(&last.guardrails);
        next.arena.clone_from(&last.arena);
    }
    let mut violations = validate_blueprint(&next);
    if !base.datasets.complete() {
        // Another draft cannot name a script that is not there; the person can add one.
        violations.retain(|v| v.message.key != MessageKey::ViolationHillclimbNeedsMetric);
    }
    if !violations.is_empty() && !last_try {
        let problems = violations.iter().map(hint).collect();
        return note(conn, &s.goal_id, state, problems, now);
    }
    // A design that still breaks a rule is shown with it, and cannot be confirmed.
    save_blueprint(conn, &next).map_err(unreadable)?;
    forget(conn, &s.goal_id)
}

fn take_cards(
    conn: &mut Connection,
    cx: &Context<'_>,
    goal: &Goal,
    answer: &str,
    now: f64,
) -> Result<()> {
    let s = &goal.session;
    let Some(bp) = &goal.blueprint else {
        return Ok(());
    };
    let state = drive::load(conn, &s.goal_id, Step::Cards)?;
    let round = state.tries + 1;
    let (specs, violations, problems) = match draft::cards(
        answer,
        Stack::designed(bp),
        &bp.contracts.verification.proofs,
    ) {
        Err(why) => (Vec::new(), vec![plan_violation("shape")], malformed(&why)),
        Ok(Err(errors)) => {
            let violations = draft::violations(&errors);
            let problems = errors.iter().map(reason).collect();
            (Vec::new(), violations, problems)
        }
        Ok(Ok(specs)) => {
            let (errors, more) = plan_errors(conn, Some(cx.git), &s.goal_id, &specs, now)?;
            let problems = errors.iter().map(reason).chain(more.iter().map(hint));
            let problems = problems.collect();
            let mut violations = draft::violations(&errors);
            violations.extend(more);
            (specs, violations, problems)
        }
    };
    let rounds = i64::from(round);
    if violations.is_empty() {
        return offer(conn, cx, s, bp, &specs, rounds, now);
    }
    if round < PLAN_ROUNDS {
        return note(conn, &s.goal_id, state, problems, now);
    }
    let plan = draft::preview(&specs, bp, rounds, violations, LimitSafety::Unknown);
    session::set_plan_preview_with_specs(
        conn,
        &s.goal_id,
        &plan,
        (!specs.is_empty()).then_some(&specs),
        Some(&drive::plan_menu()),
        None,
        now,
    )
    .map_err(refused)?;
    forget(conn, &s.goal_id)
}

/// The bundle a [`Step::Fix`] is about.
fn failed_bundle(conn: &Connection, state: &Drive) -> Result<Option<ProofBundle>> {
    let Some(id) = &state.ask else {
        return Ok(None);
    };
    Ok(load_bundle(conn, ProofSelector::Bundle(id))?)
}

/// Add the cards that repair a failed milestone proof to that milestone (§27.5
/// `proof_fix_card`). After the last refused answer the person gets the row back.
fn take_fix(
    conn: &mut Connection,
    cx: &Context<'_>,
    goal: &Goal,
    answer: &str,
    now: f64,
) -> Result<()> {
    let id = &goal.session.goal_id;
    let state = drive::load(conn, id, Step::Fix)?;
    let (Some(failed), Some(bp)) = (failed_bundle(conn, &state)?, &goal.blueprint) else {
        return forget(conn, id);
    };
    let problems = match draft::cards(
        answer,
        Stack::designed(bp),
        &bp.contracts.verification.proofs,
    ) {
        Err(why) => malformed(&why),
        Ok(Err(errors)) => errors.iter().map(reason).collect(),
        Ok(Ok(mut specs)) => {
            for spec in &mut specs {
                spec.milestone = Some(failed.milestone.as_str().to_owned());
                // The goal has its one end-to-end card already.
                spec.end_to_end = false;
            }
            let has = |kind| specs.iter().any(|s| s.kind == kind);
            if has(CardKind::Test) && has(CardKind::Build) {
                // The rules about a whole plan's milestones are not for a repair.
                let (errors, _) = plan_errors(conn, Some(cx.git), id, &specs, now)?;
                if errors.is_empty() {
                    session::add_cards(conn, id, &specs, failed.milestone, now).map_err(refused)?;
                    return forget(conn, id);
                }
                errors.iter().map(reason).collect()
            } else {
                vec!["a repair needs a test card and a build card".to_owned()]
            }
        }
    };
    if state.tries + 1 < PLAN_ROUNDS {
        return note(conn, id, state, problems, now);
    }
    orch_store::write(conn, |tx| {
        super::engine::event(
            tx,
            "goal_state",
            crate::events::Level::Warn,
            &[("goal", id), ("repo", cx.repo)],
            json!({"state": "running", "reason": "no usable repair cards"}),
            now,
        )
    })?;
    forget(conn, id)
}

fn plan_violation(code: &str) -> Violation {
    Violation {
        field_path: "cards".to_owned(),
        code: code.to_owned(),
        message: MessageRef {
            key: MessageKey::ViolationIntake,
            args: BTreeMap::from([("code".to_owned(), Scalar::Str(code.to_owned()))]),
            text_args: BTreeMap::new(),
        },
    }
}

/// What keeps `specs` from launching: intake's rules, then the plan's own. Without `git` the
/// paths are left to the check before each card runs (DN-14).
fn plan_violations(
    conn: &Connection,
    git: Option<&Canonical>,
    goal_id: &str,
    specs: &[CardSpec],
    now: f64,
) -> Result<Vec<Violation>> {
    let (errors, more) = plan_errors(conn, git, goal_id, specs, now)?;
    let mut violations = draft::violations(&errors);
    violations.extend(more);
    Ok(violations)
}

/// What intake refuses in the cards, and what is wrong with the plan as a whole.
fn plan_errors(
    conn: &Connection,
    git: Option<&Canonical>,
    goal_id: &str,
    specs: &[CardSpec],
    now: f64,
) -> Result<(Vec<IntakeError>, Option<Violation>)> {
    let paths: Option<Vec<String>> =
        git.and_then(|git| git.ls_tree(&main_tree(git)?).ok())
            .map(|entries| {
                entries
                    .keys()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect()
            });
    let errors =
        session::plan_refusals(conn, goal_id, specs, paths.as_deref(), now).map_err(refused)?;
    Ok((errors, draft::plan_problem(specs).map(plan_violation)))
}

/// Show an accepted plan on screen 3 and start its countdown (§25.4).
fn offer(
    conn: &mut Connection,
    cx: &Context<'_>,
    s: &Phase0Session,
    bp: &Blueprint,
    specs: &[CardSpec],
    rounds: i64,
    now: f64,
) -> Result<()> {
    let safety = limit_safety(conn, cx, bp, now)?;
    let plan = draft::preview(specs, bp, rounds, Vec::new(), safety);
    let deadline = goes_on(cx, s).then_some(now + COUNTDOWN_S);
    session::set_plan_preview_with_specs(conn, &s.goal_id, &plan, Some(specs), None, deadline, now)
        .map_err(refused)?;
    forget(conn, &s.goal_id)
}

/// Whether the goal may go on without anyone at a screen (§24.3).
fn goes_on(cx: &Context<'_>, s: &Phase0Session) -> bool {
    cx.watched || s.approval_mode == ApprovalMode::Auto
}

/// The plan may use any account, so it spills only when every one of them would (`U20`, `U44`).
fn limit_safety(
    conn: &Connection,
    cx: &Context<'_>,
    bp: &Blueprint,
    now: f64,
) -> Result<LimitSafety> {
    let Some(facts) = cx.facts.filter(|f| !f.quota_accounts.is_empty()) else {
        return Ok(LimitSafety::Unknown);
    };
    let rows = crate::quota::derive_limit_rows(conn, &facts.quota_accounts, now)?;
    let reserve = u8::try_from(bp.contracts.work.limits.human_reserve_pct).unwrap_or(100);
    let rank = |s: &LimitSafety| match s {
        LimitSafety::Ok => 0,
        LimitSafety::Caution => 1,
        LimitSafety::MaySpillApi => 3,
        _ => 2,
    };
    Ok(facts
        .quota_accounts
        .iter()
        .map(|a| crate::quota::account_safety(&rows, &a.account, reserve, 0.0))
        .min_by_key(rank)
        .unwrap_or(LimitSafety::Unknown))
}

// ---------------------------------------------------------------- the steps without a model

/// Auto confirms the design it showed for a while (§25.2).
fn confirm_in_time(
    conn: &mut Connection,
    s: &Phase0Session,
    bp: &Blueprint,
    now: f64,
) -> Result<bool> {
    if bp.confirmed.is_some() || !bp.violations.is_empty() {
        return Ok(false);
    }
    let purpose = v4::get_phase0_session(conn, &s.goal_id)?.and_then(|r| r.countdown_purpose);
    match (purpose.as_deref(), s.countdown_deadline) {
        (None, _) => {
            let countdown = Some(("blueprint", Some(now + COUNTDOWN_S)));
            drive::set_countdown(conn, &s.goal_id, "blueprint", countdown).map_err(refused)?;
            Ok(true)
        }
        (Some("blueprint"), Some(at)) if at <= now => {
            let shown = BlueprintRef {
                goal_id: bp.goal_id.clone(),
                version: bp.version,
                hash: bp.hash.clone(),
            };
            let outcome =
                confirm_blueprint(conn, &s.goal_id, &shown, "auto", now).map_err(unreadable)?;
            Ok(matches!(outcome, ConfirmBlueprintOutcome::Confirmed(_)))
        }
        _ => Ok(false),
    }
}

/// Entries of a folder looked at for a Python file.
const PYTHON_SEARCH: usize = 20_000;

/// The test runners that can show the work on this repository, the usual one first (§24.1).
/// A repository with a test command keeps its runner; before that the person's folder is read,
/// as the canonical main is made from it later. Empty when the folder holds code that nothing
/// on this machine can check.
fn stacks(conn: &Connection, cx: &Context<'_>, folder: &FolderInfo) -> Result<Vec<Stack>> {
    if let Some(full) = super::runtime::full_test(conn, cx.repo)? {
        return Ok(Stack::of(&full.runner).into_iter().collect());
    }
    let repo = work::get_repo(conn, cx.repo)?.ok_or(Error::Invalid("unknown repository"))?;
    let source = Path::new(&repo.source_path);
    let named = crate::stacks::named_by(source);
    let here = |s: &Stack| cx.tools.program(*s).is_some();
    // The runner of a Node project is one of its packages, installed from its lock file.
    let node = |s: &Stack| matches!(s, Stack::Vitest | Stack::Jest);
    let mut found: Vec<Stack> = named.iter().copied().filter(here).collect();
    found.retain(|s| !node(s) || Recipe::read(*s, source).is_some());
    // A shell script helps a project of any language: alone it names none.
    let new = named.is_empty() && folder.languages.iter().all(|l| l == "shell");
    if new {
        // Nothing is there yet: the design chooses among the tools of this machine, and the
        // seed writes the first files.
        found.push(Stack::Pytest);
        if cx.tools.find("npm").is_some() {
            found.extend(Some(Stack::Vitest).filter(here));
        }
        found.extend([Stack::Go, Stack::Cargo].into_iter().filter(here));
    } else if folder.languages.iter().any(|l| l == "python")
        || !new && found.is_empty() && holds_python(source)
    {
        found.insert(0, Stack::Pytest);
    }
    Ok(found)
}

/// The runners a design may choose from. A folder nothing can check still gets a design; the
/// preparation then says so.
fn design_stacks(conn: &Connection, cx: &Context<'_>, folder: &FolderInfo) -> Result<Vec<Stack>> {
    let mut found = stacks(conn, cx, folder)?;
    if found.is_empty() {
        found.push(Stack::Pytest);
    }
    Ok(found)
}

fn holds_python(source: &Path) -> bool {
    let mut left = PYTHON_SEARCH;
    let mut dirs = vec![source.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if left == 0 {
                // Too large to say there is none.
                return true;
            }
            left -= 1;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // A link is neither: what it points to may lie outside the folder.
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_file() && name.ends_with(".py") {
                return true;
            }
            let other = matches!(&*name, "node_modules" | "vendor" | "target");
            if kind.is_dir() && !name.starts_with('.') && !other {
                dirs.push(entry.path());
            }
        }
    }
    false
}

/// Stop screen 2 before anything is made. Trying the same preparation again cannot help.
fn refuse_unchecked(conn: &mut Connection, goal_id: &str, now: f64) -> Result<bool> {
    let mut steps = initial_steps();
    set_step(&mut steps, PrepareStep::Baseline, StepStatus::Failed);
    let progress = PrepareProgress {
        steps,
        failed_detail: Some(MessageRef {
            key: MessageKey::PrepareDetailCheckFailed,
            args: BTreeMap::from([("check_id".to_owned(), Scalar::Str("test-runner".into()))]),
            text_args: BTreeMap::new(),
        }),
        log_tail: Vec::new(),
        skipped_detail: None,
    };
    let mut menu = drive::prepare_menu();
    menu.actions
        .retain(|a| a.action != Some(ActionKind::PrepareFixAuto));
    session::update_prepare(conn, goal_id, &progress, Some(&menu), now).map_err(refused)?;
    Ok(true)
}

/// A seed that was made leaves no step open: what it did not need was skipped.
fn finished(mut progress: PrepareProgress) -> PrepareProgress {
    for (_, status) in &mut progress.steps {
        if matches!(status, StepStatus::Pending | StepStatus::Running) {
            *status = StepStatus::Skipped;
        }
    }
    progress
}

/// Launch when the countdown of screen 3 ran out (§25.4).
fn launch_in_time(conn: &mut Connection, cx: &Context<'_>, goal: &Goal, now: f64) -> Result<bool> {
    let s = &goal.session;
    let Some(at) = s.countdown_deadline else {
        return Ok(false);
    };
    if !goes_on(cx, s) {
        // Nobody sees it count: it stops, and a person starts the goal.
        drive::set_countdown(conn, &s.goal_id, "launching", Some(("launch", None)))
            .map_err(refused)?;
        return Ok(true);
    }
    if at > now {
        return Ok(false);
    }
    match session::launch_goal(conn, &s.goal_id, LaunchMode::Now, now) {
        Ok(_) => Ok(true),
        Err(SessionError::Store(e)) => Err(Error::Store(e)),
        Err(_) => {
            // The cards no longer fit what is stored now, such as another goal's.
            let Some(plan) = &s.plan else {
                return Err(Error::Invalid("a goal to launch has no plan"));
            };
            let specs = session::load_plan_specs(conn, &s.goal_id)?;
            let mut violations = match &specs {
                Some(specs) => plan_violations(conn, Some(cx.git), &s.goal_id, specs, now)?,
                None => Vec::new(),
            };
            if violations.is_empty() {
                violations.push(plan_violation("launch_refused"));
            }
            let plan = PlanPreview {
                violations,
                ..plan.clone()
            };
            session::set_plan_preview_with_specs(
                conn,
                &s.goal_id,
                &plan,
                specs.as_deref(),
                Some(&drive::plan_menu()),
                None,
                now,
            )
            .map_err(refused)?;
            Ok(true)
        }
    }
}

/// `launch_replace_cards`: the person's own card file in place of the plan (§25.4). Gives what
/// is wrong with it, and then nothing changed.
pub(crate) fn replace_cards(
    conn: &mut Connection,
    goal_id: &str,
    file: &str,
    now: f64,
) -> Result<Vec<Violation>> {
    let goal = load(conn, goal_id)?.ok_or(Error::Invalid("no such goal"))?;
    let Some(bp) = &goal.blueprint else {
        return Err(Error::Invalid("the goal has no design"));
    };
    let specs = match crate::cards::parse_cards(file) {
        Ok(specs) => specs,
        Err(errors) => return Ok(draft::violations(&errors)),
    };
    let violations = plan_violations(conn, None, goal_id, &specs, now)?;
    if !violations.is_empty() {
        return Ok(violations);
    }
    let rounds = goal.session.plan.as_ref().map_or(0, |p| p.review_rounds);
    let safety = goal
        .session
        .plan
        .as_ref()
        .map_or(LimitSafety::Unknown, |p| p.limit_safety);
    let plan = draft::preview(&specs, bp, rounds, Vec::new(), safety);
    // The person is at the screen and starts it (§25.4 `Enter`).
    session::set_plan_preview_with_specs(conn, goal_id, &plan, Some(&specs), None, None, now)
        .map_err(refused)?;
    forget(conn, goal_id)?;
    Ok(Vec::new())
}

#[cfg(test)]
mod tests;
