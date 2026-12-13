//! Named commands and the installation and continuation checks they share
//! with the resident manager. A named request never advances another card.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use super::cli::{Adapter, CliWorker, Failure, Request, Response, Workspace};
use super::engine::{Engine, Error, Result};
use super::places::Places;
use super::ports::{Clock, WorkerFailure};
use super::{applied, backpressure, codec, readiness, rules};
use crate::admission::MacPoint;
use crate::gitops::{Canonical, Git, GitOptions, check_oid};
use crate::model::{CardKind, CardState, kind_str};
use crate::router::Offering;
use crate::state::{ManagerLock, StatePaths, epoch_now};
use orch_contract::ids::{Kind, parse_id};
use orch_store::{read, work};

#[derive(Debug, PartialEq, Eq)]
pub enum Turn {
    Idle,
    Checking,
    Judging,
    Pinned,
    Queued,
    Merged,
    Held,
    Retry,
}

pub struct WallClock;
impl Clock for WallClock {
    fn now(&self) -> f64 {
        epoch_now()
    }
}

fn owned(path: &Path, directory: bool) -> bool {
    let Ok(meta) = path.symlink_metadata() else {
        return false;
    };
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    meta.uid() == uid
        && meta.mode() & 0o077 == 0
        && if directory {
            meta.is_dir()
        } else {
            meta.is_file() && meta.nlink() == 1
        }
}

static STOPPING: AtomicBool = AtomicBool::new(false);

extern "C" fn request_stop(_: libc::c_int) {
    STOPPING.store(true, Ordering::Relaxed);
}

/// For a standalone manager process. Before dispatch, decline a new
/// launch on interruption. Once inside the adapter, let it drain or time out
/// and reap its process group before releasing the manager lock.
///
/// # Errors
/// Refuse to dispatch if the process cannot guard its active turn.
pub fn install_stop_handlers() -> Result<()> {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler is permanent and only performs an atomic store.
        // Caught dispositions are reset by exec in the adapter's children.
        let previous =
            unsafe { libc::signal(signal, request_stop as *const () as libc::sighandler_t) };
        if previous == libc::SIG_ERR {
            return Err(Error::Invalid("cannot install manager stop handlers"));
        }
    }
    Ok(())
}

/// Recheck immediately before a supervised child is handed to an adapter.
#[must_use]
pub fn pending_stop(paths: &StatePaths) -> bool {
    STOPPING.load(Ordering::Relaxed)
        || !matches!(paths.stop_request().symlink_metadata(), Err(e) if e.kind()==io::ErrorKind::NotFound)
}

// Materializing a large tree can take time after an attempt is recorded.
// Refuse the final handoff as retryable infrastructure without a strike.
struct Guarded<'a, A> {
    paths: &'a StatePaths,
    adapter: A,
}

impl<A: Adapter> Adapter for Guarded<'_, A> {
    fn workspace(&self, offering: &Offering) -> std::result::Result<Workspace, WorkerFailure> {
        self.adapter.workspace(offering)
    }

    fn invoke(&mut self, request: Request<'_>) -> std::result::Result<Response, Failure> {
        if pending_stop(self.paths) {
            return Err(Failure::Infra(WorkerFailure::Transient));
        }
        self.adapter.invoke(request)
    }
}

/// Dedicated manager-provisioned login slots in numerical order. The CLI
/// supplies neither a login path nor an account directory. A missing set
/// leaves the route unavailable. Never inspect any file inside a slot.
///
/// # Errors
/// A non-private or unreadable directory or an invalid numbered slot.
pub fn codex_homes(paths: &StatePaths) -> Result<Vec<PathBuf>> {
    let parent = paths.root.join("codex-homes");
    let invalid = || Error::Invalid("managed Codex seats unavailable");
    if !owned(&paths.root, true) || !owned(&parent, true) {
        return Err(invalid());
    }
    let mut homes = Vec::new();
    for entry in fs::read_dir(&parent).map_err(|_| invalid())? {
        let entry = entry.map_err(|_| invalid())?;
        let name = entry.file_name();
        let Some(index) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if index == 0 || name.to_str() != Some(&index.to_string()) || !owned(&entry.path(), true) {
            return Err(invalid());
        }
        homes.push((index, entry.path()));
    }
    homes.sort_unstable_by_key(|h| h.0);
    Ok(homes.into_iter().map(|(_, path)| path).collect())
}

