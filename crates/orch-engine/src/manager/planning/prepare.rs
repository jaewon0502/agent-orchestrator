//! Screen 2 (DESIGN.md §25.3): the preparation of a confirmed design. Its git work, the
//! installation of its packages and the baseline check run on a thread of their own, so that the
//! screen shows each step as it is done and the manager goes on answering people. The manager's
//! thread stores what came of it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::Instant;

use orch_contract::{
    ActionKind, Blueprint, DisplayText, Ecosystem, FolderInfo, FolderKind, GuardrailKind,
    MessageKey, MessageRef, MockBoundary, PackageChange, PrepareProgress, PrepareStep,
    RatchetBaseline, RatchetCount, Scalar, StepStatus, TextOrigin,
};
use orch_store::gates::{self, Counts};
use orch_store::work::RepoRow;
use orch_store::write::kv_set;
use orch_store::{Connection, read, v4, work};
use serde_json::json;

use super::packages::{self, Settled, Wrote};
use super::{Context, Goal, draft, refused, stacks};
use crate::estimate;
use crate::guardrails;
use crate::manager::engine::{Error, Result};
use crate::manager::envcache::{Cache, Failure, Installer, Recipe};
use crate::manager::gate_weakening::Broken;
use crate::manager::undo::run_seed_check;
use crate::manager::worker_status::MissingDependency;
use crate::manager::{codec, guards, integrity, runtime};
use crate::phase0::drive;
use crate::phase0::folder::FolderGuard;
use crate::phase0::seed::{
    Files, KnownMain, SeedError, SeedOutcome, SeedRequest, initial_steps, is_known_main,
    prepare_seed, remember_main, set_step,
};
use crate::phase0::session;
use crate::redact::redact;
use crate::stacks::{Stack, Tools};
use crate::state::StatePaths;
use crate::uxview::StepRun;

type Steps = Vec<(PrepareStep, StepStatus)>;
type SeedResult<T> = std::result::Result<T, SeedError>;

/// Lines of the failed check shown with the menu.
const LOG_LINES: usize = 20;

/// What the thread tells the manager's, which alone writes the database.
enum News {
    /// The steps, whenever one changed.
    Steps(Steps),
    /// Whether the manager put canonical `main` on this commit.
    Known(String, Sender<bool>),
    /// Where canonical `main` may be from now on. The thread waits until it is written down.
    Record(Vec<Option<String>>, Sender<bool>),
}

/// The thread's side of the questions about canonical `main`.
struct AskManager<'a>(&'a Sender<News>);

impl AskManager<'_> {
    fn ask(&self, question: impl FnOnce(Sender<bool>) -> News) -> SeedResult<bool> {
        let (tell, answer) = mpsc::channel();
        self.0
            .send(question(tell))
            .map_err(|_| SeedError::Stopped)?;
        // One that was ended gets no answer.
        answer.recv().map_err(|_| SeedError::Stopped)
    }
}

impl KnownMain for AskManager<'_> {
    fn knows(&mut self, main: &str) -> SeedResult<bool> {
        self.ask(|tell| News::Known(main.to_owned(), tell))
    }

    fn record(&mut self, mains: Vec<Option<String>>) -> SeedResult<()> {
        self.ask(|tell| News::Record(mains, tell)).map(drop)
    }
}

/// The stage a preparation is timed under.
const PREPARE: &str = "prepare";

/// The preparation in progress.
pub(super) struct Preparation {
    goal_id: String,
    repo_id: String,
    seed_check: String,
    stack: Stack,
    mocks: Vec<MockBoundary>,
    news: Receiver<News>,
    steps: Steps,
    cancel: Arc<AtomicBool>,
    began: Instant,
    began_at: f64,
    thread: JoinHandle<Ended>,
}

struct Ended {
    result: SeedResult<SeedOutcome>,
    /// What the baseline check printed last.
    log: Vec<String>,
    guards: Counted,
    /// The packages it wrote into the manifest.
    wrote: Vec<Wrote>,
}

/// What the guardrails of an existing repository find on its main.
#[derive(Default)]
struct Counted {
    /// By tool.
    counts: BTreeMap<String, Counts>,
    /// A tool it has set up is not on this machine, or gave no whole answer.
    absent: bool,
}

