//! The manager works through screens 0 to 3 by itself (DESIGN.md §25.1-§25.4): the questions,
//! the design, the preparation, the cards and the launch. A person answers, confirms or
//! changes; everything between is a step here.
//!
//! The model calls are read-only (R0) and run one at a time on a thread of their own, so the
//! manager goes on answering people and collecting workers. Their answers are data: the engine
//! assembles the design and the card file, and checks both before a screen shows them.

mod brief;
mod cause;
mod draft;
mod feedback;
mod packages;
mod prepare;
mod prompt;
mod replan;

pub(super) use brief::{BRIEF_MAX, confirmed, goal_brief, on_base};
pub(super) use draft::milestone_of;
use prepare::Preparation;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use orch_contract::{
    ApprovalMode, Blueprint, BlueprintRef, FieldOrigin, FolderInfo, FolderKind, GoalPhase,
    LandingTarget, LimitPlan, LimitPreset, LimitSafety, MessageKey, MessageRef, Phase0Session,
    PlanPreview, PlaybookKind, ProofBundle, ProofStep, Scalar, TextOrigin, UxEventBody, Violation,
};
use orch_store::routes::Unavailable;
use orch_store::{Connection, read, v4, work};
use serde_json::json;

use super::blind::{Snapshot, refusal};
use super::cli::{Failure, Request, Response, Usage, Workspace};
use super::engine::{Error, Result, offering_available};
use super::envcache::{Project, Recipe};
use super::finish;
use super::integrity;
use super::logins::waits_for_login;
use super::ports::{Clock, WorkerFailure};
use super::{applied, apply};
use crate::cards::IntakeError;
use crate::decisions;
use crate::estimate;
use crate::gitops::Canonical;
use crate::guardrails;
use crate::intake::{Base, IntakeResult, Note};
use crate::model::{CardKind, CardSpec};
use crate::phase0::blueprint::{
    BlueprintError, ConfirmBlueprintOutcome, LIMIT_PRESETS, confirm_blueprint, load_blueprint,
    save_blueprint, validate_blueprint,
};
use crate::phase0::drive::{self, COUNTDOWN_S, DRAFT_TRIES, Drive, RouteGap, RouteWait, Step};
use crate::phase0::folder::{self, FolderGuard};
use crate::phase0::gate;
use crate::phase0::proof::metric::Datasets;
use crate::phase0::proof::{ProofSelector, load_bundle, missed};
use crate::phase0::seed;
use crate::phase0::session::{self, LaunchMode, SessionError};
use crate::router::{Offering, same_model};
use crate::skills;
use crate::stacks::{Stack, Tools};
use crate::state::StatePaths;
use crate::uxview::{EngineFacts, StepRun};

/// Card files the engine refuses before a person is asked (§25.4).
const PLAN_ROUNDS: u32 = 3;
const CALL_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// How long a route that failed is left out, and how long a goal waits after any failure.
const ROUTE_REST_S: f64 = 900.0;
const RETRY_S: f64 = 60.0;
/// Calls in a row that an account may fail for a passing reason before it rests too.
const ROUTE_TRIES: u32 = 3;
/// Failed readings of a repository before the goal goes on to where a person sees it.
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
    began_at: f64,
    /// The newest event when the call started.
    since: i64,
    thread: JoinHandle<Reply>,
}

/// The manager's planner and what it works on. Empty until one is connected: a manager
/// without a planner leaves screens 0 to 3 to the person, as before.
#[derive(Default)]
pub(super) struct Planning {
    planner: Option<Box<dyn Planner>>,
    task: Option<Task>,
    preparation: Option<Preparation>,
    /// What a person asked about a held card. It takes the planner as `task` does, so one
    /// call runs at a time.
    cause: Option<cause::Task>,
    /// The new plan for a card with a broken premise, on the same terms.
    replan: Option<replan::Task>,
    connected: bool,
    /// When a goal may be tried again after a failure that was not its own.
    retry_at: BTreeMap<String, f64>,
    /// How often in a row the person's repository or `main` could not be read, by goal.
    unread: BTreeMap<String, u32>,
    /// How often in a row an account gave no answer for a passing reason, by `limit_owner`.
    faltered: BTreeMap<String, u32>,
    /// Routes left out for a while, by offering: until when, and what a goal that waits for one
    /// says of it.
    resting: BTreeMap<String, (f64, RouteGap)>,
    /// Accounts left out with all their routes, by `limit_owner`: until when.
    resting_accounts: BTreeMap<String, f64>,
    /// The CLI of a call that could not start for want of a login.
    pub(super) no_login: Option<String>,
    /// What became of feedback, for the screens.
    pub(super) told: Vec<UxEventBody>,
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
        if let Some(preparation) = self.preparation.take() {
            preparation.join();
        }
        if let Some(task) = self.cause.take() {
            task.end();
        }
        if let Some(task) = self.replan.take() {
            task.end();
        }
    }
}

impl Planning {
    pub(super) fn connect(&mut self, planner: Box<dyn Planner>) {
        self.planner = Some(planner);
        self.connected = true;
    }

    /// The steps before a launch that go on now. A repair is planned after it.
    pub(super) fn steps(&self) -> Vec<StepRun> {
        let call = self.task.as_ref();
        let call = call.filter(|t| !matches!(t.step, Step::Fix | Step::Feedback));
        let call = call.map(|t| StepRun {
            goal_id: t.goal_id.clone(),
            stage: t.step.as_str(),
            model: Some(t.offering.model.clone()),
            started_at: t.began_at,
        });
        let prepared = self.preparation.as_ref().map(Preparation::step);
        call.into_iter().chain(prepared).collect()
    }

    pub(super) fn busy(&self) -> bool {
        self.task.is_some()
            || self.preparation.is_some()
            || self.cause.is_some()
            || self.replan.is_some()
    }