#[derive(Clone, Copy)]
enum Phase {
    Worker,
    Check,
    Finish,
}

impl Phase {
    fn accepts(self, state: &str) -> bool {
        match self {
            Self::Worker => matches!(state, "waiting" | "ready"),
            Self::Check => matches!(state, "checking" | "red_check"),
            Self::Finish => matches!(
                state,
                "checking" | "red_check" | "judging" | "queued" | "merging"
            ),
        }
    }
}

struct Installation {
    conn: orch_store::Connection,
    canonical: Canonical,
    card: crate::model::Card,
    _lock: ManagerLock,
}

fn open_phase(
    paths: &StatePaths,
    repo: &str,
    card: &str,
    phase: Phase,
) -> Result<Option<Installation>> {
    let worker = matches!(phase, Phase::Worker);
    if parse_id(repo, Some(Kind::Repo)).is_err()
        || parse_id(card, Some(Kind::Card)).is_err()
        || !paths.root.is_absolute()
    {
        return Err(Error::Invalid(if worker {
            "invalid worker request"
        } else {
            "invalid check request"
        }));
    }
    if pending_stop(paths) {
        return Ok(None);
    }
    let (_lock, conn) = lock_state(paths)?;
    if (worker && crate::control::paused(&conn)?)
        || read::active_stops(&conn)?
            .iter()
            .any(|s| s.scope == "all" || (s.scope == "card" && s.target.as_deref() == Some(card)))
    {
        return Ok(None);
    }
    if !read::list_running_attempts(&conn)?.is_empty()
        || !work::get_committing(&conn, None)?.is_empty()
    {
        return Err(Error::Invalid("manager recovery required"));
    }
    let row = read::get_card(&conn, card)?
        .filter(|r| r.repo_id == repo)
        .ok_or(Error::Invalid("unknown card in repository"))?;
    if !phase.accepts(&row.state)
        || !read::get_goal(&conn, &row.goal_id)?
            .is_some_and(|g| g.repo_id == repo && g.state == "active")
    {
        return Ok(None);
    }
    let c = codec::card_from_row(&row)?;
    let canonical = registered(paths, &conn, repo)?;
    Ok(Some(Installation {
        conn,
        canonical,
        card: c,
        _lock,
    }))
}

pub(super) fn lock_state(paths: &StatePaths) -> Result<(ManagerLock, orch_store::Connection)> {
    let root = &paths.root;
    if !root.is_absolute()
        || !owned(root, true)
        || !owned(&paths.db(), false)
        || !owned(&root.join("worktrees"), true)
    {
        return Err(Error::Invalid("manager state is missing or not private"));
    }
    let lock = ManagerLock::acquire(&paths.manager_lock(), std::process::id())
        .map_err(|_| Error::Invalid("manager lock unavailable"))?;
    let conn = orch_store::open(paths.db())?;
    if orch_store::user_version(&conn)? != orch_store::SCHEMA_VERSION {
        return Err(Error::Invalid("manager schema mismatch"));
    }
    Ok((lock, conn))
}