/// What a preparation adds to the packages of the project (§25.3 step 3).
struct Wanted {
    stack: Stack,
    /// The packages of the design.
    packages: Vec<MissingDependency>,
    /// The first goal of a repository chooses its test runner.
    first: bool,
    /// What the preparation before wrote for this goal.
    wrote: Vec<Wrote>,
    /// The packages in the designs of other goals.
    others: Vec<MissingDependency>,
}

impl Wanted {
    fn of(
        stack: Stack,
        bp: &Blueprint,
        first: bool,
        wrote: Vec<Wrote>,
        others: Vec<MissingDependency>,
    ) -> Self {
        let packages = &bp.contracts.environment.packages;
        Self {
            stack,
            packages: packages
                .iter()
                .filter(|p| p.source == draft::FROM_DESIGN)
                .map(draft::added)
                .collect(),
            first,
            wrote,
            others,
        }
    }

    /// The test runner, when the project in `folder` has none and this goal is to choose it. It
    /// stays whatever a later design says.
    fn runner(&self, folder: &Path) -> Option<MissingDependency> {
        (self.first && self.stack.lacks_runner(folder)).then(|| MissingDependency {
            ecosystem: self.stack.ecosystem(),
            name: self.stack.runner().to_owned(),
            version_spec: None,
            change: PackageChange::Add,
            reason: String::new(),
        })
    }
}

struct Job {
    paths: StatePaths,
    python: PathBuf,
    tools: Tools,
    wanted: Wanted,
    repo: RepoRow,
    blueprint: Blueprint,
    folder: FolderInfo,
    guard: FolderGuard,
    now: f64,
    cancel: Arc<AtomicBool>,
}

impl Job {
    fn run(&self, news: &Sender<News>) -> Ended {
        let request = SeedRequest {
            repo_id: &self.repo.id,
            // A plain folder became a repository when the person chose `git_init` (§25.1).
            source_kind: match self.folder.kind {
                FolderKind::Plain => FolderKind::Git,
                kind => kind,
            },
            source_repo: Path::new(&self.repo.source_path),
            canonical_repo: Path::new(&self.repo.canonical_path),
            default_branch: &self.repo.default_branch,
            blueprint: &self.blueprint,
            languages: &self.folder.languages,
            manifests: &self.folder.manifests,
            guard: &self.guard,
        };
        let spec = &self.blueprint.contracts.verification;
        let mut log = Vec::new();
        let mut guards = Counted::default();
        let mut wrote = Vec::new();
        let result = prepare_seed(
            &request,
            self.now,
            |dir| {
                let done = self.environment(dir)?;
                Ok(done.map(|(files, of)| {
                    wrote = of;
                    files
                }))
            },
            |dir| {
                let project = Cache::of(&self.paths).project(dir);
                project.attach(dir)?;
                let (passed, printed) = run_seed_check(dir, &project, spec, &self.cancel);
                log = printed;
                if passed {
                    guards = self.guard(dir)?;
                }
                Ok(passed)
            },
            |steps| {
                let _ = news.send(News::Steps(steps.to_vec()));
                !self.cancel.load(Ordering::Relaxed)
            },
            &mut AskManager(news),
        );
        Ended {
            result,
            log,
            guards,
            wrote,
        }
    }

