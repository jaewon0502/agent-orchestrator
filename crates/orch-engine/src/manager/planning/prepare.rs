//! Screen 2 (DESIGN.md §25.3): the preparation of a confirmed design. Its git work and the
//! baseline check run on a thread of their own, so that the screen shows each step as it is
//! done and the manager goes on answering people. The manager's thread stores what came of it.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::Instant;

use orch_contract::{
    ActionKind, Blueprint, DisplayText, FolderInfo, FolderKind, MessageKey, MessageRef,
    PrepareProgress, PrepareStep, Scalar, StepStatus, TextOrigin,
};
use orch_store::work::RepoRow;
use orch_store::write::kv_set;
use orch_store::{Connection, read, v4, work};
use serde_json::json;

use super::{Context, Goal, refused};
use crate::estimate;
use crate::manager::engine::{Error, Result};
use crate::manager::integrity;
use crate::manager::undo::run_seed_check;
use crate::phase0::drive;
use crate::phase0::folder::FolderGuard;
use crate::phase0::seed::{
    KnownMain, SeedError, SeedOutcome, SeedRequest, initial_steps, is_known_main, prepare_seed,
    remember_main, set_step,
};
use crate::phase0::session;
use crate::redact::redact;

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

/// The preparation in progress.
pub(super) struct Preparation {
    goal_id: String,
    repo_id: String,
    seed_check: String,
    news: Receiver<News>,
    steps: Steps,
    cancel: Arc<AtomicBool>,
    began: Instant,
    thread: JoinHandle<Ended>,
}

struct Ended {
    result: SeedResult<SeedOutcome>,
    /// What the baseline check printed last.
    log: Vec<String>,
}

struct Job {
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
        let result = prepare_seed(
            &request,
            self.now,
            |dir| {
                let (passed, printed) = run_seed_check(dir, spec, &self.cancel);
                log = printed;
                Ok(passed)
            },
            |steps| {
                let _ = news.send(News::Steps(steps.to_vec()));
                !self.cancel.load(Ordering::Relaxed)
            },
            &mut AskManager(news),
        );
        Ended { result, log }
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
        if !checkable(Path::new(&repo.source_path), &s.folder) {
            refuse_unchecked(conn, &s.goal_id, now)?;
            return Ok((None, true));
        }
        let repo_id = repo.id.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let job = Job {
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
            news,
            steps: initial_steps(),
            cancel,
            began: Instant::now(),
            thread,
        };
        Ok((Some(started), true))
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
        });
        Ok((heard, progress))
    }

    /// Store what came of it.
    fn finish(mut self, conn: &mut Connection, cx: &Context<'_>, now: f64) -> Result<()> {
        self.news(conn, now)?;
        let took = self.began.elapsed().as_secs_f64();
        let Ended { result, log } = self
            .thread
            .join()
            .map_err(|_| Error::Invalid("the preparation thread failed"))?;
        let error = match result {
            Ok(outcome) => {
                orch_store::write(conn, |tx| {
                    v4::upsert_repo_profile(tx, &outcome.profile)?;
                    let main = Some(outcome.seed_sha.clone());
                    remember_main(tx, &self.repo_id, &[main], now)?;
                    let key = format!("repo:{}:full_test", self.repo_id);
                    if read::kv_get(tx, &key)?.is_none() {
                        let full = json!({
                            "runner": "pytest",
                            "argv": ["pytest"],
                            "expect": {"tests_min": 1, "failed": 0, "skipped": 0},
                        });
                        kv_set(tx, &key, &full, now)?;
                    }
                    Ok(())
                })?;
                estimate::record(conn, "prepare", None, None, took, now);
                let progress = finished(outcome.progress);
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

/// Entries of a folder looked at for a Python file.
const PYTHON_SEARCH: usize = 20_000;

/// The checks run Python with pytest only. A folder that holds code of other languages and no
/// Python, in its manifests or its files, has nothing they could show to work. The person's
/// folder is read: the canonical main is made from it later.
fn checkable(source: &Path, folder: &FolderInfo) -> bool {
    // A shell script helps a project of any language: alone it names none.
    if folder.languages.iter().all(|l| l == "shell")
        || folder.languages.iter().any(|l| l == "python")
    {
        return true;
    }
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
fn refuse_unchecked(conn: &mut Connection, goal_id: &str, now: f64) -> Result<()> {
    let mut steps = initial_steps();
    set_step(&mut steps, PrepareStep::Baseline, StepStatus::Failed);
    let progress = PrepareProgress {
        steps,
        failed_detail: Some(MessageRef {
            key: MessageKey::PrepareDetailCheckFailed,
            args: BTreeMap::from([("check_id".to_owned(), Scalar::Str("python-pytest".into()))]),
            text_args: BTreeMap::new(),
        }),
        log_tail: Vec::new(),
        skipped_detail: None,
    };
    let mut menu = drive::prepare_menu();
    menu.actions
        .retain(|a| a.action != Some(ActionKind::PrepareFixAuto));
    session::update_prepare(conn, goal_id, &progress, Some(&menu), now).map_err(refused)?;
    Ok(())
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