pub(super) fn registered(
    paths: &StatePaths,
    conn: &orch_store::Connection,
    repo: &str,
) -> Result<Canonical> {
    if parse_id(repo, Some(Kind::Repo)).is_err() {
        return Err(Error::Invalid("invalid repository"));
    }
    let root = &paths.root;
    let path = root.join("repos").join(format!("{repo}.git"));
    if !owned(&root.join("repos"), true)
        || !path.symlink_metadata().is_ok_and(|m| m.is_dir())
        || !work::get_repo(conn, repo)?.is_some_and(|r| Path::new(&r.canonical_path) == path)
    {
        return Err(Error::Invalid("unexpected canonical repository"));
    }
    let git = Git::new(&root.join("gitconfig"), GitOptions::default())
        .map_err(|_| Error::Invalid("local git unavailable"))?;
    let canonical = Canonical::new(git, &path);
    let baseline = read::kv_get(conn, &format!("repo:{repo}:integrity"))?
        .ok_or(Error::Invalid("missing repository integrity baseline"))?;
    if !canonical.check_integrity(&baseline)?.is_empty() {
        return Err(Error::Invalid("canonical repository changed"));
    }
    Ok(canonical)
}

/// Run at most one explicitly named worker. Recheck the full ordered role
/// against the applied registry. Never substitute a different card, route,
/// or account if this request cannot be honored.
///
/// # Errors
/// Refuses invalid state, conflicting ownership, pending recovery, untrusted
/// configuration and invalid CLI bindings. Operational errors are typed and
/// must not be printed verbatim by the executable.
pub fn worker_once<A: Adapter>(
    paths: &StatePaths,
    repo: &str,
    card: &str,
    expected: &str,
    measure: &mut dyn FnMut() -> Option<MacPoint>,
    bind: impl FnOnce(&Offering) -> std::result::Result<Option<A>, WorkerFailure>,
) -> Result<Turn> {
    worker_with_environment(paths, repo, card, expected, None, measure, bind)
}

/// Like worker_once, but optionally require a live local preflight and a
/// collectable baseline on current main before any account can be bound.
///
/// # Errors
/// Refuses invalid registrations, policy, interpreter and worker requests.
pub fn worker_with_environment<A: Adapter>(
    paths: &StatePaths,
    repo: &str,
    card: &str,
    expected: &str,
    python: Option<&Path>,
    measure: &mut dyn FnMut() -> Option<MacPoint>,
    bind: impl FnOnce(&Offering) -> std::result::Result<Option<A>, WorkerFailure>,
) -> Result<Turn> {
    if expected.is_empty() {
        return Err(Error::Invalid("invalid worker request"));
    }
    let Some(Installation {
        mut conn,
        canonical,
        card: c,
        _lock,
    }) = open_phase(paths, repo, card, Phase::Worker)?
    else {
        return Ok(Turn::Idle);
    };
    let worktrees = paths.root.join("worktrees");
    let config = applied::routes(&conn, kind_str(c.spec.kind))?;
    let selected = config
        .workers
        .iter()
        .find(|o| o.id == expected)
        .ok_or(Error::Invalid("worker route not configured for this role"))?;
    let policy = config
        .snapshot
        .files
        .get("policy.toml")
        .map_or("", String::as_str);
    let ready = if let Some(python) = python {
        local_ready(paths, &mut conn, repo, &canonical, python, &config.snapshot)?
    } else {
        readiness::ready(&conn, &config.snapshot, &canonical, repo, epoch_now())
    };
    if !ready
        || (c.spec.kind == CardKind::Build
            && backpressure::blocked(&conn, repo, policy) != Some(false))
        || pending_stop(paths)
    {
        return Ok(Turn::Idle);
    }
    if python.is_some() {
        validate_environment(&conn, &canonical, &c, &config)?;
    }
    let Some(adapter) = bind(selected).map_err(|e| {
        Error::Invalid(match e {
            WorkerFailure::LoginRequired => "managed login unavailable",
            WorkerFailure::Drift => "managed CLI changed",
            _ => "worker binding unavailable",
        })
    })?
    else {
        return Ok(Turn::Idle);
    };
    let mut worker = CliWorker {
        adapter: Guarded { paths, adapter },
        worktrees,
    };
    let mut engine = Engine::for_phase(
        &mut conn,
        repo,
        &canonical,
        &config.workers,
        Some(&mut worker),
        &WallClock,
    )
    .with_verifiers(&config.verifiers)
    .with_places(Places::new(measure, config.mode));
    if pending_stop(paths)
        || !rules::deps_ready(&c, &engine.cards()?)
        || !engine.dispatch_worker(card, expected, paths)?
    {
        return Ok(Turn::Idle);
    }
    let row = read::get_card(&conn, card)?.ok_or(Error::Invalid("card disappeared"))?;
    match row.state.as_str() {
        "checking" => Ok(Turn::Checking),
        "held" => Ok(Turn::Held),
        "ready" | "waiting" => Ok(Turn::Retry),
        _ => Err(Error::Invalid("unexpected worker transition")),
    }
}