    /// Run the guardrails on the first tree, checked out in `dir` (§25.3 step 4). That of a new
    /// project is clean, or its template is wrong. In an existing one they are counted.
    fn guard(&self, dir: &Path) -> SeedResult<Counted> {
        let mut counted = Counted::default();
        let checks = &self.blueprint.contracts.verification.checks;
        let checks: Vec<_> = guards::of_design(checks).collect();
        if checks.is_empty() {
            return Ok(counted);
        }
        let ratchet = guardrails::ratcheted(&self.blueprint.guardrails);
        let absent = |tool: &str| SeedError::EnvironmentFailed {
            manager: guardrails::tool_name(tool),
            log: Vec::new(),
        };
        let local = runtime::runner(&self.paths, &self.python, None, Vec::new());
        let local = local.map(|local| local.with_tools(self.tools.clone()));
        for check in checks {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(SeedError::Stopped);
            }
            let found = local
                .as_ref()
                .ok()
                .and_then(|l| l.findings_at(dir, check).ok());
            match found {
                Some(found) if ratchet => {
                    let counts = guards::counted(&check.tool, &found.hits);
                    counted.counts.insert(check.tool.clone(), counts);
                    counted.absent |= !found.silent.is_empty() || !found.cut.is_empty();
                }
                Some(found) => {
                    let broken = guards::broken(check, &found.hits);
                    if let Some(first) = broken.first().filter(|_| check.warn_until.is_none()) {
                        return Err(SeedError::GuardrailFailed {
                            kind: check.guardrail_kind,
                            rule: first.rule.clone(),
                            log: broken.iter().map(Broken::text).collect(),
                        });
                    }
                }
                None if ratchet => counted.absent = true,
                None => return Err(absent(&check.tool)),
            }
        }
        Ok(counted)
    }

    /// The packages of the project in `dir`, a checkout of its own, and those the design adds
    /// to them. What is not there yet is installed (§24.2). The dependency files that changed
    /// come back with what is in them for the design, or `None` for a project without packages.
    fn environment(&self, dir: &Path) -> SeedResult<Option<(Files, Vec<Wrote>)>> {
        let stack = self.wanted.stack;
        let manager = |ecosystem: Ecosystem| {
            Installer::keeps(ecosystem, dir).map_or(stack.runner(), Installer::name)
        };
        // Without uv the packages are those of the Python that runs orch, as for the checks.
        let recipes = || {
            let mut found = Recipe::all(dir);
            found.retain(|r| r.installer() != Installer::Uv || self.tools.find("uv").is_some());
            found
        };
        let Wanted {
            packages,
            wrote,
            others,
            ..
        } = &self.wanted;
        let runner = self.wanted.runner(dir);
        let nothing = packages.is_empty() && wrote.is_empty() && runner.is_none();
        if nothing && recipes().is_empty() {
            return Ok(None);
        }
        let Ok(local) = runtime::runner(&self.paths, &self.python, None, Vec::new()) else {
            return Err(SeedError::EnvironmentFailed {
                manager: manager(stack.ecosystem()),
                log: Vec::new(),
            });
        };
        let local = local.with_tools(self.tools.clone());
        let stopped = || self.cancel.load(Ordering::Relaxed) || local.interrupted();
        let failed = |manager, failure: Failure| {
            if stopped() {
                SeedError::Stopped
            } else {
                SeedError::EnvironmentFailed {
                    manager,
                    log: failure.log,
                }
            }
        };
        // A person asked for this preparation.
        Cache::of(&self.paths).forget_failures();
        let mut change = |asked: &MissingDependency| {
            let done = local.change(asked, dir, &stopped);
            done.map(|(_, written)| written)
                .map_err(|why| failed(manager(asked.ecosystem), why))
        };
        let Settled { mut files, wrote } =
            packages::settle(dir, packages, wrote, others, &mut change)?;
        if let Some(runner) = runner.filter(|_| stack.lacks_runner(dir)) {
            files.extend(change(&runner)?);
        }
        for recipe in recipes() {
            // Another language of the project does without: no check needs its packages.
            if let Err(why) = local.install(&recipe, dir, &stopped)
                && recipe.installer().serves(stack)
            {
                return Err(failed(recipe.installer().name(), why));
            }
        }
        if stopped() {
            return Err(SeedError::Stopped);
        }
        Ok(Some((files.into_iter().collect(), wrote)))
    }
}