    /// Whether a goal in screens 0 to 3 or a new plan for a card goes on without a person, now or once a delay or a
    /// countdown is over (§25.0).
    pub(super) fn goes_on(&self, conn: &Connection, repo: &str) -> Result<bool> {
        if self.busy() {
            return Ok(true);
        }
        if !self.connected || crate::control::paused(conn)? || orch_store::user_version(conn)? < 4 {
            return Ok(false);
        }
        let waits: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM goals g JOIN phase0_sessions s ON s.goal_id = g.id \
                 WHERE g.repo_id = ?1 AND g.state = 'active' AND s.failure_json IS NULL \
                 AND (g.phase IN ('preparing', 'planning') OR s.countdown_deadline IS NOT NULL))",
                [repo],
                |r| r.get(0),
            )
            .map_err(orch_store::StoreError::Sqlite)?;
        Ok(waits
            || !self.retry_at.is_empty()
            || super::premise::plans_go_on(conn, |c| c.repo_id == repo)?)
    }

    /// End the running call and the preparation; [`Self::collect`] and
    /// [`Self::collect_cause`] still join them.
    pub(super) fn cancel(&self) {
        self.cancel_preparation();
        if let Some(task) = &self.task {
            task.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(task) = &self.cause {
            task.cancel();
        }
        if let Some(task) = &self.replan {
            task.cancel();
        }
    }

    /// End the preparation alone. Its goal starts it again once the queue goes on.
    pub(super) fn cancel_preparation(&self) {
        if let Some(preparation) = &self.preparation {
            preparation.cancel();
        }
    }

    /// Take the finished call's answer, if one finished, and what the preparation did.
    pub(super) fn collect(&mut self, conn: &mut Connection, cx: &Context<'_>) -> Result<bool> {
        let prepared = prepare::collect(&mut self.preparation, conn, cx, cx.clock.now())?;
        let planned = self.collect_replan(conn, cx)?;
        Ok(self.collect_call(conn, cx)? || planned || prepared)
    }

    fn collect_call(&mut self, conn: &mut Connection, cx: &Context<'_>) -> Result<bool> {
        if !self.task.as_ref().is_some_and(|t| t.thread.is_finished()) {
            // A call whose goal went away or changed is paid for nothing: end it.
            if let Some(task) = &self.task
                && !task.cancel.load(Ordering::Relaxed)
                && current(conn, &task.goal_id, task.step)?.is_none_or(|s| s != task.stamp)
            {
                task.cancel.store(true, Ordering::Relaxed);
            }
            return Ok(false);
        }
        let Some(task) = self.task.take() else {
            return Ok(false);
        };
        let elapsed = task.started.elapsed().as_secs_f64();
        let Ok((planner, reply)) = task.thread.join() else {
            // A planner that panicked is gone with its thread.
            return Err(Error::Invalid("the planning thread failed"));
        };
        self.planner = Some(planner);
        let now = cx.clock.now();
        let usage = reply.as_ref().and_then(|r| r.usage.as_ref());
        spent(conn, &task.goal_id, &task.offering, usage, elapsed, now)?;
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
            Ok(answer) => {
                self.faltered.remove(&task.offering.limit_owner);
                answer
            }
            // The stop ended the call, and a person lifted it before this step.
            Err(_) if crate::control::full_stop_since(conn, task.since)? => return Ok(true),
            Err(failure) => {
                self.failed(conn, &task.goal_id, &task.offering, failure, now)?;
                return Ok(true);
            }
        };
        estimate::record(
            conn,
            task.step.as_str(),
            Some(&task.offering.model),
            None,
            elapsed,
            now,
        );
        let Some(goal) = load(conn, &task.goal_id)? else {
            return Ok(true);
        };
        match task.step {
            Step::Questions => take_questions(conn, cx, &goal, &answer, now)?,
            Step::Blueprint => take_blueprint(conn, cx, &goal, &answer, now)?,
            Step::Cards => take_cards(conn, cx, &goal, &answer, now)?,
            Step::Fix => take_fix(conn, cx, &goal, &answer, now)?,
            Step::Feedback => {
                let told = feedback::take(conn, cx, &goal, &answer, now)?;
                self.told.extend(told);
            }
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
        self.rest(conn, used, failure, now)
    }

    /// Leave out the route of a call that gave no answer, or its account, for as long as
    /// `failure` says.
    fn rest(
        &mut self,
        conn: &mut Connection,
        used: &Offering,
        failure: WorkerFailure,
        now: f64,
    ) -> Result<()> {
        if failure == WorkerFailure::SeatBusy {
            // It says nothing about the route, and a turn that ends frees a home.
            return blocked(conn, "no login home is free for the planning call", now);
        }
        let faltered = self.faltered.remove(&used.limit_owner).unwrap_or(0) + 1;
        match failure {
            WorkerFailure::Transient | WorkerFailure::NotStarted => {
                self.faltered.insert(used.limit_owner.clone(), faltered);
                if faltered >= ROUTE_TRIES {
                    let owner = used.limit_owner.clone();
                    self.resting_accounts.insert(owner, now + ROUTE_REST_S);
                }
            }
            WorkerFailure::LimitReached
            | WorkerFailure::LimitUntil(_)
            | WorkerFailure::ModelLimit(..)
            | WorkerFailure::BillingBlocked
            | WorkerFailure::ModelUnavailable => {
                let workers = applied::routes(conn, "plan")
                    .map(|c| c.workers)
                    .unwrap_or_default();
                orch_store::write(conn, |tx| {
                    failure.apply_route(tx, used, workers.iter(), now)
                })?;
            }
            // As for a verifier: the failure may repeat, but says nothing about the workers
            // on the same route.
            _ => {
                let gap = if failure == WorkerFailure::LoginRequired {
                    self.no_login = Some(used.harness.clone());
                    RouteGap::LoginNeeded
                } else {
                    RouteGap::NoRoute
                };
                let rest = (now + ROUTE_REST_S, gap);
                self.resting.insert(used.id.clone(), rest);
            }
        }
        blocked(conn, "planning call failed", now)
    }

    /// Note that a repository could not be read, and whether the goal tries it again later.
    fn read_again(
        &mut self,
        conn: &mut Connection,
        goal_id: &str,
        reason: &str,
        now: f64,
    ) -> Result<bool> {
        blocked(conn, reason, now)?;
        let tries = self.unread.entry(goal_id.to_owned()).or_default();
        *tries += 1;
        if *tries >= SOURCE_TRIES {
            return Ok(false);
        }
        self.retry_at.insert(goal_id.to_owned(), now + RETRY_S);
        Ok(true)
    }

    /// `main` could not be read, or is gone although the manager put one there: planned without
    /// its files, the answer would be a guess. Try it again each minute. The third time a person
    /// gets to see it: the row of the proof that a repair is for comes back, and for the other
    /// steps the repository is looked at, since nothing else may do that now.
    fn main_unread(
        &mut self,
        conn: &mut Connection,
        cx: &Context<'_>,
        goal_id: &str,
        step: Step,
        now: f64,
    ) -> Result<()> {
        if self.read_again(conn, goal_id, "main cannot be read", now)? {
            return Ok(());
        }
        self.unread.remove(goal_id);
        if step == Step::Fix {
            return forget(conn, goal_id);
        }
        self.retry_at.insert(goal_id.to_owned(), now + RETRY_S);
        integrity::intact(conn, cx.git, cx.repo, now)?;
        Ok(())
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
        if self.read_again(conn, goal_id, "the repository could not be read", now)? {
            return Ok(());
        }
        if step == Step::Questions {
            session::set_questions(conn, goal_id, Vec::new(), now).map_err(refused)?;
            return forget(conn, goal_id);
        }
        let Some(goal) = load(conn, goal_id)? else {
            return Ok(());
        };
        let unread = goal.blueprint.is_none();
        let base = base(conn, cx, &goal, now)?;
        if unread {
            let plain = plain_design(&goal, &base)?;
            save_blueprint(conn, &plain).map_err(unreadable)?;
        }
        // Auto does not confirm it (`tries`).
        let state = Drive {
            tries: DRAFT_TRIES,
            unread,
            ..Drive::new(Step::Blueprint)
        };
        orch_store::write(conn, |tx| drive::save(tx, goal_id, &state, now))?;
        Ok(())
    }

    /// Take every goal in screens 0 to 3 one step further where nothing waits for a person.
    pub(super) fn advance(&mut self, conn: &mut Connection, cx: &Context<'_>) -> Result<bool> {
        if orch_store::user_version(conn)? < 4 {
            return Ok(false);
        }
        let now = cx.clock.now();
        self.retry_at.retain(|_, at| *at > now);
        self.resting.retain(|_, (at, _)| *at > now);
        self.resting_accounts.retain(|_, at| *at > now);
        if !self.connected {
            return self.replan(conn, cx);
        }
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
        for id in gate::running_goals(conn, Some(cx.repo))? {
            if drive::load(conn, &id, Step::Fix)?.ask.is_none() {
                continue;
            }
            let Some(goal) = load(conn, &id)? else {
                continue;
            };
            changed |= self.call(conn, cx, &goal, Step::Fix, now)?;
        }
        for id in crate::feedback::goals_waiting(conn, cx.repo)? {
            changed |= self.feedback(conn, cx, &id, now)?;
        }
        Ok(self.replan(conn, cx)? || changed)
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
                        // A person decides on an older design, and on the engine's plain one.
                        if s.approval_mode != ApprovalMode::Auto || state.tries >= DRAFT_TRIES {
                            return Ok(false);
                        }
                        confirm_in_time(conn, s, bp, now)
                    }
                    None if drive::design_failed(&state) => Ok(false),
                    _ => self.call(conn, cx, goal, Step::Blueprint, now),
                }
            }
            GoalPhase::Preparing if self.preparation.is_some() => Ok(false),
            GoalPhase::Preparing => {
                let (started, changed) = Preparation::start(conn, cx, goal, now)?;
                self.preparation = started;
                Ok(changed)
            }
            GoalPhase::Planning if s.failure.is_none() => {
                self.call(conn, cx, goal, Step::Cards, now)
            }
            GoalPhase::Launching => launch_in_time(conn, cx, goal, now),
            _ => Ok(false),
        }
    }

    /// Take the feedback that waits on a goal a step further (§25.5).
    fn feedback(
        &mut self,
        conn: &mut Connection,
        cx: &Context<'_>,
        goal_id: &str,
        now: f64,
    ) -> Result<bool> {
        let asked = |t: &Task| t.goal_id == goal_id && t.step == Step::Feedback;
        if self.task.as_ref().is_some_and(asked) {
            // The answer may still take it in, though every card started meanwhile.
            return Ok(false);
        }
        let goal = load(conn, goal_id)?;
        match (&goal, feedback::next(conn, goal_id, goal.as_ref())?) {
            (_, feedback::Next::Wait) => self.route_is_back(conn, goal_id, Step::Feedback, now),
            (Some(goal), feedback::Next::Ask) => self.call(conn, cx, goal, Step::Feedback, now),
            _ => {
                let waiting = crate::feedback::waiting(conn, goal_id)?;
                let why = "no waiting card can take it in";
                let told = feedback::keep(conn, goal_id, &waiting, why, now)?;
                self.told.extend(told);
                Ok(true)
            }
        }
    }

    fn waiting(&self, goal_id: &str) -> bool {
        self.retry_at.contains_key(goal_id)
    }

    /// End the wait of `step` for an account once one is free: what it waits for now is another
    /// call.
    fn route_is_back(
        &self,
        conn: &mut Connection,
        goal_id: &str,
        step: Step,
        now: f64,
    ) -> Result<bool> {
        let mut state = drive::load(conn, goal_id, step)?;
        if state.wait.is_none() || self.route(conn, now)?.is_err() {
            return Ok(false);
        }
        state.wait = None;
        orch_store::write(conn, |tx| drive::save(tx, goal_id, &state, now))?;
        Ok(true)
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
        if self.planner.is_none() {
            return self.route_is_back(conn, &s.goal_id, step, now);
        }
        if self.waiting(&s.goal_id) {
            return Ok(false);
        }
        if current(conn, &s.goal_id, step)?.is_none() {
            return Ok(false);
        }
        let mut state = drive::load(conn, &s.goal_id, step)?;
        let root = &cx.paths.root;
        let (schema, prompt) = match step {
            Step::Questions => {
                let limit = draft::question_limit(s.approval_mode);
                let playbook = goal_playbook(conn, root, goal)?.0;
                (
                    draft::questions_schema(),
                    prompt::questions(s, root, playbook, limit, &state),
                )
            }
            Step::Blueprint => {
                let playbook = goal_playbook(conn, root, goal)?.0;
                let stacks = design_stacks(conn, cx, &s.folder)?;
                let datasets = datasets(cx.paths, playbook);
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
                let taken = crate::feedback::applied(conn, &s.goal_id)?;
                (
                    draft::repair_schema(),
                    prompt::fix(s, root, bp, &failed, &slugs, &taken, &state.problems),
                )
            }
            Step::Feedback => {
                let Some(bp) = &goal.blueprint else {
                    return Ok(false);
                };
                let batch = feedback::batch(conn, &s.goal_id, &mut state, now)?;
                let cards = feedback::shown(conn, &s.goal_id)?;
                let taken = crate::feedback::applied(conn, &s.goal_id)?;
                (
                    draft::feedback_schema(),
                    prompt::feedback(s, root, bp, &cards, &taken, &batch, &state.problems),
                )
            }
        };
        let offering = match self.route(conn, now)? {
            Ok(offering) => offering,
            Err(wait) => {
                let again = (wait.until).map_or(now + RETRY_S, |at| at.min(now + RETRY_S));
                self.retry_at.insert(s.goal_id.clone(), again);
                return wait_for_route(conn, cx, s, state, wait, now);
            }
        };
        if state.wait.take().is_some() {
            orch_store::write(conn, |tx| drive::save(tx, &s.goal_id, &state, now))?;
        }
        let Some(stamp) = current(conn, &s.goal_id, step)? else {
            return Ok(false);
        };
        // The cards run on `main`, so they are planned from it.
        let (source, of_cards) = match step {
            Step::Questions | Step::Blueprint => (Source::to_read(conn, cx, s)?, false),
            Step::Cards | Step::Fix | Step::Feedback => (None, true),
        };
        let tree = main_tree(cx.git);
        if tree.is_none() && (of_cards || !seed::is_known_main(conn, cx.repo, None)?) {
            self.main_unread(conn, cx, &s.goal_id, step, now)?;
            return Ok(true);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let mut call = PlanCall {
            git: Arc::clone(cx.git),
            tree,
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
                if step != Step::Questions {
                    let decided = decided(&call.git, call.tree.as_deref(), now);
                    call.prompt.push_str(&decided);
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
            began_at: now,
            since,
            thread,
        });
        Ok(true)
    }

    /// The first route free for a planning call, or why there is none and when one comes back.
    fn route(
        &self,
        conn: &Connection,
        now: f64,
    ) -> Result<std::result::Result<Offering, RouteWait>> {
        let wait = |gap, until, skipped| RouteWait {
            gap,
            skipped,
            until,
            since: now,
        };
        let Ok(config) = applied::routes(conn, "plan") else {
            return Ok(Err(wait(RouteGap::NoRoute, None, Vec::new())));
        };
        let stops = read::active_stops(conn)?;
        let rests = |o: &Offering, at: f64| {
            let account = self.resting_accounts.get(&o.limit_owner);
            self.resting.get(&o.id).is_some_and(|(end, _)| *end > at)
                || account.is_some_and(|end| *end > at)
        };
        let free = |at: f64| -> Result<Option<&Offering>> {
            let off = applied::unavailable(conn, at)?;
            let workers = config.workers.iter();
            Ok(workers
                .filter(|o| !rests(o, at) && offering_available(o, &stops, &off))
                .min_by_key(|o| off.on_credits(&o.limit_owner, &o.model)))
        };
        if let Some(offering) = free(now)? {
            return Ok(Ok(offering.clone()));
        }
        let off = orch_store::routes::unavailable(conn, now)?;
        let limited = |o: &Offering| off.used_up(&o.limit_owner, &o.model);
        let mut switched = Unavailable::default();
        switched.disabled.clone_from(&off.disabled);
        let mut skipped = Vec::new();
        for o in &config.workers {
            let gap = if needs_login(conn, &o.id)? {
                RouteGap::LoginNeeded
            } else if !offering_available(o, &stops, &switched) {
                RouteGap::TurnedOff
            } else if limited(o) {
                RouteGap::LimitExhausted
            } else if let Some((_, gap)) = self.resting.get(&o.id) {
                *gap
            } else {
                RouteGap::NoRoute
            };
            skipped.push((o.id.clone(), gap));
        }
        let mut ends: Vec<f64> = Vec::new();
        {
            let sql = "SELECT exhausted_until FROM limit_state WHERE exhausted_until > ?1";
            let mut q = conn.prepare(sql).map_err(orch_store::StoreError::from)?;
            let mut rows = q.query([now]).map_err(orch_store::StoreError::from)?;
            while let Some(row) = rows.next().map_err(orch_store::StoreError::from)? {
                ends.push(row.get(0).map_err(orch_store::StoreError::from)?);
            }
        }
        ends.extend(self.resting.values().map(|(end, _)| end));
        ends.extend(self.resting_accounts.values());
        ends.extend(off.tries());
        ends.sort_by(f64::total_cmp);
        for at in ends {
            if let Some(first) = free(at)? {
                let gap = if limited(first) {
                    RouteGap::LimitExhausted
                } else {
                    let rest = self.resting.get(&first.id);
                    rest.map_or(RouteGap::NoRoute, |(_, gap)| *gap)
                };
                return Ok(Err(wait(gap, Some(at), skipped)));
            }
        }
        // None comes back by itself: name the reason when they share one.
        let one = match &skipped[..] {
            [(_, first), rest @ ..] if rest.iter().all(|(_, gap)| gap == first) => *first,
            _ => RouteGap::NoRoute,
        };
        Ok(Err(wait(one, None, skipped)))
    }
}