/// Resume checks for exactly one recorded turn. The attempt id is required so
/// a delayed request can never act on a newer change. A pause still permits
/// checks, while a stop prevents their application.
///
/// # Errors
/// Refuses unregistered repositories, inconsistent attempt state and read
/// failures. No worker, judge, merge or repository command is dispatched.
pub fn check_once(paths: &StatePaths, repo: &str, card: &str, attempt: &str) -> Result<Turn> {
    resume(paths, repo, card, attempt, None, None)
}

/// Run the named attempt's checks on disposable local copies with the operator's
/// explicit Python executable. This command never calls a model or merges.
///
/// # Errors
/// Requires a valid registered installation and a working local pytest.
pub fn check_local(
    paths: &StatePaths,
    repo: &str,
    card: &str,
    attempt: &str,
    python: &Path,
) -> Result<Turn> {
    resume(paths, repo, card, attempt, Some(python), None)
}

/// An operator names the expected verifier. It cannot override routing.
pub struct Finish<'a> {
    pub expected_verifier: &'a str,
    pub judge: &'a mut dyn super::ports::LiveJudge,
    pub measure: &'a mut dyn FnMut() -> Option<MacPoint>,
}

/// Advance this result through checks, at most one blind judgment, and at
/// most one merge of that same card. May be resumed after a queue wait.
///
/// # Errors
/// Invalid state, unusable tools or a missing trusted verdict. A transport
/// failure must leave the completed worker result available to retry.
pub fn finish_once(
    paths: &StatePaths,
    repo: &str,
    card: &str,
    attempt: &str,
    python: &Path,
    finish: Finish<'_>,
) -> Result<Turn> {
    if finish.expected_verifier.is_empty() {
        return Err(Error::Invalid("missing verifier offering"));
    }
    resume(paths, repo, card, attempt, Some(python), Some(finish))
}

fn local_ready(
    paths: &StatePaths,
    conn: &mut orch_store::Connection,
    repo: &str,
    canonical: &Canonical,
    python: &Path,
    policy: &applied::Snapshot,
) -> Result<bool> {
    let local = runner(paths, python)?;
    let Some(criterion) = full_test(conn, repo)? else {
        return Ok(true);
    };
    let base = canonical.tree_of(crate::mergeq::MAIN_REF)?;
    let key = readiness::full_test_key(&readiness::Place::local(&local, policy), &criterion);
    // r2places `_baseline_tick` and `load_baseline`: a stored collectable
    // baseline of this main tree, interpreter and policy is enough (DN-13).
    if super::baseline::stored(conn, repo, &base, &key)?.is_some() {
        return Ok(true);
    }
    let Ok(run) = local.run(canonical, &base, &criterion, true) else {
        return Ok(false);
    };
    if !run.usable_baseline() || canonical.tree_of(crate::mergeq::MAIN_REF)? != base {
        return Ok(false);
    }
    let now = epoch_now();
    orch_store::write(conn, |tx| {
        super::baseline::save(
            tx,
            repo,
            &base,
            &key,
            std::slice::from_ref(&run.report),
            now,
        )
    })?;
    Ok(true)
}