impl Preparation {
    /// Start the preparation of `goal`, or refuse it before anything is made. `None` when it
    /// has to wait, and after a refusal, which is stored.
    pub(super) fn start(
        conn: &mut Connection,
        cx: &Context<'_>,
        goal: &Goal,
        now: f64,
    ) -> Result<(Option<Self>, bool)> {
        let s = &goal.session;
        // The next commit on main is made from the main this one, or an undo, leaves.
        if cx.undoing || !work::get_committing(conn, Some(cx.repo))?.is_empty() {
            return Ok((None, false));
        }
        let Some(bp) = goal.blueprint.as_ref().filter(|b| b.confirmed.is_some()) else {
            return Ok((None, false));
        };
        let repo = work::get_repo(conn, cx.repo)?.ok_or(Error::Invalid("unknown repository"))?;
        let stack = Stack::designed(bp);
        // This engine runs every check at the top, which is not what a design in folders says.
        if bp.contracts.in_folders() || !stacks(conn, cx, &s.folder)?.contains(&stack) {
            refuse_unchecked(conn, &s.goal_id, now)?;
            return Ok((None, true));
        }
        let repo_id = repo.id.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let first = runtime::full_test(conn, cx.repo)?.is_none();
        let job = Job {
            paths: cx.paths.clone(),
            python: cx.python.to_owned(),
            tools: cx.tools.clone(),
            wanted: Wanted::of(
                stack,
                bp,
                first,
                packages::wrote(conn, &s.goal_id)?,
                packages::of_others(conn, cx.repo, &s.goal_id)?,
            ),
            repo,
            blueprint: bp.clone(),
            folder: s.folder.clone(),
            guard: cx.guard.clone(),
            now,
            cancel: Arc::clone(&cancel),
        };
        let (tell, news) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("orch-prepare".to_owned())
            .spawn(move || job.run(&tell))
            .map_err(|_| Error::Invalid("cannot start the preparation thread"))?;
        let started = Self {
            goal_id: s.goal_id.clone(),
            repo_id,
            seed_check: bp.contracts.verification.seed_check.clone(),
            stack,
            mocks: bp.contracts.environment.external_api_mocks.clone(),
            news,
            steps: initial_steps(),
            cancel,
            began: Instant::now(),
            began_at: now,
            thread,
        };
        Ok((Some(started), true))
    }

    pub(super) fn step(&self) -> StepRun {
        StepRun {
            goal_id: self.goal_id.clone(),
            stage: PREPARE,
            model: None,
            started_at: self.began_at,
        }
    }

    /// End it; [`collect`] still joins it.
    pub(super) fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub(super) fn join(self) {
        self.cancel();
        // Its last question gets no answer.
        drop(self.news);
        let _ = self.thread.join();
    }

    /// Answer the thread, and take its new steps, if any. The last ones wait for the end, which
    /// stores all of it. Returns whether anything was heard.
    fn news(&mut self, conn: &mut Connection, now: f64) -> Result<(bool, Option<PrepareProgress>)> {
        let (mut heard, mut changed) = (false, false);
        for news in self.news.try_iter() {
            heard = true;
            match news {
                News::Steps(steps) => {
                    self.steps = steps;
                    changed = true;
                }
                // Main must not move any more.
                _ if self.cancel.load(Ordering::Relaxed) => {}
                News::Known(main, tell) => {
                    let _ = tell.send(is_known_main(conn, &self.repo_id, Some(&main))?);
                }
                News::Record(mains, tell) => {
                    orch_store::write(conn, |tx| remember_main(tx, &self.repo_id, &mains, now))?;
                    let _ = tell.send(true);
                }
            }
        }
        let open = |s: &StepStatus| matches!(s, StepStatus::Pending | StepStatus::Running);
        let shown = changed && self.steps.iter().any(|(_, s)| open(s));
        let progress = shown.then(|| PrepareProgress {
            steps: self.steps.clone(),
            failed_detail: None,
            log_tail: Vec::new(),
            skipped_detail: None,
            suites_left_out: None,
        });
        Ok((heard, progress))
    }