/// Whether this offering is off until a login is back.
fn needs_login(conn: &Connection, offering: &str) -> Result<bool> {
    let mut stmt = conn
        .prepare("SELECT disabled_reason FROM offerings WHERE id = ?1 AND disabled = 1")
        .map_err(orch_store::StoreError::from)?;
    let mut rows = stmt
        .query([offering])
        .map_err(orch_store::StoreError::from)?;
    let Some(row) = rows.next().map_err(orch_store::StoreError::from)? else {
        return Ok(false);
    };
    let reason: Option<String> = row.get(0).map_err(orch_store::StoreError::from)?;
    Ok(reason.is_some_and(|r| waits_for_login(&r)))
}

/// Keep why the goal waits for an account and until when, for its row and the event log
/// (§25.1). Writes only when that changed.
fn wait_for_route(
    conn: &mut Connection,
    cx: &Context<'_>,
    s: &Phase0Session,
    state: Drive,
    mut wait: RouteWait,
    now: f64,
) -> Result<bool> {
    let (gap, until) = (wait.gap, wait.until);
    if let Some(last) = &state.wait {
        wait.since = last.since;
        if *last == wait {
            return Ok(false);
        }
    }
    let same = (state.wait.as_ref()).is_some_and(|w| w.gap == gap && w.until == until);
    let next = Drive {
        wait: Some(wait),
        ..state
    };
    orch_store::write(conn, |tx| {
        drive::save(tx, &s.goal_id, &next, now)?;
        if same {
            return Ok(());
        }
        super::engine::event(
            tx,
            "goal_state",
            crate::events::Level::Warn,
            &[("goal", &s.goal_id), ("repo", cx.repo)],
            json!({
                "state": s.phase.as_str(),
                "reason": "no route for the planning call",
                "route": gap,
                "until": until,
            }),
            now,
        )
    })?;
    Ok(true)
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
        Step::Fix | Step::Feedback => "running",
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
    let state = drive::load(conn, goal_id, step)?;
    // While a design is made, what a person can still change is the playbook, the request in
    // `state`, and choices that the answer takes over ([`keep_choices`]).
    let shown = if step == Step::Blueprint {
        None
    } else {
        let blueprint = v4::latest_blueprint(conn, goal_id)?.map(|b| (b.version, b.hash));
        Some((row.updated_at, blueprint))
    };
    Ok(Some(
        json!([
            shown,
            meta.playbook,
            // It decides how many questions are asked. A design or a plan under way stays good.
            (step == Step::Questions).then_some(meta.approval_mode),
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

/// What a plan made from `tree` is told of the decisions there (§10).
fn decided(git: &Canonical, tree: Option<&str>, now: f64) -> String {
    let records = tree.and_then(|tree| decisions::load(git, tree).ok());
    prompt::decisions(&records.unwrap_or_default().in_force(now))
}

/// The playbook of `goal` and the signal it was picked for (§25.1). The signal is not stored, so
/// it is looked for again in what the pick was made from.
fn goal_playbook(
    conn: &Connection,
    state_root: &Path,
    goal: &Goal,
) -> Result<(orch_contract::PlaybookKind, MessageRef, bool)> {
    if let Some(bp) = &goal.blueprint {
        return Ok((bp.playbook, bp.playbook_reason.clone(), bp.playbook_auto));
    }
    let s = &goal.session;
    let attached = session::attachment_texts(state_root, s);
    let attached: Vec<&str> = attached.iter().flatten().map(String::as_str).collect();
    let picked = session::select_playbook(&s.input_text.text, &attached, s.folder.kind, false);
    let stored = v4::get_goal_v4_meta(conn, &s.goal_id)?.and_then(|m| m.playbook);
    let kind = orch_contract::PlaybookKind::ALL
        .into_iter()
        .find(|k| stored.as_deref() == Some(k.as_str()))
        .unwrap_or(picked.playbook);
    Ok((kind, picked.reason, true))
}

/// Keep what a call used, whether or not anybody wants its answer (§12).
fn spent(
    conn: &mut Connection,
    goal_id: &str,
    offering: &Offering,
    usage: Option<&Usage>,
    elapsed: f64,
    now: f64,
) -> Result<()> {
    if let Some(limit) = usage.and_then(|used| used.past_limit.as_deref()) {
        let all = applied::routes(conn, "plan").map_or_else(|_| Vec::new(), |c| c.all);
        super::worker_failure::note_credits(conn, *limit, offering, all.iter(), now)?;
    }
    if let Some(usage) = usage.and_then(Usage::ledger) {
        let paid = orch_store::routes::spends_credits(conn, &offering.id, now)?;
        let row = work::LedgerRow {
            attempt_id: None,
            offering_id: &offering.id,
            usage: super::end_mark::priced(usage, paid),
            duration_s: Some(elapsed),
        };
        orch_store::write(conn, |tx| {
            let id = work::ledger_append(tx, &row, now)?;
            v4::set_ledger_goal(tx, id, goal_id)?;
            v4::set_ledger_role_tag(tx, id, Some("plan")).map(|_| ())
        })?;
    }
    Ok(())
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

fn take_questions(
    conn: &mut Connection,
    cx: &Context<'_>,
    goal: &Goal,
    answer: &str,
    now: f64,
) -> Result<()> {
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
            orch_store::write(conn, |tx| {
                super::engine::event(
                    tx,
                    "goal_state",
                    crate::events::Level::Warn,
                    &[("goal", &s.goal_id), ("repo", cx.repo)],
                    json!({"state": s.phase.as_str(), "reason": "no usable questions"}),
                    now,
                )
            })?;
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
    let (landing, available) = landing_choice(conn);
    let (playbook, playbook_reason, playbook_auto) = goal_playbook(conn, &cx.paths.root, goal)?;
    Ok(draft::Base {
        goal_id: &goal.session.goal_id,
        version: goal.blueprint.as_ref().map_or(1, |b| b.version + 1),
        approval_mode: goal.session.approval_mode,
        playbook,
        playbook_reason,
        playbook_auto,
        python: cx.python,
        landing,
        available,
        limits: limit_choice(conn),
        left_out: drive::left_out(conn, &goal.session.goal_id)?,
        stacks: design_stacks(conn, cx, &goal.session.folder)?,
        datasets: datasets(cx.paths, playbook),
        strength: apply::guardrails(conn, playbook),
        configured: configured(conn, &goal.session)?,
        now,
    })
}

/// The tools that the repository of a goal has set up, by the files in the person's folder.
/// `None` for a new project, whose tools the seed sets up.
fn configured(
    conn: &Connection,
    session: &Phase0Session,
) -> Result<Option<Vec<guardrails::Configured>>> {
    if session.folder.kind == FolderKind::Empty {
        return Ok(None);
    }
    let goal = read::get_goal(conn, &session.goal_id)?.ok_or(Error::Invalid("no such goal"))?;
    let repo = work::get_repo(conn, &goal.repo_id)?.ok_or(Error::Invalid("unknown repository"))?;
    let folder = PathBuf::from(repo.source_path);
    let read = |name: &str| std::fs::read(folder.join(name)).ok();
    Ok(Some(guardrails::configured(&read)))
}

/// What a metric of the design can be scored with (§8.7).
fn datasets(paths: &StatePaths, playbook: PlaybookKind) -> Datasets {
    match playbook {
        PlaybookKind::Hillclimb => Datasets::of(paths),
        _ => Datasets::default(),
    }
}

fn plain_design(goal: &Goal, base: &draft::Base<'_>) -> Result<Blueprint> {
    draft::plain_blueprint(&goal.session.input_text.text, base)
        .map_err(|_| Error::Invalid("cannot assemble a plain design"))
}

/// No answer could be read. The person has it made again, or writes the design in the one they
/// have; without one, in the empty form (§27.7).
fn give_up(conn: &mut Connection, goal: &Goal, base: draft::Base<'_>) -> Result<()> {
    let now = base.now;
    let form = match &goal.blueprint {
        Some(_) => None,
        None => Some(Box::new(plain_design(
            goal,
            &draft::Base { version: 0, ..base },
        )?)),
    };
    let given_up = Drive {
        tries: DRAFT_TRIES,
        form,
        ..Drive::new(Step::Blueprint)
    };
    orch_store::write(conn, |tx| {
        drive::save(tx, &goal.session.goal_id, &given_up, now)
    })?;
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
        Err(_) => return give_up(conn, goal, base),
    };
    if let Some(last) = &goal.blueprint {
        keep_choices(&mut next, last);
    }
    name_skills(conn, &mut next)?;
    let mut violations = validate_blueprint(&next);
    if !base.datasets.complete() {
        // Another draft cannot name a script that is not there; the person can add one.
        violations.retain(|v| v.message.key != MessageKey::ViolationHillclimbNeedsMetric);
    }
    let problems: Vec<String> = violations.iter().map(hint).collect();
    if !problems.is_empty() && !last_try {
        return note(conn, &s.goal_id, state, problems, now);
    }
    // A design that still breaks a rule is shown with it, and cannot be confirmed.
    save_blueprint(conn, &next).map_err(unreadable)?;
    forget(conn, &s.goal_id)
}

/// Name the person's own skills that this design can use, which nobody asked for (`U12`).
fn name_skills(conn: &Connection, bp: &mut Blueprint) -> Result<()> {
    bp.applied_skills = skills::of_design(conn, bp)?;
    if !bp.applied_skills.is_empty() {
        let origin = orch_contract::FieldOrigin::AiAuto;
        bp.field_origins.insert("applied_skills".to_owned(), origin);
    }
    Ok(())
}

/// Where a new design lands by the settings (§32.2 `[landing] default`), and every place it
/// may. One model that judges its own work lands on a branch only (§23.1), and so does a
/// default the engine cannot carry out yet.
fn landing_choice(conn: &Connection) -> (LandingTarget, Vec<LandingTarget>) {
    let control = applied::control_of(conn);
    let mut available = vec![LandingTarget::Branch];
    if control
        .as_ref()
        .is_some_and(|c| finish::judged_by_another(c))
    {
        available.push(LandingTarget::Main);
    }
    let wanted = control.map_or(LandingTarget::Branch, |c| c.policy.landing.default);
    let landing = if available.contains(&wanted) {
        wanted
    } else {
        LandingTarget::Branch
    };
    (landing, available)
}

/// How much of the limits a new design leaves to the person by the settings (§23.3 `[quota]`,
/// `[credits]`): the exact share, under the preset it reaches.
fn limit_choice(conn: &Connection) -> LimitPlan {
    let (human_reserve_pct, allow_api_fallback) =
        applied::control_of(conn).map_or((20, false), |c| {
            let policy = &c.policy;
            (
                policy.quota.human_reserve_pct,
                policy.credits.allow_api_fallback,
            )
        });
    let preset = LIMIT_PRESETS
        .iter()
        .find(|(_, least)| human_reserve_pct >= *least);
    LimitPlan {
        preset: preset.map_or(LimitPreset::Reserve0, |(preset, _)| *preset),
        human_reserve_pct,
        allow_api_fallback,
        time_box_min: None,
    }
}

/// What the person set on screen 1 with a key of its own is no draft's to change, and the
/// screen goes on saying who chose it (`U12`).
fn keep_choices(next: &mut Blueprint, last: &Blueprint) {
    next.contracts.work.landing = last.contracts.work.landing.clone();
    next.contracts.work.limits = last.contracts.work.limits.clone();
    let kept = |field: &str| {
        let work = field.strip_prefix("contracts.work.");
        work.is_some_and(|f| f.starts_with("landing.") || f.starts_with("limits."))
    };
    next.field_origins.retain(|field, _| !kept(field));
    let theirs = last.field_origins.iter().filter(|(field, _)| kept(field));
    next.field_origins
        .extend(theirs.map(|(field, origin)| (field.clone(), *origin)));
    let mut rules = next.guardrails.clone();
    for rule in &mut rules {
        let mut before = last.guardrails.iter();
        if let Some(was) = before.find(|g| (&g.rule_id, &g.origin) == (&rule.rule_id, &rule.origin))
        {
            rule.enabled = was.enabled;
        }
    }
    guardrails::set(next, rules);
    if let Some(origin) = last.field_origins.get("guardrails") {
        next.field_origins.insert("guardrails".to_owned(), *origin);
    }
    next.arena.clone_from(&last.arena);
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
    let mut tried = IntakeResult::default();
    let (specs, violations, problems) = match draft::cards(
        answer,
        Stack::designed(bp),
        &bp.contracts.verification.proofs,
    ) {
        Err(why) => (Vec::new(), vec![plan_violation("shape")], malformed(&why)),
        Ok(Err(errors)) => {
            let violations = draft::violations(&errors, TextOrigin::Model);
            let problems = errors.iter().map(reason).collect();
            (Vec::new(), violations, problems)
        }
        Ok(Ok(specs)) => {
            let more;
            (tried, more) = try_plan(conn, cx.git, &s.goal_id, &specs, now)?;
            let problems = tried.errors.iter().map(reason);
            let problems = problems.chain(more.iter().map(hint)).collect();
            let mut violations = draft::violations(&tried.errors, TextOrigin::Model);
            violations.extend(more);
            (specs, violations, problems)
        }
    };
    let rounds = i64::from(round);
    if violations.is_empty() {
        let safety = limit_safety(conn, cx, bp, specs.len(), now)?;
        note_files(conn, &s.goal_id, &tried, now)?;
        let mut plan = draft::preview(&specs, bp, rounds, violations, safety, &tried);
        plan.one_way = one_way(cx.git, &specs);
        skills::of_plan(conn, bp, &specs, &mut plan)?;
        estimate::plan(conn, &mut plan)?;
        return offer(conn, cx, s, &plan, &specs, now);
    }
    if round < PLAN_ROUNDS {
        return note(conn, &s.goal_id, state, problems, now);
    }
    let safety = LimitSafety::Unknown;
    let mut plan = draft::preview(&specs, bp, rounds, violations, safety, &tried);
    plan.one_way = one_way(cx.git, &specs);
    estimate::plan(conn, &mut plan)?;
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

/// What the cards will change that is hard to undo (§27.7).
fn one_way(git: &Canonical, specs: &[CardSpec]) -> Option<Vec<orch_contract::OneWayFlag>> {
    crate::oneway::of_plan(specs, &main_paths(git).unwrap_or_default())
}

/// The bundle a [`Step::Fix`] is about.
fn failed_bundle(conn: &Connection, state: &Drive) -> Result<Option<ProofBundle>> {
    let Some(id) = &state.ask else {
        return Ok(None);
    };
    Ok(load_bundle(conn, ProofSelector::Bundle(id))?)
}

/// Add the cards that repair a failed milestone proof to that milestone, or the commands that
/// the proof lacks (§27.5 `proof_fix_card`). After the last refused answer the person gets the
/// row back.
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
    let missed = failed.artifacts.iter().find(|a| missed(a));
    let first = missed.and_then(|a| a.proof_id.as_deref());
    let first = first.unwrap_or_default();
    let problems = match draft::repair(answer, bp, first, cx.python) {
        Err(why) => malformed(&why),
        Ok(draft::Repair::Commands(steps)) => {
            let next = with_commands(bp, (failed.milestone, first), steps, now);
            // Also a rule that came after the design was confirmed.
            let violations = validate_blueprint(&next);
            if violations.is_empty() {
                return prove_with(conn, cx, &next, &failed, now);
            }
            violations.iter().map(hint).collect()
        }
        Ok(draft::Repair::Cards(Err(errors))) => errors.iter().map(reason).collect(),
        Ok(draft::Repair::Cards(Ok(mut specs))) => {
            for spec in &mut specs {
                spec.milestone = Some(failed.milestone.as_str().to_owned());
                // The goal has its one end-to-end card already.
                spec.end_to_end = false;
            }
            let has = |kind| specs.iter().any(|s| s.kind == kind);
            if has(CardKind::Test) && has(CardKind::Build) {
                // The rules about a whole plan's milestones are not for a repair.
                let (tried, _) = try_plan(conn, cx.git, id, &specs, now)?;
                if tried.ok() {
                    session::add_cards(conn, id, &specs, failed.milestone, now).map_err(refused)?;
                    return forget(conn, id);
                }
                tried.errors.iter().map(reason).collect()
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

/// The design `bp` with `steps` before the proof `first` of `milestone`, in the place of the
/// commands that an earlier repair of the same proof put there. Those are known by their origin,
/// since a proof of the design can have an id like theirs. The design stays confirmed: no proof
/// that a person saw is changed or left out.
fn with_commands(
    bp: &Blueprint,
    (milestone, first): (orch_contract::Milestone, &str),
    steps: Vec<ProofStep>,
    now: f64,
) -> Blueprint {
    let mut next = bp.clone();
    next.version += 1;
    next.hash.clear();
    next.created_at = now;
    let ids: Vec<String> = steps.iter().map(|p| p.proof_id.clone()).collect();
    let origin = |id: &str| format!("contracts.verification.proofs.{id}");
    let start = draft::stored_for(first);
    let earlier = |id: &str| {
        let n = id.strip_prefix(&start);
        n.is_some_and(|n| n.parse::<usize>().is_ok())
            && bp.field_origins.get(&origin(id)) == Some(&FieldOrigin::AiAuto)
    };
    for id in &ids {
        next.field_origins.insert(origin(id), FieldOrigin::AiAuto);
    }
    let proofs = &mut next.contracts.verification.proofs;
    for old in proofs.extract_if(.., |p| earlier(&p.proof_id)) {
        next.field_origins.remove(&origin(&old.proof_id));
    }
    let at = proofs.iter().position(|p| p.proof_id == first);
    let at = at.unwrap_or_default();
    proofs.splice(at..at, steps);
    let mut stages = next.contracts.work.milestones.iter_mut();
    if let Some(stage) = stages.find(|m| m.milestone == milestone) {
        stage.proofs.retain(|id| !earlier(id));
        let at = stage.proofs.iter().position(|id| id == first);
        let at = at.unwrap_or_default();
        stage.proofs.splice(at..at, ids);
    }
    next
}

/// Save `next`, whose commands are new, and prove the milestone of `failed` again with it.
fn prove_with(
    conn: &mut Connection,
    cx: &Context<'_>,
    next: &Blueprint,
    failed: &ProofBundle,
    now: f64,
) -> Result<()> {
    save_blueprint(conn, next).map_err(unreadable)?;
    orch_store::write(conn, |tx| {
        gate::request_rerun(tx, failed, now)?;
        drive::clear(tx, &next.goal_id)?;
        super::engine::event(
            tx,
            "goal_state",
            crate::events::Level::Info,
            &[("goal", &next.goal_id), ("repo", cx.repo)],
            json!({"state": "running", "reason": "commands added before a failed proof"}),
            now,
        )
    })?;
    Ok(())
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
        reason: None,
    }
}

/// What keeps `specs` from launching: intake's rules, then the plan's own, and what intake said
/// of the cards. The paths of a repository that cannot be read are left to the check before each
/// card runs (DN-14).
fn plan_violations(
    conn: &Connection,
    git: &Canonical,
    goal_id: &str,
    (specs, origin): (&[CardSpec], TextOrigin),
    now: f64,
) -> Result<(Vec<Violation>, IntakeResult)> {
    let (tried, more) = try_plan(conn, git, goal_id, specs, now)?;
    let mut violations = draft::violations(&tried.errors, origin);
    violations.extend(more);
    Ok((violations, tried))
}

/// What intake says of the cards, and what is wrong with the plan as a whole.
fn try_plan(
    conn: &Connection,
    git: &Canonical,
    goal_id: &str,
    specs: &[CardSpec],
    now: f64,
) -> Result<(IntakeResult, Option<Violation>)> {
    let base = main_base(git, now);
    let mut tried =
        session::try_intake(conn, goal_id, specs, &[], base.as_ref(), now).map_err(refused)?;
    // A person knows a line of work by its first card. One that this plan starts has none yet.
    let first_card = |lineage: &str| -> Option<String> {
        conn.query_row(
            "SELECT slug FROM cards WHERE lineage_id = ?1 ORDER BY created_at, id LIMIT 1",
            [lineage],
            |r| r.get(0),
        )
        .ok()
    };
    for card in &mut tried.cards {
        card.notes.retain_mut(|note| match note {
            Note::JoinedOldest(lineage, _) => match first_card(lineage) {
                Some(slug) => {
                    *lineage = slug;
                    true
                }
                None => false,
            },
            _ => true,
        });
    }
    Ok((tried, draft::plan_problem(specs).map(plan_violation)))
}

fn main_paths(git: &Canonical) -> Option<Vec<String>> {
    let entries = git.ls_tree(&main_tree(git)?).ok()?;
    let paths = entries.keys().map(|p| p.to_string_lossy().into_owned());
    Some(paths.collect())
}

/// What intake reads of `main`, when git can.
fn main_base(git: &Canonical, now: f64) -> Option<Base> {
    super::engine::base(git, &main_tree(git)?, now).ok()
}

/// Write down which files of main the instructions of accepted cards name outside what the
/// card may use (§3.1). The other notes need no main and are written when the cards are stored.
fn note_files(conn: &mut Connection, goal_id: &str, tried: &IntakeResult, now: f64) -> Result<()> {
    let mut cards = serde_json::Map::new();
    for a in &tried.cards {
        let files: Vec<&Note> = (a.notes.iter())
            .filter(|n| {
                matches!(
                    n,
                    Note::InstructionTestFile(_) | Note::InstructionOutside(_)
                )
            })
            .collect();
        if !files.is_empty() {
            cards.insert(a.card.spec.slug.clone(), json!(files));
        }
    }
    let Some(goal) = read::get_goal(conn, goal_id)?.filter(|_| !cards.is_empty()) else {
        return Ok(());
    };
    Ok(orch_store::write(conn, |tx| {
        super::engine::event(
            tx,
            "goal_state",
            crate::events::Level::Info,
            &[("goal", goal_id), ("repo", &goal.repo_id)],
            json!({"reason": "instructions name other files", "cards": cards}),
            now,
        )
    })?)
}

/// Show an accepted plan on screen 3 and start its countdown (§25.4).
fn offer(
    conn: &mut Connection,
    cx: &Context<'_>,
    s: &Phase0Session,
    plan: &PlanPreview,
    specs: &[CardSpec],
    now: f64,
) -> Result<()> {
    let deadline = goes_on(cx, s).then_some(now + COUNTDOWN_S);
    session::set_plan_preview_with_specs(conn, &s.goal_id, plan, Some(specs), None, deadline, now)
        .map_err(refused)?;
    forget(conn, &s.goal_id)
}

/// Whether the goal may go on without anyone at a screen (§24.3).
fn goes_on(cx: &Context<'_>, s: &Phase0Session) -> bool {
    cx.watched || s.approval_mode == ApprovalMode::Auto
}

/// The plan may use any account, so it spills only when every one of them would (`U20`, `U44`)
/// with what the `cards` of the plan are expected to take (§26.13).
fn limit_safety(
    conn: &Connection,
    cx: &Context<'_>,
    bp: &Blueprint,
    cards: usize,
    now: f64,
) -> Result<LimitSafety> {
    let Some(facts) = cx.facts.filter(|f| !f.quota_accounts.is_empty()) else {
        return Ok(LimitSafety::Unknown);
    };
    let rows = crate::quota::derive_limit_rows(conn, &facts.quota_accounts, now)?;
    let rise = crate::quota::expected_rise(conn, &rows, cards, now)?;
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
        .map(|a| crate::quota::account_safety(&rows, &rise, &a.account, reserve))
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

/// Launch when the countdown of screen 3 ran out (§25.4). One that nobody sees was stopped
/// before this ([`drive::stop_unseen_launches`]).
fn launch_in_time(conn: &mut Connection, cx: &Context<'_>, goal: &Goal, now: f64) -> Result<bool> {
    let s = &goal.session;
    let Some(at) = s.countdown_deadline else {
        return Ok(false);
    };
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
                Some(specs) => {
                    let specs = (&specs[..], TextOrigin::Model);
                    plan_violations(conn, cx.git, &s.goal_id, specs, now)?.0
                }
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

/// `blueprint_export`: a design as the two files the editor opens (§25.2).
pub(crate) fn export_design(bp: &Blueprint) -> Result<(String, String)> {
    draft::export(bp).map_err(|why| Error::Invalid(why.0))
}

/// `blueprint_replace`: the edited files as the next version (§25.2). `None` when `base` is
/// not the version on the screen, or 0 for the empty form. Files that cannot be read change
/// nothing and give what is wrong; a design that breaks a rule is saved and shown with it, as
/// the model's is.
pub(crate) fn replace_design(
    conn: &mut Connection,
    paths: &StatePaths,
    goal_id: &str,
    base: i64,
    toml: &str,
    markdown: &str,
    now: f64,
) -> Result<Option<std::result::Result<Blueprint, Vec<Violation>>>> {
    let goal = load(conn, goal_id)?.ok_or(Error::Invalid("no such goal"))?;
    let shown = match goal.blueprint {
        None => drive::empty_form(conn, goal_id)?,
        shown => shown,
    };
    let Some(last) = shown.filter(|b| b.version == base) else {
        return Ok(None);
    };
    let checks = &last.contracts.verification.checks;
    let python = checks.iter().find_map(|c| match c {
        orch_contract::Check::SmokeCliCheck(c) => c.command.argv.first(),
        _ => None,
    });
    let base = draft::Base {
        goal_id,
        version: last.version + 1,
        approval_mode: last.approval_mode,
        playbook: last.playbook,
        playbook_reason: last.playbook_reason.clone(),
        playbook_auto: last.playbook_auto,
        python: Path::new(python.ok_or(Error::Invalid("the design has no check"))?),
        landing: last.contracts.work.landing.target,
        available: last.contracts.work.landing.available.clone(),
        limits: last.contracts.work.limits.clone(),
        left_out: drive::left_out(conn, goal_id)?,
        stacks: vec![Stack::designed(&last)],
        datasets: datasets(paths, last.playbook),
        strength: apply::guardrails(conn, last.playbook),
        configured: configured(conn, &goal.session)?,
        now,
    };
    let mut next = match draft::edited(toml, markdown, &base) {
        Ok(next) => next,
        Err(violations) => return Ok(Some(Err(violations))),
    };
    keep_choices(&mut next, &last);
    name_skills(conn, &mut next)?;
    let saved = save_blueprint(conn, &next).map_err(unreadable)?;
    // The person's design takes the place of one still being made.
    orch_store::write(conn, |tx| {
        drive::mark_revised(tx, goal_id, last.version, now)?;
        drive::clear(tx, goal_id)
    })?;
    Ok(Some(Ok(saved)))
}

/// `launch_replace_cards`: the person's own card file in place of the plan (§25.4). Gives what
/// is wrong with it, and then nothing changed. `git` is orch's copy of the goal's repository: the
/// file is held against the code there as a model's plan is.
pub(crate) fn replace_cards(
    conn: &mut Connection,
    git: &Canonical,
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
        Err(errors) => return Ok(draft::violations(&errors, TextOrigin::Human)),
    };
    let (violations, tried) =
        plan_violations(conn, git, goal_id, (&specs, TextOrigin::Human), now)?;
    if !violations.is_empty() {
        return Ok(violations);
    }
    let rounds = goal.session.plan.as_ref().map_or(0, |p| p.review_rounds);
    let safety = goal
        .session
        .plan
        .as_ref()
        .map_or(LimitSafety::Unknown, |p| p.limit_safety);
    let mut plan = draft::preview(&specs, bp, rounds, Vec::new(), safety, &tried);
    plan.one_way = one_way(git, &specs);
    skills::of_plan(conn, bp, &specs, &mut plan)?;
    estimate::plan(conn, &mut plan)?;
    // The person is at the screen and starts it (§25.4 `Enter`).
    session::set_plan_preview_with_specs(conn, goal_id, &plan, Some(&specs), None, None, now)
        .map_err(refused)?;
    note_files(conn, goal_id, &tried, now)?;
    forget(conn, goal_id)?;
    Ok(Vec::new())
}

#[cfg(test)]
mod tests;
