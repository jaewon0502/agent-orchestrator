//! Named commands and the installation and continuation checks they share
//! with the resident manager. A named request never advances another card.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use super::cli::{Adapter, CliWorker, Failure, Request, Response, Workspace};
use super::engine::{Engine, Error, Result};
use super::envcache::Project;
use super::places::Places;
use super::ports::{Clock, WorkerFailure};
use super::{applied, backpressure, codec, integrity, readiness, rules};
use crate::admission::Point;
use crate::gitops::{Canonical, Git, GitOptions, check_oid};
use crate::loopback;
use crate::model::{CardKind, CardState, kind_str};
use crate::router::Offering;
use crate::state::{ManagerLock, StatePaths, epoch_now};
use crate::uxview::Shared;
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

pub(super) fn owned(path: &Path, directory: bool) -> bool {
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

/// Whether a signal asked this process to end.
#[must_use]
pub(crate) fn signalled() -> bool {
    STOPPING.load(Ordering::Relaxed)
}

/// Recheck immediately before a supervised child is handed to an adapter.
#[must_use]
pub fn pending_stop(paths: &StatePaths) -> bool {
    signalled()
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

    fn project(&self, workdir: &Path) -> Project {
        self.adapter.project(workdir)
    }

    fn watch(&mut self, watch: &std::sync::Arc<super::turn::Watch>) {
        self.adapter.watch(watch);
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
    lock_state_with(paths, orch_store::migrate_with_report)
}

fn lock_state_with(
    paths: &StatePaths,
    migrate: impl FnOnce(
        &mut orch_store::Connection,
    ) -> std::result::Result<orch_store::MigrateOutcome, orch_store::StoreError>,
) -> Result<(ManagerLock, orch_store::Connection)> {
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
    let mut conn = orch_store::open(paths.db())?;
    let version = orch_store::user_version(&conn)?;
    if version == 0 || version > orch_store::SCHEMA_VERSION {
        return Err(Error::Invalid("manager schema mismatch"));
    }
    if version < orch_store::SCHEMA_VERSION {
        // DESIGN.md §32.1 / 20261216-db-v4.md #15: do not auto-upgrade a V3 database while
        // goals are still waiting for legacy card-file submission.
        if version < 4 {
            let has_needs_cards: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM goals WHERE state = 'needs_cards')",
                    [],
                    |r| r.get(0),
                )
                .map_err(orch_store::StoreError::from)?;
            if has_needs_cards {
                return Err(Error::Invalid(
                    "goals of the earlier orch still wait for a card file (needs_cards; `orch status` \
                     lists them). Give each its cards with the earlier version (`orch card add \
                     <goal> --file <cards.json>`) or drop it there (`orch goal cancel <goal>`), \
                     then start this version again. Nothing was changed",
                ));
            }
        }
        let outcome = migrate(&mut conn)?;
        if outcome.from < 4 && outcome.to >= 4 {
            match &outcome.backup {
                Some(backup) => eprintln!(
                    "orch: upgraded database schema from {} to {} (backup: {}); older Python P1a managers can no longer open this database",
                    outcome.from,
                    outcome.to,
                    backup.display()
                ),
                None => eprintln!(
                    "orch: upgraded database schema from {} to {}; older Python P1a managers can no longer open this database",
                    outcome.from, outcome.to
                ),
            }
        }
    }
    Ok((lock, conn))
}

/// Why a one-shot command refuses a canonical repository.
const CHANGED: &str = "canonical repository changed";

/// The canonical repository of a one-shot command, which has nobody to ask: one that is not
/// as it was last accepted refuses the command. The resident manager stops for it instead
/// ([`integrity`]).
pub(super) fn registered(
    paths: &StatePaths,
    conn: &orch_store::Connection,
    repo: &str,
) -> Result<Canonical> {
    let canonical = canonical(paths, conn, repo)?;
    if !integrity::look(conn, &canonical, repo)?.changes.is_empty() {
        return Err(Error::Invalid(CHANGED));
    }
    Ok(canonical)
}