    /// Store what came of it.
    fn finish(mut self, conn: &mut Connection, cx: &Context<'_>, now: f64) -> Result<()> {
        self.news(conn, now)?;
        let took = self.began.elapsed().as_secs_f64();
        let Ended {
            result,
            log,
            guards,
            wrote,
        } = self
            .thread
            .join()
            .map_err(|_| Error::Invalid("the preparation thread failed"))?;
        let error = match result {
            Ok(mut outcome) => {
                let known = format!("repo:{}:ratchet", self.repo_id);
                let mut measured: BTreeSet<String> = read::kv_get(conn, &known)?
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                orch_store::write(conn, |tx| {
                    if !guards.counts.is_empty() {
                        for (tool, counts) in &guards.counts {
                            if measured.insert(tool.clone()) {
                                gates::start_ratchet(tx, &self.repo_id, counts, now)?;
                            }
                        }
                        kv_set(tx, &known, &json!(measured), now)?;
                    }
                    if guards.absent || !guards.counts.is_empty() {
                        let counts = gates::ratchet(tx, &self.repo_id)?;
                        outcome.profile.verification["ratchet"] = ratchet_of(&counts, now);
                    }
                    v4::upsert_repo_profile(tx, &outcome.profile)?;
                    let main = Some(outcome.seed_sha.clone());
                    remember_main(tx, &self.repo_id, &[main], now)?;
                    let key = format!("repo:{}:full_test", self.repo_id);
                    if read::kv_get(tx, &key)?.is_none() {
                        let full = codec::criterion_value(&self.stack.full_test());
                        kv_set(tx, &key, &full, now)?;
                    }
                    kv_set(tx, &packages::key(&self.goal_id), &json!(wrote), now)?;
                    crate::loopback::keep_mocks(tx, &self.repo_id, &self.mocks, now)
                })?;
                estimate::record(conn, PREPARE, None, None, took, now);
                let mut progress = finished(outcome.progress);
                if guards.absent && progress.skipped_detail.is_none() {
                    progress.skipped_detail = Some(plain(MessageKey::StageNotRunToolMissing));
                }
                session::update_prepare(conn, &self.goal_id, &progress, None, now)
                    .map_err(refused)?;
                return Ok(());
            }
            Err(_) if self.cancel.load(Ordering::Relaxed) => return Ok(()),
            Err(SeedError::MainMoved) => {
                // That stops the queue. The preparation starts again once a person resumes, or
                // at once when it was a merge that moved main meanwhile.
                integrity::intact(conn, cx.git, cx.repo, now)?;
                return Ok(());
            }
            Err(error) => error,
        };
        let Some((detail, log_tail)) = cause(&error, &self.seed_check, &log) else {
            return Ok(());
        };
        let running = |(_, status): &&(PrepareStep, StepStatus)| *status == StepStatus::Running;
        let step = self
            .steps
            .iter()
            .find(running)
            .map_or(PrepareStep::Canonical, |(step, _)| *step);
        set_step(&mut self.steps, step, StepStatus::Failed);
        let progress = PrepareProgress {
            steps: self.steps,
            failed_detail: Some(detail),
            log_tail,
            skipped_detail: None,
            suites_left_out: None,
        };
        let menu = drive::prepare_menu();
        session::update_prepare(conn, &self.goal_id, &progress, Some(&menu), now)
            .map_err(refused)?;
        Ok(())
    }
}

/// Show the steps of the running preparation, and store what came of one that ended. One whose
/// goal went on without it is dropped.
pub(super) fn collect(
    slot: &mut Option<Preparation>,
    conn: &mut Connection,
    cx: &Context<'_>,
    now: f64,
) -> Result<bool> {
    let Some(task) = slot else {
        return Ok(false);
    };
    let wanted = v4::get_goal_v4_meta(conn, &task.goal_id)?.is_some_and(|m| m.phase == "preparing");
    if !wanted {
        task.cancel();
    }
    if !task.thread.is_finished() {
        let (heard, progress) = task.news(conn, now)?;
        if let Some(progress) = progress.filter(|_| !task.cancel.load(Ordering::Relaxed)) {
            session::update_prepare(conn, &task.goal_id, &progress, None, now).map_err(refused)?;
        }
        return Ok(heard);
    }
    if let Some(task) = slot.take() {
        if wanted {
            task.finish(conn, cx, now)?;
        } else {
            task.join();
        }
    }
    Ok(true)
}