pub(super) fn runner(paths: &StatePaths, python: &Path) -> Result<super::local::Local> {
    super::local::Local::new(python)
        .map(|runner| runner.with_stop(paths))
        .map_err(|_| Error::Invalid("local pytest preflight failed"))
}

pub(super) fn full_test(
    conn: &orch_store::Connection,
    repo: &str,
) -> Result<Option<crate::criteria::DoneCriterion>> {
    read::kv_get(conn, &format!("repo:{repo}:full_test"))?
        .filter(|v| !v.is_null())
        .as_ref()
        .map(codec::criterion)
        .transpose()
        .map_err(|_| Error::Invalid("invalid full test criterion"))
}

// A baseline or a test can run for a long time. Revalidate before dispatch.
pub(super) fn validate_environment(
    conn: &orch_store::Connection,
    git: &Canonical,
    card: &crate::model::Card,
    config: &applied::Config,
) -> Result<()> {
    let active = applied::routes(conn, kind_str(card.spec.kind))?;
    let baseline = read::kv_get(conn, &format!("repo:{}:integrity", card.repo_id))?
        .ok_or(Error::Invalid("missing repository integrity baseline"))?;
    if config.snapshot != active.snapshot || !git.check_integrity(&baseline)?.is_empty() {
        return Err(Error::Invalid("repository or applied policy changed"));
    }
    Ok(())
}

/// Stop a worker's group left by an earlier manager, as the reference's recovery does:
/// SIGKILL only when one of its processes is ours (same uid) and names `mark` in its
/// command line, since group ids are reused. True when no such group is left. Unlike
/// the reference, an unreadable process table keeps the group unresolved.
pub(super) fn stop_orphan(pgid: i64, marks: &[String]) -> bool {
    if group_gone(pgid) {
        return true;
    }
    let Ok(table) = crate::peercheck::process_table() else {
        return false;
    };
    // SAFETY: getuid cannot fail.
    let uid = i64::from(unsafe { libc::getuid() });
    let ours = table.values().any(|row| {
        row.pgid == pgid && row.uid == uid && marks.iter().any(|m| row.args.contains(m.as_str()))
    });
    if !ours {
        // Another program took the id: the worker itself is gone.
        return true;
    }
    let Ok(id) = i32::try_from(pgid) else {
        return false;
    };
    // SAFETY: a plain signal to a group confirmed above as this user's worker.
    unsafe {
        libc::killpg(id, libc::SIGKILL);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if group_gone(pgid) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    false
}

pub(super) fn group_gone(pgid: i64) -> bool {
    let Ok(id) = i32::try_from(pgid) else {
        return false;
    };
    if id <= 1 {
        return false;
    }
    // SAFETY: signal zero only checks existence. Fail closed on permission errors.
    unsafe {
        libc::kill(-id, 0) == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }
}

fn resume(
    paths: &StatePaths,
    repo: &str,
    card: &str,
    attempt: &str,
    python: Option<&Path>,
    finish: Option<Finish<'_>>,
) -> Result<Turn> {
    let phase = if finish.is_some() {
        Phase::Finish
    } else {
        Phase::Check
    };
    if parse_id(attempt, Some(Kind::Attempt)).is_err() {
        return Err(Error::Invalid("invalid check request"));
    }
    let Some(Installation {
        mut conn,
        canonical,
        card: c,
        _lock,
    }) = open_phase(paths, repo, card, phase)?
    else {
        return Ok(Turn::Idle);
    };
    advance(
        PhaseContext {
            paths,
            conn: &mut conn,
            canonical: &canonical,
            clock: &WallClock,
        },
        &c,
        attempt,
        python,
        finish.map(ReviewMode::Named),
    )
}

pub(super) struct PhaseContext<'a> {
    pub paths: &'a StatePaths,
    pub conn: &'a mut orch_store::Connection,
    pub canonical: &'a Canonical,
    pub clock: &'a dyn Clock,
}