/// The canonical repository `repo` is registered with, whatever is in it now.
pub(super) fn canonical(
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
    Ok(Canonical::new(git, &path))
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
    measure: &mut dyn FnMut() -> Option<Point>,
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
    measure: &mut dyn FnMut() -> Option<Point>,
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
    if python.is_some()
        && !validate_environment(&conn, &canonical, &c, &config)?
            .changes
            .is_empty()
    {
        return Err(Error::Invalid(CHANGED));
    }
    let Some(adapter) = bind(selected).map_err(|e| {
        Error::Invalid(match e {
            WorkerFailure::LoginRequired => "managed login unavailable",
            WorkerFailure::Drift | WorkerFailure::WrongVersion => "managed CLI changed",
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
    .with_all_offerings(&config.all)
    .with_places(Places::under(measure, &config));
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
    pub measure: &'a mut dyn FnMut() -> Option<Point>,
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
    let local = runner(
        paths,
        python,
        source(conn, repo)?,
        loopback::mocks(conn, repo)?,
    )?;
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

/// The person's folder of a repository.
pub(super) fn source(conn: &orch_store::Connection, repo: &str) -> Result<Option<PathBuf>> {
    Ok(work::get_repo(conn, repo)?.map(|r| r.source_path.into()))
}

pub(super) fn runner(
    paths: &StatePaths,
    python: &Path,
    source: Option<PathBuf>,
    mocks: Vec<orch_contract::MockBoundary>,
) -> Result<super::local::Local> {
    super::local::Local::new(python)
        .map(|runner| {
            runner
                .with_stop(paths)
                .with_source(source)
                .with_mocks(mocks)
        })
        .map_err(|_| Error::Invalid("local pytest preflight failed"))
}

pub(crate) fn full_test(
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

/// Whether no policy was applied since `snapshot` was read, by the measure of
/// [`validate_environment`]: the same files applied anew are a new snapshot too. A person
/// may apply a plan from the human socket while a preflight, a baseline or a check runs
/// (DESIGN.md §27.4): the resident then uses nothing it read or found before, and its next
/// step starts over with the policy applied last. A snapshot that cannot be read is no new
/// policy: [`validate_environment`] refuses it as before.
pub(super) fn policy_current(conn: &orch_store::Connection, snapshot: &applied::Snapshot) -> bool {
    applied::snapshot_of(conn).is_none_or(|s| s == *snapshot)
}

#[cfg(test)]
thread_local! {
    /// Calls of [`validate_environment`] on this thread, for tests that count them.
    pub(super) static ENVIRONMENT_CHECKS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// A baseline or a test can run for a long time. Revalidate before dispatch: the policy must
/// be the one read before, and the answer is how the repository looks now.
pub(super) fn validate_environment(
    conn: &orch_store::Connection,
    git: &Canonical,
    card: &crate::model::Card,
    config: &applied::Config,
) -> Result<integrity::Look> {
    #[cfg(test)]
    ENVIRONMENT_CHECKS.with(|n| n.set(n.get() + 1));
    let active = applied::routes(conn, kind_str(card.spec.kind))?;
    if config.snapshot != active.snapshot {
        return Err(Error::Invalid("repository or applied policy changed"));
    }
    integrity::look(conn, git, &card.repo_id)
}

/// Stop a worker left by an earlier manager (§7.3), so a card never runs beside its own
/// earlier attempt. `pgid` is the worker's recorded group: the store's, else the one the
/// launcher recorded ([`launched_group`]). Group ids are reused, so a process of that
/// group counts as the worker only by what the OS reports for it: our uid, a working
/// directory inside one of `dirs`, and a start no earlier than the attempt's. Its command
/// line is no evidence: Codex, for one, never names its worktree there. True when no
/// worker is left. Without a recorded group nothing ties a process to the attempt's
/// launch, so every process of ours is searched and none is signalled: one in `dirs` since
/// the attempt began may be the worker or someone's editor, and it keeps the attempt
/// unresolved. So does a process whose directory or start cannot be read. Group 0, 1 and
/// the manager's own are never signalled.
///
/// Known limits. Without a recorded group, any process of ours left in the attempt's
/// directory (its worker, or a shell or an editor someone opened there) keeps the manager
/// from starting until that process ends or the attempt's worktree is removed. On Linux
/// so does any process of ours started since the attempt that is not dumpable (a login's
/// sshd session process, ssh-agent, a program run setgid), as its directory cannot be read
/// without ptrace rights. The store's group is trusted as the worker's: if that group
/// ended and its id was reused by a process of ours that works in the attempt's directory
/// and started after the attempt, that process is stopped. The launcher's record also
/// holds the worker's start, so a live process under the worker's id is checked against
/// it, but once that process has ended too, what is left of a group under that id is
/// trusted the same way.
/// A trusted worker launch record (`.worker-<attempt>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Launched {
    pub pgid: i64,
    /// Present when the recorded worker PID is alive with the exact birth time
    /// recorded by the launcher.
    pub live: Option<(i32, u64)>,
}

/// Where an attempt's worker may work.
pub(super) fn worker_dirs(paths: &StatePaths, attempt: &str) -> [PathBuf; 2] {
    ["attempts", "worktrees"].map(|dir| paths.root.join(dir).join(attempt))
}

pub(super) fn stop_orphan(
    pgid: Option<i64>,
    started_at: f64,
    dirs: &[PathBuf],
    trusted: Option<(i32, u64)>,
) -> bool {
    // SAFETY: getpgrp and getuid cannot fail.
    let (own, uid) = unsafe { (libc::getpgrp(), i64::from(libc::getuid())) };
    // Each worker starts a group of its own, so these ids were never one.
    let pgid = pgid
        .and_then(|id| i32::try_from(id).ok())
        .filter(|&id| id > 1 && id != own);
    let trusted_live =
        trusted.filter(|&(tpid, tborn)| matches!(process::born(tpid), Ok(Some(b)) if b == tborn));
    if pgid.is_some_and(|id| group_gone(id.into())) && trusted_live.is_none() {
        return true;
    }
    let dirs: Vec<_> = dirs.iter().filter_map(|dir| resolved(dir)).collect();
    let Ok(table) = crate::peercheck::process_table() else {
        return false;
    };
    let mut saw_trusted = false;
    let mut observed: Vec<Seen> = table
        .values()
        .filter(|row| {
            row.uid == uid
                && (pgid.is_none_or(|id| row.pgid == i64::from(id))
                    || trusted_live.is_some_and(|(tpid, _)| row.pid == i64::from(tpid)))
        })
        .map(|row| {
            if trusted_live.is_some_and(|(tpid, _)| row.pid == i64::from(tpid)) {
                saw_trusted = true;
            }
            match seen(row.pid, pgid, started_at, &dirs, trusted_live) {
                Seen::Unknown if login_session(&table, row) => Seen::Other,
                one => one,
            }
        })
        .collect();
    // If a live trusted worker did not appear in the snapshot table yet is still
    // alive under its recorded birth time, keep the attempt unresolved.
    if !saw_trusted
        && trusted_live
            .is_some_and(|(tpid, tborn)| matches!(process::born(tpid), Ok(Some(b)) if b == tborn))
    {
        observed.push(Seen::Unproven);
    }
    let Some(groups) = worker_groups(observed, own) else {
        return false;
    };
    for &id in &groups {
        // SAFETY: a plain signal to a group identified above as this attempt's worker.
        unsafe {
            libc::killpg(id, libc::SIGKILL);
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if groups.iter().all(|&id| group_gone(id.into())) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Whether `row` is a login someone made, such as over ssh: another user's program forked it
/// (root's sshd) and it still runs that program. The OS hides the directory of such a process,
/// so without this the ssh login that starts the manager again would itself look like a worker
/// left behind. A worker runs a program of its own, and its parent is this manager or whatever
/// takes in orphans.
fn login_session(table: &crate::peercheck::ProcTable, row: &crate::peercheck::ProcRow) -> bool {
    row.ppid > 1
        && table
            .get(&row.ppid)
            .is_some_and(|parent| parent.uid != row.uid && parent.comm == row.comm)
}

// The OS reports a working directory with its links resolved. Resolve the parent only,
// so a link in place of the attempt's own directory is never followed.
fn resolved(dir: &Path) -> Option<PathBuf> {
    Some(dir.parent()?.canonicalize().ok()?.join(dir.file_name()?))
}

/// One process of ours, as the OS reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    /// It ended, or left the group, while it was being read.
    Gone,
    /// Its directory or start could not be read.
    Unknown,
    /// Another directory, or started before the attempt.
    Other,
    /// In the attempt's directory since it began, with no recorded group to tie it to the
    /// attempt's launch: the worker, or a shell or an editor someone opened there.
    Unproven,
    /// The attempt's worker, in this process group.
    Worker(i32),
}

// Linux reports a start to whole seconds of the boot time and clock ticks.
const START_SLACK_S: f64 = 2.0;

fn seen(
    pid: i64,
    group: Option<i32>,
    started_at: f64,
    dirs: &[PathBuf],
    trusted: Option<(i32, u64)>,
) -> Seen {
    let Ok(pid) = i32::try_from(pid) else {
        return Seen::Unknown;
    };
    let is_trusted_live = || {
        trusted.is_some_and(|(tpid, tborn)| {
            tpid == pid && matches!(process::born(pid), Ok(Some(b)) if b == tborn)
        })
    };
    let (start, pgid) = match process::started(pid) {
        Ok(Some(found)) => found,
        Ok(None) => return Seen::Gone,
        Err(()) => return Seen::Unknown,
    };
    if group.is_some_and(|id| id != pgid) {
        return if is_trusted_live() {
            Seen::Unproven
        } else {
            Seen::Gone
        };
    }
    if start + START_SLACK_S < started_at && !is_trusted_live() {
        return Seen::Other;
    }
    match process::cwd(pid) {
        Ok(Some(cwd)) if dirs.iter().any(|dir| cwd.starts_with(dir)) => {
            group.map_or(Seen::Unproven, |_| Seen::Worker(pgid))
        }
        Ok(Some(_)) => {
            if is_trusted_live() {
                Seen::Unproven
            } else {
                Seen::Other
            }
        }
        Ok(None) => Seen::Gone,
        Err(()) => Seen::Unknown,
    }
}

/// The groups to stop, or None to signal nothing: an unreadable or unproven process may
/// be the worker, and a worker in group 0, 1 or the manager's own cannot be stopped safely.
fn worker_groups(seen: impl IntoIterator<Item = Seen>, own: i32) -> Option<BTreeSet<i32>> {
    let mut groups = BTreeSet::new();
    for one in seen {
        match one {
            Seen::Gone | Seen::Other => {}
            Seen::Worker(id) if id > 1 && id != own => {
                groups.insert(id);
            }
            Seen::Worker(_) | Seen::Unknown | Seen::Unproven => return None,
        }
    }
    Some(groups)
}

/// The group of the worker the launcher spawned for this attempt of `card`, from the
/// record it writes beside the store right after the spawn (`.worker-<attempt>`: the
/// manager, card, attempt, worker and its start, the store's device and inode, then the
/// harness unless Codex). The launcher removes the record before it reaps its worker, so
/// one left behind names a worker its manager lost. The worker leads its own group. None
/// unless the record is a private file of ours that names this attempt of `card` in this
/// store. Ids are reused, so none either while a process that started at another time
/// than the record says (or whose start cannot be read) holds the worker's id: the
/// worker's group had ended before the id could go to it. A worker that has ended may
/// have left helpers in its group, so then the record still names that group.
pub(super) fn launched_worker(paths: &StatePaths, card: &str, attempt: &str) -> Option<Launched> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let path = paths.root.join(format!(".worker-{attempt}"));
    if !owned(&path, false) {
        return None;
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .ok()?;
    let mut text = String::new();
    file.take(257).read_to_string(&mut text).ok()?;
    let db = paths.db().symlink_metadata().ok()?;
    let fields: Vec<_> = text.strip_suffix('\n')?.split_ascii_whitespace().collect();
    let [manager, c, a, pid, born, dev, ino, harness @ ..] = fields.as_slice() else {
        return None;
    };
    let pid = pid.parse::<i32>().ok().filter(|&id| id > 1)?;
    if !(text.len() <= 256
        && manager.parse::<u32>().is_ok()
        && *c == card
        && *a == attempt
        && dev.parse::<u64>().ok() == Some(db.dev())
        && ino.parse::<u64>().ok() == Some(db.ino())
        && matches!(harness, [] | ["claude" | "agy"]))
    {
        return None;
    }
    // The launcher records the start on the clock process::born reads.
    let born = born.parse::<u64>().ok()?;
    let live = match process::born(pid) {
        Ok(Some(start)) if start == born => Some((pid, born)),
        Ok(None) => None,
        Ok(Some(_)) | Err(()) => return None,
    };
    Some(Launched {
        pgid: i64::from(pid),
        live,
    })
}

#[cfg(test)]
fn launched_group(paths: &StatePaths, card: &str, attempt: &str) -> Option<i64> {
    launched_worker(paths, card, attempt).map(|l| l.pgid)
}

/// The start (seconds since the epoch) and group of a process, its working directory,
/// and its start as the launcher records it (`born`: mach absolute time on macOS, clock
/// ticks since boot on Linux). `Ok(None)`: it has ended. `Err`: it cannot be read.
#[cfg(target_os = "macos")]
mod process {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    // proc_pidinfo answers 0, and proc_pid_rusage -1, and sets errno when it fails.
    fn failed<T>(read: libc::c_int) -> Result<Option<T>, ()> {
        if read <= 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            Ok(None)
        } else {
            Err(())
        }
    }

    pub(super) fn started(pid: i32) -> Result<Option<(f64, i32)>, ()> {
        // SAFETY: proc_bsdinfo holds only integers and byte arrays: all zeroes is valid.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = libc::c_int::try_from(size_of_val(&info)).map_err(|_| ())?;
        // SAFETY: flavor PROC_PIDTBSDINFO writes at most `size` bytes into this local
        // record and keeps no pointer. A short result is rejected before any field is read.
        let read = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size)
        };
        if read != size {
            return failed(read);
        }
        if info.pbi_status == libc::SZOMB {
            return Ok(None);
        }
        let start = info.pbi_start_tvsec as f64 + info.pbi_start_tvusec as f64 / 1e6;
        Ok(Some((start, i32::try_from(info.pbi_pgid).map_err(|_| ())?)))
    }

    pub(super) fn cwd(pid: i32) -> Result<Option<PathBuf>, ()> {
        // SAFETY: proc_vnodepathinfo holds only integers and byte arrays: all zeroes is valid.
        let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let size = libc::c_int::try_from(size_of_val(&info)).map_err(|_| ())?;
        // SAFETY: as above, for flavor PROC_PIDVNODEPATHINFO.
        let read = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&raw mut info).cast(),
                size,
            )
        };
        if read != size {
            return failed(read);
        }
        let path: Vec<u8> = info
            .pvi_cdir
            .vip_path
            .iter()
            .flatten()
            .map(|&c| c as u8)
            .take_while(|&b| b != 0)
            .collect();
        if path.is_empty() {
            return Err(());
        }
        Ok(Some(PathBuf::from(OsStr::from_bytes(&path))))
    }

    pub(super) fn born(pid: i32) -> Result<Option<u64>, ()> {
        // SAFETY: rusage_info_v0 holds only integers and a byte array: all zeroes is valid.
        let mut info: libc::rusage_info_v0 = unsafe { std::mem::zeroed() };
        // SAFETY: flavor RUSAGE_INFO_V0 writes one rusage_info_v0 into this local record
        // and keeps no pointer.
        let read =
            unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V0, (&raw mut info).cast()) };
        if read != 0 {
            return failed(read);
        }
        // A process that has exited but is not yet reaped reports its exit.
        if info.ri_proc_exit_abstime != 0 {
            return Ok(None);
        }
        match info.ri_proc_start_abstime {
            0 => Err(()),
            start => Ok(Some(start)),
        }
    }
}