/// Why a step failed, and what is shown below that. `None` when none did: a preparation that
/// was ended, or whose `main` a merge moved, does not count, and the goal's next step starts it
/// again.
fn cause(
    error: &SeedError,
    seed_check: &str,
    log: &[String],
) -> Option<(MessageRef, Vec<DisplayText>)> {
    let mut detail = MessageRef {
        key: MessageKey::PrepareDetailGitError,
        args: BTreeMap::new(),
        text_args: BTreeMap::new(),
    };
    let text = match error {
        SeedError::BaselineFailed => {
            detail.key = MessageKey::PrepareDetailCheckFailed;
            detail
                .args
                .insert("check_id".to_owned(), Scalar::Str(seed_check.to_owned()));
            let last = &log[log.len().saturating_sub(LOG_LINES)..];
            return Some((
                detail,
                last.iter()
                    .map(|line| DisplayText::new(redact(line), TextOrigin::Worker))
                    .collect(),
            ));
        }
        SeedError::GuardrailFailed { kind, rule, log } => {
            detail.key = match kind {
                GuardrailKind::Typecheck => MessageKey::PrepareDetailGuardrailFailedTypecheck,
                GuardrailKind::ImportBoundary => {
                    MessageKey::PrepareDetailGuardrailFailedImportBoundary
                }
                GuardrailKind::Unused => MessageKey::PrepareDetailGuardrailFailedUnused,
                _ => MessageKey::PrepareDetailGuardrailFailedLint,
            };
            detail
                .args
                .insert("rule_id".to_owned(), Scalar::Str(rule.clone()));
            let found = log.iter().take(LOG_LINES);
            let found = found.map(|line| DisplayText::new(redact(line), TextOrigin::Engine));
            return Some((detail, found.collect()));
        }
        SeedError::EnvironmentFailed { manager, log } => {
            detail.key = MessageKey::PrepareDetailInstallFailed;
            let manager = DisplayText::new(*manager, TextOrigin::Engine);
            detail.text_args.insert("manager".to_owned(), manager);
            let external = |line: &String| DisplayText::new(line.as_str(), TextOrigin::External);
            return Some((detail, log.iter().map(external).collect()));
        }
        SeedError::InvalidSkeletonPath(path) => {
            detail.key = MessageKey::PrepareDetailPathRule;
            let path = DisplayText::new(path.as_str(), TextOrigin::Model);
            detail.text_args.insert("path".to_owned(), path);
            return Some((detail, Vec::new()));
        }
        SeedError::SameNameOnDisk(paths) => {
            detail.key = MessageKey::PrepareDetailPathRule;
            let paths = DisplayText::new(paths.join(", "), TextOrigin::Human);
            detail.text_args.insert("path".to_owned(), paths);
            return Some((detail, Vec::new()));
        }
        SeedError::Invalid(what) | SeedError::GitFailed(what) => (*what).to_owned(),
        SeedError::BranchMissing(branch) => {
            format!("nothing to fetch: the repository has no branch {branch}")
        }
        SeedError::Io(e) => e.to_string(),
        SeedError::Moved | SeedError::MainMoved | SeedError::Stopped => return None,
    };
    Some((detail, vec![DisplayText::new(text, TextOrigin::Engine)]))
}

/// Stop screen 2 before anything is made. Trying the same preparation again cannot help.
fn refuse_unchecked(conn: &mut Connection, goal_id: &str, now: f64) -> Result<()> {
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
        suites_left_out: None,
    };
    let mut menu = drive::prepare_menu();
    menu.actions
        .retain(|a| a.action != Some(ActionKind::PrepareFixAuto));
    session::update_prepare(conn, goal_id, &progress, Some(&menu), now).map_err(refused)?;
    Ok(())
}

fn plain(key: MessageKey) -> MessageRef {
    MessageRef {
        key,
        args: BTreeMap::new(),
        text_args: BTreeMap::new(),
    }
}

/// `VerificationSpec.ratchet` (§27.8): the baseline as it is when the goal starts.
fn ratchet_of(counts: &Counts, now: f64) -> serde_json::Value {
    let counts = counts.iter().map(|((rule, path), n)| RatchetCount {
        rule_id: rule.clone(),
        path: path.clone(),
        count: *n,
    });
    json!(RatchetBaseline {
        counts: counts.collect(),
        updated_at: now,
    })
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