/// Deadlines survive the short-lived engines used for different card roles.
#[derive(Default)]
pub(super) struct Delays {
    pub later: std::collections::BTreeMap<String, f64>,
    git_failures: u32,
    pub probe_after: Option<f64>,
    /// A review turn finished a goal: compare the source repository (DN-09).
    pub source_due: bool,
}

pub(super) enum ReviewMode<'a> {
    Named(Finish<'a>),
    Resident {
        judge: &'a mut dyn super::ports::LiveJudge,
        places: &'a mut dyn super::places::Admission,
        delays: &'a mut Delays,
    },
}

// Both command modes must validate the same durable worker classification,
// Git objects, local evidence and candidate before any judgment or merge.
pub(super) fn advance(
    context: PhaseContext<'_>,
    c: &crate::model::Card,
    attempt: &str,
    python: Option<&Path>,
    finish: Option<ReviewMode<'_>>,
) -> Result<Turn> {
    let PhaseContext {
        paths,
        conn,
        canonical,
        clock,
    } = context;
    let card = c.id.as_str();
    let repo = c.repo_id.as_str();
    if parse_id(attempt, Some(Kind::Attempt)).is_err() {
        return Err(Error::Invalid("invalid saved attempt"));
    }
    let Some(a) = read::list_attempts_for_card(conn, card)?
        .pop()
        .filter(|a| a.id == attempt)
    else {
        return Ok(Turn::Idle);
    };
    let mark = super::end_mark::EndMark::load(conn, attempt)?
        .ok_or(Error::Invalid("missing worker classification"))?;
    let tree = a
        .result_tree
        .as_deref()
        .ok_or(Error::Invalid("missing worker tree"))?;
    let valid_status = match (
        mark.worker_status.as_deref(),
        mark.blocked_reason.as_deref(),
    ) {
        (None | Some("done"), None) => true,
        (Some("blocked"), Some(reason)) => super::worker_status::BLOCKED_REASONS.contains(&reason),
        _ => false,
    };
    if !valid_status
        || (c.state == CardState::RedCheck && c.spec.kind != CardKind::Test)
        || a.counts_as_failure
        || mark.counts_as_failure
        || a.ended_at.is_none()
        || a.outcome.as_deref() != Some("succeeded")
        || a.lineage_id != c.lineage_id
        || a.role != kind_str(c.spec.kind)
        || mark.outcome != orch_contract::Outcome::Succeeded
        || !mark.changed
        || mark.leaked
        || mark.result_tree != a.result_tree
        || tree == a.start_tree
        || [&a.base_sha, &a.start_tree, tree]
            .iter()
            .any(|id| check_oid(id).is_err())
        || canonical.tree_of(tree)? != tree
        || canonical.tree_of(&a.start_tree)? != a.start_tree
        || canonical.rev_parse(&format!("{}^{{commit}}", a.base_sha))? != a.base_sha
        || (c.spec.kind != CardKind::Build && canonical.tree_of(&a.base_sha)? != a.start_tree)
    {
        return Err(Error::Invalid("inconsistent worker classification"));
    }
    if a.pgid.is_some_and(|id| !group_gone(id)) || pending_stop(paths) {
        return Ok(Turn::Idle);
    }
    if !matches!(c.state, CardState::Checking | CardState::RedCheck) && mark.blocked() {
        return Err(Error::Invalid("blocked attempt cannot be reviewed"));
    }
    let config = python
        .map(|_| applied::routes(conn, kind_str(c.spec.kind)))
        .transpose()?;
    let full_test = full_test(conn, repo)?;
    let local = python.map(|path| runner(paths, path)).transpose()?;
    let place = match (&local, &config) {
        (Some(local), Some(config)) => Some(readiness::Place::local(local, &config.snapshot)),
        (None, None) => {
            applied::snapshot_of(conn).and_then(|s| readiness::place(conn, &s, epoch_now()))
        }
        _ => return Err(Error::Invalid("missing local check configuration")),
    };
    let checks = super::checker::Checks {
        paths,
        place,
        full_test,
        local,
        baselines: super::baseline::Baselines::default(),
    };
    let workers = config.as_ref().map_or(&[][..], |c| &c.workers);
    let mut engine = Engine::for_phase(conn, repo, canonical, workers, None, clock);
    if pending_stop(paths) {
        return Ok(Turn::Idle);
    }
    if matches!(c.state, CardState::Checking | CardState::RedCheck) {
        engine.check_attempt(c, &engine.cards()?, &a, Some(&checks))?;
    }
    if let (Some(finish), Some(config)) = (finish, &config) {
        validate_environment(engine.conn, engine.git, c, config)?;
        engine.local = Some(&checks);
        let mut deadlines = None;
        match finish {
            ReviewMode::Named(finish) => {
                engine.expected_verifier = Some(finish.expected_verifier);
                engine.live_judge = Some(finish.judge);
                let mut places = Places::new(finish.measure, config.mode);
                places.sample(engine.now(), &[]);
                engine.places = Some(places);
            }
            ReviewMode::Resident {
                judge,
                places,
                delays,
            } => {
                engine.live_judge = Some(judge);
                engine.admission = Some(places);
                engine.git_failures = delays.git_failures;
                engine.probe_after = delays.probe_after;
                deadlines = Some(delays);
            }
        }
        engine.verifiers = &config.verifiers;
        // Keep the backoffs this pass set even when it ends early or fails.
        let mut review = || -> Result<Option<Turn>> {
            engine.refresh_routes()?;
            if !pending_stop(paths) && !crate::control::paused(engine.conn)? && engine.due(card) {
                let cards = engine.cards()?;
                let current = cards
                    .iter()
                    .find(|c| c.id == card)
                    .ok_or(Error::Invalid("card disappeared"))?;
                if current.state == CardState::Judging {
                    if !engine.has_local_pass(current, &cards, &a, &checks)? {
                        // Prior check evidence is stale or from the non-executing command.
                        let now = engine.now();
                        orch_store::write(engine.conn, |tx| {
                            super::engine::state(tx, current, "checking", now)
                        })?;
                        return Ok(Some(Turn::Checking));
                    }
                    engine.dispatch_judge(current, &cards, &a)?;
                    if current.spec.end_to_end
                        && !engine.interrupted()
                        && !crate::control::paused(engine.conn)?
                    {
                        engine.settle_goals(true, Some(&current.goal_id))?;
                    }
                }
                let row =
                    read::get_card(engine.conn, card)?.ok_or(Error::Invalid("card disappeared"))?;
                if matches!(row.state.as_str(), "queued" | "merging")
                    && !pending_stop(paths)
                    && !crate::control::paused(engine.conn)?
                {
                    engine.refresh_routes()?;
                    engine.advance_queue(Some(card), false)?;
                }
            }
            Ok(None)
        };
        let reviewed = review();
        if let Some(delays) = deadlines {
            delays.git_failures = engine.git_failures;
            delays.probe_after = engine.probe_after;
            delays.later.append(&mut engine.retry_at);
            delays.source_due |= engine.setup.source_due();
        }
        if let Some(turn) = reviewed? {
            return Ok(turn);
        }
    }
    let row = read::get_card(conn, card)?.ok_or(Error::Invalid("card disappeared"))?;
    match row.state.as_str() {
        "checking" | "red_check" => Ok(Turn::Checking),
        "judging" => Ok(Turn::Judging),
        "queued" | "merging" => Ok(Turn::Queued),
        "pinned" => Ok(Turn::Pinned),
        "merged" => Ok(Turn::Merged),
        "held" => Ok(Turn::Held),
        "ready" | "waiting" => Ok(Turn::Retry),
        _ => Err(Error::Invalid("unexpected check transition")),
    }
}