#[cfg(target_os = "linux")]
mod process {
    use std::io::ErrorKind;
    use std::path::PathBuf;
    use std::sync::OnceLock;

    fn boot_time() -> Option<f64> {
        static BOOT: OnceLock<Option<f64>> = OnceLock::new();
        *BOOT.get_or_init(|| {
            let stat = std::fs::read_to_string("/proc/stat").ok()?;
            let line = stat.lines().find_map(|l| l.strip_prefix("btime "))?;
            line.trim().parse::<u64>().ok().map(|s| s as f64)
        })
    }

    // The start in clock ticks since boot, and the group.
    fn stat(pid: i32) -> Result<Option<(u64, i32)>, ()> {
        let stat = match std::fs::read(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat,
            // The second when it ends between the open and the read.
            Err(e) if e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) => {
                return Ok(None);
            }
            Err(_) => return Err(()),
        };
        // The command name may hold spaces or ')'. Field 3 follows the last ')'.
        let rest = stat
            .iter()
            .rposition(|&b| b == b')')
            .and_then(|end| stat.get(end + 1..))
            .ok_or(())?;
        let fields: Vec<_> = std::str::from_utf8(rest)
            .map_err(|_| ())?
            .split_ascii_whitespace()
            .collect();
        if matches!(fields.first(), Some(&("Z" | "X" | "x"))) {
            return Ok(None);
        }
        let pgid = fields.get(2).and_then(|f| f.parse().ok()).ok_or(())?; // field 5
        let ticks = fields.get(19).and_then(|f| f.parse().ok()).ok_or(())?; // field 22
        Ok(Some((ticks, pgid)))
    }

    pub(super) fn started(pid: i32) -> Result<Option<(f64, i32)>, ()> {
        let Some((ticks, pgid)) = stat(pid)? else {
            return Ok(None);
        };
        // SAFETY: sysconf has no preconditions.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if hz <= 0 {
            return Err(());
        }
        let boot = boot_time().ok_or(())?;
        Ok(Some((boot + ticks as f64 / hz as f64, pgid)))
    }

    pub(super) fn born(pid: i32) -> Result<Option<u64>, ()> {
        Ok(stat(pid)?.map(|(ticks, _)| ticks))
    }

    pub(super) fn cwd(pid: i32) -> Result<Option<PathBuf>, ()> {
        match std::fs::read_link(format!("/proc/{pid}/cwd")) {
            Ok(path) => Ok(Some(path)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            // Linux denies the link of a process that ends meanwhile, as that of somebody else's.
            Err(_) => match stat(pid) {
                Ok(None) => Ok(None),
                _ => Err(()),
            },
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod process {
    pub(super) fn started(_: i32) -> Result<Option<(f64, i32)>, ()> {
        Err(())
    }

    pub(super) fn cwd(_: i32) -> Result<Option<std::path::PathBuf>, ()> {
        Err(())
    }

    pub(super) fn born(_: i32) -> Result<Option<u64>, ()> {
        Err(())
    }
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

/// What survives the short-lived engines used for different card roles: deadlines, and the
/// merge queue's order.
#[derive(Default)]
pub(super) struct Delays {
    pub later: std::collections::BTreeMap<String, f64>,
    git_failures: u32,
    pub probe_after: Option<f64>,
    overlaps: super::merging::Overlaps,
    /// A review turn finished a goal: compare the source repository (DN-09).
    pub source_due: bool,
    /// The CLI of a verifier that could not start for want of a login.
    pub no_login: Option<String>,
}

impl Delays {
    /// All of it for a review. What stays here is only what tells other cards to wait.
    pub fn lend(&mut self) -> Self {
        let later = self.later.clone();
        std::mem::replace(
            self,
            Self {
                later,
                ..Self::default()
            },
        )
    }
}

pub(super) enum ReviewMode<'a> {
    Named(Finish<'a>),
    Resident {
        judge: &'a mut dyn super::ports::LiveJudge,
        home: Option<&'a Path>,
        delays: &'a mut Delays,
        underway: &'a Shared,
        pump: Option<&'a mut dyn super::ports::Pump>,
    },
}

// Both command modes must validate the same durable worker classification,
// Git objects, local evidence and candidate before any judgment or merge.
pub(super) fn advance(
    context: PhaseContext<'_>,
    c: &crate::model::Card,
    attempt: &str,
    python: Option<&Path>,
    mut finish: Option<ReviewMode<'_>>,
) -> Result<Turn> {
    let mut pump = match &mut finish {
        Some(ReviewMode::Resident { pump, .. }) => pump.take(),
        _ => None,
    };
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
    // What is left of the worker could still write. Another program that has its group id by
    // now, after a restart of the computer for example, is no reason to wait.
    let left = |id| !stop_orphan(Some(id), a.started_at, &worker_dirs(paths, attempt), None);
    if a.pgid.is_some_and(left) || pending_stop(paths) {
        return Ok(Turn::Idle);
    }
    if !matches!(c.state, CardState::Checking | CardState::RedCheck) && mark.blocked() {
        return Err(Error::Invalid("blocked attempt cannot be reviewed"));
    }
    let config = python
        .map(|_| applied::routes(conn, kind_str(c.spec.kind)))
        .transpose()?;
    let full_test = full_test(conn, repo)?;
    // The preflight starts Python, which a loaded host can hold for seconds: people are
    // answered meanwhile, as during the checks themselves.
    let source = source(conn, repo)?;
    let local = match python {
        Some(path) => {
            let mocks = loopback::mocks(conn, repo)?;
            Some(super::ports::aside(pump.as_deref_mut(), conn, || {
                runner(paths, path, source, mocks)
            })?)
        }
        None => None,
    };
    let place = match (&local, &config) {
        (Some(local), Some(config)) => Some(readiness::Place::local(local, &config.snapshot)),
        (None, None) => {
            applied::snapshot_of(conn).and_then(|s| readiness::place(conn, &s, epoch_now()))
        }
        _ => return Err(Error::Invalid("missing local check configuration")),
    };
    let checks = super::checker::Checks {
        paths,
        policy: config.as_ref().map(|c| &c.snapshot),
        place,
        full_test,
        local,
        baselines: super::baseline::Baselines::default(),
        underway: match &finish {
            Some(ReviewMode::Resident { underway, .. }) => (*underway).clone(),
            _ => Shared::default(),
        },
        took: Default::default(),
    };
    let workers = config.as_ref().map_or(&[][..], |c| &c.workers);
    let own_home = std::env::var_os("HOME").map(PathBuf::from);
    let mut engine = Engine::for_phase(conn, repo, canonical, workers, None, clock);
    // A shorter-lived engine takes the pump as its own (the object lifetime shrinks).
    engine.pump = match pump {
        Some(pump) => Some(pump),
        None => None,
    };
    // A stop of everything or of this card, also one answered during the preflight,
    // leaves the card where it is before any check starts (the dispatch's claim reads the
    // stops the same way).
    engine.refresh_routes()?;
    if pending_stop(paths) || engine.stopped("card", card) {
        return Ok(Turn::Idle);
    }
    if matches!(c.state, CardState::Checking | CardState::RedCheck) {
        engine.check_attempt(c, &engine.cards()?, &a, Some(&checks))?;
    }
    if let (Some(finish), Some(config)) = (finish, &config) {
        // Applied from the resident's socket while the check ran: the verifier does not
        // start with the policy read before, and the next turn goes on with the new one.
        if matches!(finish, ReviewMode::Resident { .. })
            && !policy_current(engine.conn, &config.snapshot)
        {
            return Ok(Turn::Idle);
        }
        let look = validate_environment(engine.conn, engine.git, c, config)?;
        if !look.changes.is_empty() {
            let now = engine.now();
            integrity::stop(engine.conn, repo, &look, now)?;
            return Ok(Turn::Idle);
        }
        engine.local = Some(&checks);
        let mut deadlines = None;
        match finish {
            ReviewMode::Named(finish) => {
                engine.home = own_home.as_deref();
                engine.expected_verifier = Some(finish.expected_verifier);
                engine.live_judge = Some(finish.judge);
                let mut places = Places::under(finish.measure, config);
                places.sample(engine.now(), &[]);
                engine.places = Some(places);
            }
            ReviewMode::Resident {
                judge,
                home,
                delays,
                ..
            } => {
                engine.live_judge = Some(judge);
                engine.home = home;
                engine.git_failures = delays.git_failures;
                engine.probe_after = delays.probe_after;
                engine.overlaps = std::mem::take(&mut delays.overlaps);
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
            delays.overlaps = std::mem::take(&mut engine.overlaps);
            delays.later.append(&mut engine.retry_at);
            delays.source_due |= engine.setup.source_due();
            delays.no_login = engine.no_login.take();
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
        // A person skipped it while the counterexamples of the FAIL that held it ran.
        "cancelled" => Ok(Turn::Idle),
        _ => Err(Error::Invalid("unexpected check transition")),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, ExitStatus};
    use std::sync::mpsc::{Receiver, TryRecvError, channel};

    use super::{
        Seen, launched_group, launched_worker, login_session, process, resolved, seen, stop_orphan,
        worker_groups,
    };
    use crate::state::{StatePaths, epoch_now};

    // A worker in its own group that names its directory only as its working directory,
    // reaped on another thread as init would reap an orphan.
    fn orphan(dir: &std::path::Path) -> (i64, Receiver<ExitStatus>) {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exec sleep 60"])
            .current_dir(dir)
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = i64::from(child.id());
        let (done, status) = channel();
        std::thread::spawn(move || done.send(child.wait().unwrap()));
        (pgid, status)
    }

    /// Every process of this user is looked at when a manager opens, and any of them can end at
    /// that moment.
    #[test]
    fn a_process_that_ends_while_it_is_looked_at_is_gone_and_not_unreadable() {
        for _ in 0..300 {
            let mut child = Command::new("/bin/sh").args(["-c", ":"]).spawn().unwrap();
            let pid = i32::try_from(child.id()).unwrap();
            let reaper = std::thread::spawn(move || child.wait().unwrap());
            loop {
                let started = process::started(pid).expect("started");
                let cwd = process::cwd(pid).expect("cwd");
                if started.is_none() && cwd.is_none() {
                    break;
                }
            }
            reaper.join().unwrap();
        }
    }

    #[test]
    fn an_unreadable_process_or_an_unsafe_group_stops_nothing() {
        let own = 4242;
        let found = [Seen::Other, Seen::Worker(7), Seen::Gone, Seen::Worker(9)];
        assert_eq!(worker_groups(found, own), Some([7, 9].into()));
        assert_eq!(worker_groups([], own), Some([].into()));
        assert_eq!(worker_groups([Seen::Worker(7), Seen::Unknown], own), None);
        for group in [0, 1, own] {
            assert_eq!(
                worker_groups([Seen::Worker(7), Seen::Worker(group)], own),
                None
            );
        }
    }

    #[test]
    fn only_the_process_of_a_login_is_told_from_an_unreadable_worker() {
        // pid, ppid, pgid, tpgid, uid, tty, name, pid, arguments: a login over ssh, the shell in it, and a worker that
        // hides its directory, first under its manager and then left to init.
        let table = crate::peercheck::parse_ps(
            "1 0 1 -1 0 ? systemd 1 systemd\n\
             20 1 20 -1 0 ? sshd 20 sshd: me [priv]\n\
             21 20 20 -1 501 ? sshd 21 sshd: me@pts/0\n\
             22 21 22 30 501 pts/0 bash 22 -bash\n\
             30 22 30 30 501 pts/0 orch 30 orch start\n\
             31 30 31 -1 501 ? codex 31 codex exec\n\
             32 1 32 -1 501 ? codex 32 codex exec\n\
             33 20 33 -1 501 ? codex 33 codex exec\n",
        )
        .unwrap();
        let logins: Vec<i64> = table
            .values()
            .filter(|row| row.uid == 501 && login_session(&table, row))
            .map(|row| row.pid)
            .collect();
        assert_eq!(logins, [21]);
    }

    #[test]
    fn only_a_process_in_the_attempts_directory_since_it_began_is_stopped() {
        let root = tempfile::tempdir().unwrap();
        let worktree = root.path().join("A00001");
        let other = root.path().join("A00002");
        std::fs::create_dir(&worktree).unwrap();
        std::fs::create_dir(&other).unwrap();
        // Each attempt begins just before its worker, so only processes started since then
        // are searched. An earlier start would take in every process of this user, and on
        // Linux one that is not dumpable (its directory unreadable) would keep it unresolved.
        let began = epoch_now();
        let (pgid, status) = orphan(&worktree);
        // Another attempt's directory, or a start before this attempt: another program's.
        assert!(stop_orphan(
            Some(pgid),
            began,
            std::slice::from_ref(&other),
            None
        ));
        assert!(stop_orphan(
            Some(pgid),
            began + 3600.0,
            std::slice::from_ref(&worktree),
            None
        ));
        assert_eq!(status.try_recv(), Err(TryRecvError::Empty));
        assert!(stop_orphan(
            Some(pgid),
            began,
            std::slice::from_ref(&worktree),
            None
        ));
        assert_eq!(status.recv().unwrap().signal(), Some(libc::SIGKILL));

        // Without a recorded group, or with group 0 or 1 recorded, nothing ties it to the
        // attempt's launch: it is left alone and the attempt stays unresolved.
        for recorded in [None, Some(0), Some(1)] {
            let began = epoch_now();
            let (pgid, status) = orphan(&worktree);
            assert!(!stop_orphan(
                recorded,
                began,
                std::slice::from_ref(&worktree),
                None
            ));
            assert_eq!(status.try_recv(), Err(TryRecvError::Empty));
            stop(pgid, &status);
        }
    }

    // Stop a group this test started.
    fn stop(pgid: i64, status: &Receiver<ExitStatus>) {
        // SAFETY: a plain signal to the group of a child this test spawned in a group of its own.
        unsafe {
            libc::killpg(i32::try_from(pgid).unwrap(), libc::SIGKILL);
        }
        assert_eq!(status.recv().unwrap().signal(), Some(libc::SIGKILL));
    }

    #[test]
    fn a_later_process_in_the_worktree_is_not_taken_for_an_unrecorded_worker() {
        let root = tempfile::tempdir().unwrap();
        let worktree = root.path().join("A00001");
        let other = root.path().join("A00002");
        std::fs::create_dir(&worktree).unwrap();
        std::fs::create_dir(&other).unwrap();
        let dirs = |dir: &std::path::Path| [resolved(dir).unwrap()];
        // SAFETY: getpgrp cannot fail.
        let own = unsafe { libc::getpgrp() };
        // The attempt began 30 s before someone opened an editor in its worktree. Only the
        // decision runs here: nothing is signalled.
        let began = epoch_now() - 30.0;
        let (pgid, status) = orphan(&worktree);
        let group = i32::try_from(pgid).unwrap();
        let editor = || seen(pgid, None, began, &dirs(&worktree), None);
        // No recorded group: it may be the worker or the editor, so the attempt is held.
        assert_eq!(worker_groups([editor()], own), None);
        assert_eq!(worker_groups([Seen::Other, editor()], own), None);
        // Recorded as the attempt's group, the same process is its worker.
        let worker = seen(pgid, Some(group), began, &dirs(&worktree), None);
        assert_eq!(worker_groups([worker], own), Some([group].into()));
        // In another attempt's directory it is another program's.
        let elsewhere = seen(pgid, None, began, &dirs(&other), None);
        assert_eq!(worker_groups([elsewhere], own), Some([].into()));
        assert_eq!(status.try_recv(), Err(TryRecvError::Empty));
        stop(pgid, &status);
    }

    // A store, and the device and inode that name it in a launcher's record.
    fn store(root: &std::path::Path) -> (StatePaths, u64, u64) {
        use std::os::unix::fs::MetadataExt;
        let paths = StatePaths::new(root);
        std::fs::File::create(paths.db()).unwrap();
        let db = paths.db().symlink_metadata().unwrap();
        (paths, db.dev(), db.ino())
    }

    // Leave `text` at `path` as a crashed manager's launcher leaves its record.
    fn leave(path: &std::path::Path, text: &str, mode: u32) {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::remove_file(path);
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    // The start of a process this test started, as the launcher records it.
    fn born(pid: i64) -> u64 {
        process::born(i32::try_from(pid).unwrap()).unwrap().unwrap()
    }

    #[test]
    fn only_the_launchers_record_of_this_attempt_in_this_store_names_its_group() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let (paths, dev, ino) = store(root.path());
        let record = paths.root.join(".worker-A00001");
        let (pid, status) = orphan(root.path());
        let start = born(pid);
        let group = || launched_group(&paths, "C00001", "A00001");
        let line = format!("41 C00001 A00001 {pid} {start} {dev} {ino}");
        for good in [format!("{line}\n"), format!("{line} agy\n")] {
            leave(&record, &good, 0o600);
            assert_eq!(group(), Some(pid), "{good}");
        }
        assert_eq!(launched_group(&paths, "C00002", "A00001"), None);
        assert_eq!(launched_group(&paths, "C00001", "A00002"), None);
        for bad in [
            line.clone(),
            format!("{line} codex\n"),
            format!("{line} agy x\n"),
            format!("41 C00001 A00001 1 {start} {dev} {ino}\n"),
            format!("41 C00001 A00002 {pid} {start} {dev} {ino}\n"),
            format!("41 C00001 A00001 {pid} {start} {dev} {}\n", ino + 1),
            // The process under the worker's id started at another time.
            format!("41 C00001 A00001 {pid} {} {dev} {ino}\n", start - 1),
            format!("41 C00001 A00001 {pid} {} {dev} {ino}\n", start + 1),
            format!("{line}{}\n", " ".repeat(256)),
        ] {
            leave(&record, &bad, 0o600);
            assert_eq!(group(), None, "{bad}");
        }
        leave(&record, &format!("{line}\n"), 0o640);
        assert_eq!(group(), None);
        let elsewhere = paths.root.join("elsewhere");
        leave(&elsewhere, &format!("{line}\n"), 0o600);
        std::fs::remove_file(&record).unwrap();
        symlink(&elsewhere, &record).unwrap();
        assert_eq!(group(), None);
        // Once the worker has ended, its group may still hold its helpers.
        stop(pid, &status);
        leave(&record, &format!("{line}\n"), 0o600);
        assert_eq!(group(), Some(pid));
    }

    #[test]
    fn a_launch_record_does_not_name_a_later_process_under_its_workers_id() {
        let root = tempfile::tempdir().unwrap();
        let (paths, dev, ino) = store(root.path());
        let worktree = paths.root.join("worktrees").join("A00001");
        std::fs::create_dir_all(&worktree).unwrap();
        let dirs = [resolved(&worktree).unwrap()];
        let record = paths.root.join(".worker-A00001");
        // SAFETY: getpgrp cannot fail.
        let own = unsafe { libc::getpgrp() };
        // The attempt began 30 s before someone opened an editor in its worktree. Its
        // worker has ended and the editor got the worker's id, so the launcher's record
        // names the editor's id with the worker's earlier start. Only the decision runs
        // here: nothing is signalled.
        let began = epoch_now() - 30.0;
        let (pid, status) = orphan(&worktree);
        let editor = || {
            let launched = launched_worker(&paths, "C00001", "A00001");
            seen(
                pid,
                launched.map(|l| i32::try_from(l.pgid).unwrap()),
                began,
                &dirs,
                launched.and_then(|l| l.live),
            )
        };
        leave(
            &record,
            &format!("41 C00001 A00001 {pid} {} {dev} {ino}\n", born(pid) - 1),
            0o600,
        );
        assert_eq!(launched_group(&paths, "C00001", "A00001"), None);
        assert_eq!(worker_groups([editor()], own), None);
        // Under the start the record holds, the same process is the worker.
        leave(
            &record,
            &format!("41 C00001 A00001 {pid} {} {dev} {ino}\n", born(pid)),
            0o600,
        );
        let group = i32::try_from(pid).unwrap();
        assert_eq!(worker_groups([editor()], own), Some([group].into()));
        assert_eq!(status.try_recv(), Err(TryRecvError::Empty));
        stop(pid, &status);
    }

    #[test]
    fn a_trusted_worker_that_left_its_worktree_holds_recovery_until_it_exits() {
        let root = tempfile::tempdir().unwrap();
        let (paths, dev, ino) = store(root.path());
        let worktree = paths.root.join("worktrees").join("A00001");
        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let dirs = [resolved(&worktree).unwrap()];
        let record = paths.root.join(".worker-A00001");
        let began = epoch_now();
        // Worker is alive with its recorded PID and birth time, but changed cwd outside worktree.
        let (pid, status) = orphan(&elsewhere);
        let start = born(pid);
        leave(
            &record,
            &format!("41 C00001 A00001 {pid} {start} {dev} {ino}\n"),
            0o600,
        );
        let launched = launched_worker(&paths, "C00001", "A00001").unwrap();
        let group = i32::try_from(pid).unwrap();
        assert_eq!(launched.pgid, pid);
        assert_eq!(launched.live, Some((group, start)));
        assert_eq!(
            seen(pid, Some(group), began, &dirs, launched.live),
            Seen::Unproven
        );
        // Recovery stays held without signalling a process outside the worktree.
        assert!(!stop_orphan(
            Some(pid),
            began,
            std::slice::from_ref(&worktree),
            launched.live
        ));
        assert_eq!(status.try_recv(), Err(TryRecvError::Empty));

        // Without a matching birth record (reused PGID), the process outside the worktree is
        // left alone and does not block recovery.
        assert_eq!(seen(pid, Some(group), began, &dirs, None), Seen::Other);
        assert!(stop_orphan(
            Some(pid),
            began,
            std::slice::from_ref(&worktree),
            None
        ));
        assert_eq!(status.try_recv(), Err(TryRecvError::Empty));

        // Once the trusted worker actually exits, recovery proceeds cleanly.
        stop(pid, &status);
        let after = launched_worker(&paths, "C00001", "A00001").unwrap();
        assert_eq!(after.live, None);
        assert!(stop_orphan(
            Some(pid),
            began,
            std::slice::from_ref(&worktree),
            after.live
        ));
    }

    #[test]
    fn lock_state_refuses_startup_and_keeps_v3_on_backup_sync_eio() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let wt = root.join("worktrees");
        fs::create_dir(&wt).unwrap();
        fs::set_permissions(&wt, fs::Permissions::from_mode(0o700)).unwrap();
        let paths = StatePaths::new(root.clone());
        {
            let mut conn = orch_store::open(paths.db()).unwrap();
            assert_eq!(orch_store::migrate_to(&mut conn, 3).unwrap(), 3);
        }

        let err = super::lock_state_with(&paths, |conn| {
            orch_store::db::migrate_with_report_and_sync(conn, |_| {
                Err(std::io::Error::from_raw_os_error(libc::EIO))
            })
        })
        .unwrap_err();
        assert!(matches!(
            err,
            super::Error::Store(orch_store::StoreError::Io(_))
        ));
        let ro = orch_store::open_read_only(paths.db()).unwrap();
        assert_eq!(orch_store::user_version(&ro).unwrap(), 3);
        assert!(!root.join("orch.db.v3.bak").exists());
    }
}
