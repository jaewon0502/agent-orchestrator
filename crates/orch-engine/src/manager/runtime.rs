//! A single named worker turn or check for an existing manager installation.
//! The command takes IDs only. A tick cannot be substituted here: it can
//! also run checks, consume a verdict and merge unrelated work.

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
    Held,
    Retry,
}

struct WallClock;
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

/// For the standalone worker command only. Before dispatch, decline a new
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
}

impl Phase {
    fn accepts(self, state: &str) -> bool {
        match self {
            Self::Worker => matches!(state, "waiting" | "ready"),
            Self::Check => matches!(state, "checking" | "red_check"),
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
    let root = &paths.root;
    let worktrees = root.join("worktrees");
    if !owned(root, true) || !owned(&paths.db(), false) || !owned(&worktrees, true) {
        return Err(Error::Invalid("manager state is missing or not private"));
    }
    if pending_stop(paths) {
        return Ok(None);
    }
    let _lock = ManagerLock::acquire(&paths.manager_lock(), std::process::id())
        .map_err(|_| Error::Invalid("manager lock unavailable"))?;
    let conn = orch_store::open(paths.db())?;
    if orch_store::user_version(&conn)? != orch_store::SCHEMA_VERSION {
        return Err(Error::Invalid("manager schema mismatch"));
    }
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
    let path = root.join("repos").join(format!("{repo}.git"));
    if !owned(&root.join("repos"), true)
        || !path.symlink_metadata().is_ok_and(|m| m.is_dir())
        || !work::get_repo(&conn, repo)?.is_some_and(|r| Path::new(&r.canonical_path) == path)
    {
        return Err(Error::Invalid("unexpected canonical repository"));
    }
    let git = Git::new(&root.join("gitconfig"), GitOptions::default())
        .map_err(|_| Error::Invalid("local git unavailable"))?;
    let canonical = Canonical::new(git, &path);
    let baseline = read::kv_get(&conn, &format!("repo:{repo}:integrity"))?
        .ok_or(Error::Invalid("missing repository integrity baseline"))?;
    if !canonical.check_integrity(&baseline)?.is_empty() {
        return Err(Error::Invalid("canonical repository changed"));
    }
    Ok(Some(Installation {
        conn,
        canonical,
        card: c,
        _lock,
    }))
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
    if !readiness::ready(&conn, &config.snapshot, &canonical, repo, epoch_now())
        || (c.spec.kind == CardKind::Build
            && backpressure::blocked(&conn, repo, policy) != Some(false))
        || pending_stop(paths)
    {
        return Ok(Turn::Idle);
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
    if parse_id(attempt, Some(Kind::Attempt)).is_err() {
        return Err(Error::Invalid("invalid check request"));
    }
    let Some(Installation {
        mut conn,
        canonical,
        card: c,
        _lock,
    }) = open_phase(paths, repo, card, Phase::Check)?
    else {
        return Ok(Turn::Idle);
    };
    let Some(a) = read::list_attempts_for_card(&conn, card)?
        .pop()
        .filter(|a| a.id == attempt)
    else {
        return Ok(Turn::Idle);
    };
    let mark = super::end_mark::EndMark::load(&conn, attempt)?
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
    let full_test = read::kv_get(&conn, &format!("repo:{repo}:full_test"))?
        .filter(|v| !v.is_null())
        .as_ref()
        .map(codec::criterion)
        .transpose()
        .map_err(|_| Error::Invalid("invalid full test criterion"))?;
    let checks = super::checker::Checks {
        paths,
        place: applied::snapshot_of(&conn).and_then(|s| readiness::place(&conn, &s, epoch_now())),
        full_test,
    };
    let mut engine = Engine::for_phase(&mut conn, repo, &canonical, &[], None, &WallClock);
    let cards = engine.cards()?;
    if pending_stop(paths) {
        return Ok(Turn::Idle);
    }
    engine.check_attempt(&c, &cards, &a, Some(&checks))?;
    let row = read::get_card(&conn, card)?.ok_or(Error::Invalid("card disappeared"))?;
    match row.state.as_str() {
        "checking" | "red_check" => Ok(Turn::Checking),
        "judging" => Ok(Turn::Judging),
        "held" => Ok(Turn::Held),
        "ready" | "waiting" => Ok(Turn::Retry),
        _ => Err(Error::Invalid("unexpected check transition")),
    }
}
