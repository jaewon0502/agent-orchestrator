//! One installation lock, one database writer, and owned claims for local
//! workers. Only the manager thread may apply a completion or advance main.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use orch_store::write::kv_set;
use orch_store::{Connection, read, work};

use super::applied::{self, Config};
use super::attempt::INFRA_LIMIT;
use super::claim::{Claim, StopKind};
use super::end_mark::EndMark;
use super::engine::{CardCache, Engine, Error, Result};
use super::live::{Live, Output};
use super::pinned::follow::{self, After, Followed};
use super::places::Places;
use super::planning::{self, Planner, Planning};
use super::ports::{Clock, Facts, LiveJudge, Pressure, Pump, WorkResult, WorkerFailure};
use super::proofs::Proofs;
use super::runtime::{self, PhaseContext, ReviewMode, Turn};
use super::{backpressure, clis, holds, peaks, rules, stall};
use crate::admission::{MacPoint, Mode, Reservation, ShedCandidate, ShedState, pick_victim};
use crate::criteria::DoneCriterion;
use crate::gitops::Canonical;
use crate::human::handler::{Board, Desk, Ticket};
use crate::human::server::{HumanServer, PeerCheck, ServerOptions, Stopper, live_peer_check};
use crate::model::{Card, CardKind, CardState, HoldKind, kind_str};
use crate::peercheck::HumanCheck;
use crate::phase0::folder::FolderGuard;
use crate::router::Offering;
use crate::state::{ManagerLock, StatePaths, epoch_now, write_heartbeat};
use crate::uxview::EngineFacts;
use crate::uxview::peek::PeekStore;

/// Identifiers are copied from the issued claim by the supervisor.
#[must_use]
pub struct Completion {
    pub card_id: String,
    pub attempt_id: String,
    pub offering_id: String,
    pub result: WorkResult,
}

/// The application owns the threads and account leases. A pool must join
/// outstanding threads on drop, before the installation lock is released.
pub trait Pool {
    type Bound;

    /// Reserve a seat on this exact route. None means it is currently busy.
    ///
    /// # Errors
    /// An unusable binding must never be substituted with a different account.
    fn bind(
        &mut self,
        card: &str,
        offering: &Offering,
    ) -> std::result::Result<Option<Self::Bound>, WorkerFailure>;

    /// # Errors
    /// No thread was started. The manager closes the attempt as infrastructure.
    fn start(
        &mut self,
        bound: Self::Bound,
        claim: Arc<Claim>,
    ) -> std::result::Result<(), WorkerFailure>;

    fn try_join(&mut self) -> Option<Completion>;

    /// Physical footprint by attempt. Absent measurements reserve the full peak.
    fn measurements(&self) -> Vec<(String, i64)> {
        Vec::new()
    }

    /// Process groups of workers that started since the last call, by attempt. The
    /// manager records them so a restart after a crash can stop the orphans.
    fn spawned(&mut self) -> Vec<(String, i64)> {
        Vec::new()
    }

    /// Attempts whose CLI started and passed its init check since the last call: the
    /// §17.3 "stable" signal. Until a new worker is stable for 30 s (or 2 minutes
    /// passed), the next admission waits.
    fn initialized(&mut self) -> Vec<String> {
        Vec::new()
    }

    /// What the CLIs printed since the last call, by attempt and in order. A completion
    /// [`Self::try_join`] gave has all of its output here at the next call.
    fn heard(&mut self) -> Vec<(String, Output)> {
        Vec::new()
    }

    /// A person stopped all work (§11.2) or memory pressure shed this attempt (§17.5):
    /// end its worker process group now. The claim is already marked; the completion
    /// still arrives through [`Self::try_join`] and keeps the partial work for the
    /// next attempt.
    fn cancel(&mut self, _attempt_id: &str) {}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Progress,
    Idle,
    Draining,
    Stopped,
}

struct Running {
    claim: Arc<Claim>,
    config: Config,
    /// What admission set aside for it.
    peak: i64,
    /// The most it was measured to take so far; 0 before the first measurement.
    seen: i64,
    pressure: Pressure,
    /// The version of the CLI it runs.
    cli: Option<String>,
}

// Only a collectable pre-dispatch baseline can be shared by waiting
// workers. Neither acceptance nor the merge recheck uses this shortcut.
#[derive(PartialEq)]
struct Baseline {
    tree: String,
    environment: String,
    policy: String,
    full: DoneCriterion,
}

/// What the preflight's [`Resident::ready`] found, and whether it ran the repository's own
/// code to find it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Readiness {
    /// Ready without running the repository's code: there is no full test, or a usable
    /// baseline of this main tree, interpreter and policy is already known.
    Known,
    /// The full test just ran on main as a usable baseline.
    Ran,
    /// The full test just ran on main and is no usable baseline, or main moved meanwhile.
    Unusable,
    /// A full stop ended the run of the full test, which therefore says nothing about main.
    Stopped,
}

// Persist the human request before recovery or completion processing. Keep
// the file visible to already issued claims until the final handoff has ended.
fn record_stop(paths: &StatePaths, conn: &mut Connection, now: f64) -> Result<bool> {
    let stopped = read::active_stops(conn)?.iter().any(|s| s.scope == "all");
    match paths.stop_request().symlink_metadata() {
        Ok(meta) if meta.is_file() => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(stopped),
        _ => return Err(Error::Invalid("invalid stop request")),
    }
    if !stopped {
        let running = read::list_running_attempts(conn)?.len() as i64;
        orch_store::write(conn, |tx| {
            crate::control::stop(tx, "all", None, running, now)
                .map(|_| ())
                .map_err(|_| orch_store::StoreError::Invalid("cannot record manager stop"))
        })?;
    }
    Ok(true)
}

/// Minimum seconds between retrying a blocked `undo_goal_pending` landing-branch sync on
/// ordinary ticks so a persistent source-repo block (e.g. checked-out/dirty/diverged branch)
/// does not spawn git on every step.
const UNDO_LANDING_RETRY_INTERVAL: f64 = 10.0;

/// How soon a waiting manager sees that the checks of an accepted action have ended.
const CHECKS_POLL: Duration = Duration::from_millis(50);

/// Seconds between two looks for lost logins, and for something to tell the person outside
/// the screen.
const LOOK_EVERY: f64 = 5.0;

/// The values the person stored, by their dates, and the name the webhook address is kept under.
type Kept = (Vec<(String, f64)>, String);

/// How soon a kept value that could not be read, as behind a locked keychain, is read again.
const MASK_AGAIN: f64 = 600.0;

/// Seconds between two heartbeats while a step waits for a check, a review or the baseline run.
const BEAT_EVERY: f64 = 5.0;

/// How often the CLIs on PATH are looked at, and how soon again while one has no copy to run
/// or was just followed (§4.7).
const CLIS_EVERY: f64 = 6.0 * 3600.0;
const CLIS_SOON: f64 = 600.0;

/// Seconds a foreground manager without a screen or anything to do stays (§26.7).
const UNWATCHED_END: f64 = 60.0;
/// How often an open screen is noted, and after how long without one a summary is written
/// (§26.6): the short one and the morning's.
const SEEN_EVERY_S: f64 = 60.0;
const AWAY_S: f64 = 1800.0;
const MORNING_S: f64 = 6.0 * 3600.0;

/// The guard of undo recovery before the human socket is bound: the state root, as the human
/// board's own guard holds it, so recovery runs no git in a source repository inside it.
fn source_guard(paths: &StatePaths) -> FolderGuard {
    FolderGuard {
        forbidden_roots: vec![paths.root.clone()],
        home: std::env::var_os("HOME").map(PathBuf::from),
    }
}

/// A foreground supervisor for one registered repository. The pool is
/// deliberately dropped first and the installation lock last.
pub struct Resident<'a, P> {
    pool: P,
    running: BTreeMap<String, Running>,
    conn: Connection,
    git: Arc<Canonical>,
    paths: StatePaths,
    repo: String,
    python: PathBuf,
    worktrees: PathBuf,
    clock: &'a dyn Clock,
    places: Places<'a>,
    delays: runtime::Delays,
    /// Hourly board checks and source comparisons (core.py `_setup_tick`).
    setup: super::setup::Setup,
    /// The last card read, lent to every step engine. They all use `conn`, the one
    /// connection this resident keeps for its whole life, and `repo`.
    cards: CardCache,
    baseline: Option<Baseline>,
    baseline_retry: Option<f64>,
    binding_retry: BTreeMap<String, f64>,
    /// It ends for good: asked to by the program, or after an error a step cannot recover from.
    ending: bool,
    /// A person's full stop stands. It ends the manager too, unless the person lifts it first.
    full_stop: bool,
    /// Foreground lease loss was observed, but durably recording `paused` in SQLite failed.
    /// While set, dispatch stays blocked and subsequent `sync_lease` calls retry the pause
    /// write before advancing `facts.lease` to `LeaseState::Lost`.
    lease_loss_pause_pending: bool,
    /// Since when no screen was there and nothing went on ([`Self::end_unwatched`]).
    unwatched_since: Option<f64>,
    /// That was long enough to end the manager, unless a person comes back first.
    unwatched: bool,
    /// Earliest timestamp to retry a blocked `undo_goal_pending` landing-branch sync on ticks.
    undo_landing_retry_after: Option<f64>,
    /// What undo recovery checks the person's source repository against before it runs git
    /// there, as landing does ([`source_guard`]): the human board's guard once
    /// [`Resident::serve_humans`] bound the socket.
    source_guard: FolderGuard,
    /// When `ux:last_seen_at` was last written ([`Self::note_viewer`]).
    seen_at: f64,
    /// The run mode the background jobs were last looked at in, whether the screen had gone,
    /// and when to look again.
    jobs_seen: Option<(orch_contract::RunMode, bool, f64)>,
    /// When to look next for a login that was lost or came back.
    logins_at: f64,
    /// When to look at the CLIs on PATH next, and the look that is on.
    clis_at: f64,
    clis: Option<JoinHandle<Vec<(String, Followed)>>>,
    /// The kept values that were last read to be masked, and when to read them again: never
    /// once all of them were read.
    masked: Option<(Kept, f64)>,
    /// When to look next for something to tell the person outside the screen.
    tell_at: f64,
    telling: Option<std::thread::JoinHandle<()>>,
    /// The human socket, once [`Resident::serve_humans`] bound it. Stopped before the lock
    /// goes.
    humans: Option<Humans>,
    /// The process group of each running attempt whose worker reported one.
    pgids: BTreeMap<String, i64>,
    groups: Groups,
    /// Screens 0 to 3, once [`Resident::with_planner`] connected a planner. Its thread is
    /// joined before the lock goes.
    planning: Planning,
    proofs: Proofs,
    live: Live,
    _lock: ManagerLock,
}

/// The process groups the manager started and that still run, for the human socket's peer
/// check (DESIGN.md §2.1; the reference's `_spawned_pgids`): its workers', updated as soon as
/// a step dispatches or collects one, and those of judges and other jobs that join with
/// [`Groups::enter`] while they run. One that left the manager's process tree is still known
/// by its group.
#[derive(Clone, Debug, Default)]
pub struct Groups(Arc<Mutex<Members>>);

#[derive(Debug, Default)]
struct Members {
    workers: BTreeSet<i64>,
    others: BTreeMap<u64, i64>,
    next: u64,
}

impl Groups {
    #[must_use]
    pub fn current(&self) -> BTreeSet<i64> {
        let members = self.lock();
        let mut all = members.workers.clone();
        all.extend(members.others.values().copied());
        all
    }

    /// Count `pgid` among the manager's groups until the returned guard drops: a judge's CLI
    /// or another job the manager started outside its worker pool.
    #[must_use]
    pub fn enter(&self, pgid: i64) -> Member {
        let mut members = self.lock();
        members.next += 1;
        let id = members.next;
        members.others.insert(id, pgid);
        Member {
            groups: self.clone(),
            id,
        }
    }

    fn set(&self, groups: BTreeSet<i64>) {
        self.lock().workers = groups;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Members> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One group in [`Groups`] until it drops.
#[derive(Debug)]
pub struct Member {
    groups: Groups,
    id: u64,
}

impl Drop for Member {
    fn drop(&mut self) {
        self.groups.lock().others.remove(&self.id);
    }
}

/// A resident's human socket: the server thread and the manager thread's end of its inbox.
struct Humans {
    /// When the socket opened: a screen is expected within a lease's time.
    since: Instant,
    desk: Desk,
    facts: EngineFacts,
    stopper: Stopper,
    thread: Option<std::thread::JoinHandle<std::io::Result<()>>>,
}

impl Humans {
    /// What answers people while a step of the manager of `paths` waits.
    fn answering<'b>(
        &'b self,
        paths: &StatePaths,
        clock: &'b dyn Clock,
        running: i64,
    ) -> Answering<'b> {
        Answering {
            desk: &self.desk,
            facts: &self.facts,
            clock,
            running,
            lease: self.facts.lease,
            heartbeat: paths.heartbeat(),
            beat_at: f64::NEG_INFINITY,
        }
    }
}

impl Drop for Humans {
    fn drop(&mut self) {
        // Their processes end while the socket closes.
        self.desk.board().end_checks();
        // Whoever still waits for the manager is answered without it before the server
        // shuts the connections, which would lose the answer: a person who asked for a
        // full stop would then leave its file a second time.
        self.desk.close();
        self.stopper.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.desk.board().drop_checks();
    }
}

/// Answers people from inside a check, a verifier's wait or the baseline run before a
/// dispatch. Checks and verifiers run only once every worker was collected; the baseline
/// run may have workers running, counted in `running`.
struct Answering<'b> {
    desk: &'b Desk,
    facts: &'b EngineFacts,
    clock: &'b dyn Clock,
    running: i64,
    /// The lease the feed shows.
    lease: orch_contract::LeaseState,
    /// The file that says the manager is alive, and when it said so last: the wait can be far
    /// longer than the watchdog's patience.
    heartbeat: PathBuf,
    beat_at: f64,
}

impl<'b> Answering<'b> {
    /// The step's facts with `lease` in place of the one it started with.
    fn facts_with(&self, lease: orch_contract::LeaseState) -> Cow<'b, EngineFacts> {
        if lease == self.facts.lease {
            return Cow::Borrowed(self.facts);
        }
        Cow::Owned(EngineFacts {
            lease,
            ..self.facts.clone()
        })
    }
}

impl Pump for Answering<'_> {
    fn begin(&mut self, conn: &mut Connection) {
        // A feed that cannot be read now is brought up to date after the step.
        let _ = self
            .desk
            .board()
            .publish(conn, self.facts, self.clock.now());
    }

    fn serve(&mut self, conn: &mut Connection, wait: Duration) {
        use orch_contract::{LeaseState, RunMode};
        let now = self.clock.now();
        if (now - self.beat_at).abs() >= BEAT_EVERY {
            self.beat_at = now;
            // One that cannot be written now is written again in a moment.
            let _ = write_heartbeat(&self.heartbeat, std::process::id(), now);
        }
        let board = self.desk.board();
        // A screen renews its lease only once the feed shows it, and this step can take longer
        // than a lease lasts. The pause for a lost one is recorded after the step.
        let lease = board.lease_state();
        if lease != self.lease && lease != LeaseState::NotUsed {
            // Before anything is settled: checks that have passed are not applied either.
            if lease == LeaseState::Lost
                && board.live_run_mode(conn, self.facts) == RunMode::Foreground
            {
                board.end_checks();
            }
            let facts = self.facts_with(lease);
            if board.publish(conn, &facts, self.clock.now()).is_ok() {
                self.lease = lease;
            }
        }
        // What follows brings the feed up to date too, and must not take that lease back.
        let facts = self.facts_with(self.lease);
        if let Some(ticket) = self.desk.next(wait) {
            let now = self.clock.now();
            reply(self.desk, &facts, conn, ticket, self.running, now);
        }
        board.settle_action(conn, &facts, self.clock.now());
    }

    fn needs_main(&self) -> bool {
        self.desk.board().undoing()
    }
}

/// Record a durable lease-loss pause when a foreground screen transitions into `LeaseState::Lost`
/// (DESIGN.md §27.6). Returns `true` when the transition triggered a write.
fn pause_on_foreground_lease_loss(
    conn: &mut Connection,
    prev: orch_contract::LeaseState,
    next: orch_contract::LeaseState,
    run_mode: orch_contract::RunMode,
    now: f64,
) -> Result<bool> {
    if prev != orch_contract::LeaseState::Lost
        && next == orch_contract::LeaseState::Lost
        && run_mode == orch_contract::RunMode::Foreground
    {
        orch_store::write(conn, |tx| {
            crate::control::pause_for_lease_loss(tx, now)
                .map_err(|_| orch_store::StoreError::Invalid("cannot record lease-loss pause"))
        })?;
        return Ok(true);
    }
    Ok(false)
}

/// Answer one action on the manager thread ([`crate::human::handler::Board::answer`]): the
/// feed shows what
/// it did before the answer goes out.
///
/// A full stop that this lifts takes its request file along: read again while the stopped
/// workers end, the file would record the stop a second time.
fn reply(
    desk: &Desk,
    facts: &EngineFacts,
    conn: &mut Connection,
    ticket: Ticket,
    running: i64,
    now: f64,
) {
    let stopped = |conn: &Connection| crate::control::has_full_stop(conn).unwrap_or(false);
    let was_stopped = stopped(conn);
    // A stop pressed meanwhile leaves its file after this, or has its ticket waiting.
    let file = was_stopped.then(|| desk.board().stop_file());
    ticket.answer(|req| desk.board().answer(conn, facts, req, running, now));
    if let Some(path) = file.as_ref().and_then(|f| f.as_ref())
        && !stopped(conn)
    {
        remove_stop_request(path);
    }
}

fn remove_stop_request(path: &Path) {
    if path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        let _ = std::fs::remove_file(path);
    }
}

impl<'a, P: Pool> Resident<'a, P> {
    /// Recover committed work before allowing any new dispatch. A possibly
    /// live child of a previous manager must be reconciled by its supervisor.
    ///
    /// # Errors
    /// A busy or invalid installation, an unresolved process, or failed recovery.
    pub fn open(
        paths: &StatePaths,
        repo: &str,
        python: &Path,
        pool: P,
        measure: &'a mut dyn FnMut() -> Option<MacPoint>,
        clock: &'a dyn Clock,
    ) -> Result<Self> {
        if !python.is_absolute() {
            return Err(Error::Invalid("an absolute Python executable is required"));
        }
        let (lock, mut conn) = runtime::lock_state(paths)?;
        let full_stop = record_stop(paths, &mut conn, clock.now())?;
        let git = Arc::new(runtime::registered(paths, &conn, repo)?);
        if work::get_committing(&conn, None)?
            .iter()
            .any(|row| row.repo_id != repo)
        {
            return Err(Error::Invalid("another repository needs merge recovery"));
        }
        let worktrees = paths.root.join("worktrees");
        let unresolved = || Error::Invalid("unresolved worker from an earlier manager");
        let mut left = Vec::new();
        for attempt in read::list_running_attempts(&conn)? {
            if crate::gitops::check_attempt_id(&attempt.id).is_err() {
                return Err(unresolved());
            }
            let Some(card) = read::get_card(&conn, &attempt.card_id)?.filter(|c| c.repo_id == repo)
            else {
                return Err(unresolved());
            };
            let dirs = [
                paths.root.join("attempts").join(&attempt.id),
                worktrees.join(&attempt.id),
            ];
            let present = !matches!(dirs[1].symlink_metadata(), Err(e) if e.kind()==std::io::ErrorKind::NotFound);
            // A worker starts only once its directory exists. Its group is the one the store
            // recorded, else the one the launcher recorded at the spawn. Without either, a
            // process of ours in that directory keeps the attempt unresolved.
            let launched = runtime::launched_worker(paths, &attempt.card_id, &attempt.id);
            let pgid = attempt.pgid.or(launched.map(|l| l.pgid));
            let trusted_live = launched.and_then(|l| l.live);
            if (pgid.is_some()
                || trusted_live.is_some()
                || (present && EndMark::load(&conn, &attempt.id)?.is_none()))
                && !runtime::stop_orphan(pgid, attempt.started_at, &dirs, trusted_live)
            {
                return Err(unresolved());
            }
            if present {
                left.push((card, attempt.id));
            }
        }
        let mut undo_landing_retry_after = None;
        let source_guard = source_guard(paths);
        if orch_store::user_version(&conn)? >= 4 {
            // Reconcile pending undo reverts BEFORE `engine.recover()` so `settle_committing`
            // never mistakes a `revert_of` committing row for an ordinary card merge.
            let now = clock.now();
            let recovered = crate::manager::undo::recover_pending_reverts(
                &mut conn,
                repo,
                &git.path,
                &source_guard,
                now,
            )
            .map_err(|err| match err {
                crate::manager::undo::UndoError::Store(e) => Error::Store(e),
                _ => Error::Invalid("cannot recover pending undo reverts"),
            })?;
            if !recovered.blocked_landing_sync_goals.is_empty() {
                undo_landing_retry_after = Some(now + UNDO_LANDING_RETRY_INTERVAL);
            }
        }
        orch_store::write(&mut conn, |tx| {
            super::worker_failure::login_found(tx, None, clock.now())
        })?;
        let mut engine = Engine::for_phase(&mut conn, repo, &git, &[], None, clock);
        engine.worktrees = Some(&worktrees);
        // No worker is left in these directories: keep them for inspection and sweep them
        // later, like a failed final snapshot's.
        for (card, id) in &left {
            engine.record_kept_worktree(&super::codec::card_from_row(card)?, id)?;
        }
        engine.recover()?;
        Ok(Self {
            pool,
            running: BTreeMap::new(),
            conn,
            git,
            paths: paths.clone(),
            repo: repo.into(),
            python: python.into(),
            worktrees,
            clock,
            places: Places::new(measure, Mode::Max),
            delays: runtime::Delays::default(),
            setup: super::setup::Setup::for_state(paths),
            cards: CardCache::default(),
            baseline: None,
            baseline_retry: None,
            binding_retry: BTreeMap::new(),
            ending: false,
            full_stop,
            lease_loss_pause_pending: false,
            unwatched_since: None,
            unwatched: false,
            undo_landing_retry_after,
            source_guard,
            seen_at: 0.0,
            jobs_seen: None,
            logins_at: 0.0,
            clis_at: 0.0,
            clis: None,
            masked: None,
            tell_at: 0.0,
            telling: None,
            humans: None,
            pgids: BTreeMap::new(),
            groups: Groups::default(),
            planning: Planning::default(),
            proofs: Proofs::default(),
            live: Live::default(),
            _lock: lock,
        })
    }

    /// Let the manager take new goals through screens 0 to 3 by itself (§25.1-§25.4), with
    /// `planner` for the model calls.
    #[must_use]
    pub fn with_planner(mut self, planner: Box<dyn Planner>) -> Self {
        self.planning.connect(planner);
        self
    }

    /// The running workers' process groups, kept current after each step.
    #[must_use]
    pub fn groups(&self) -> Groups {
        self.groups.clone()
    }

    /// The human socket's peer check for this manager (DESIGN.md §2.1): this process's
    /// uid, pid and home, the foreground rule, and the running workers' groups read
    /// again on each connection.
    #[must_use]
    pub fn peer_check(&self) -> PeerCheck {
        let groups = self.groups.clone();
        live_peer_check(HumanCheck::this_manager(), move || groups.current())
    }

    fn share_groups(&mut self) {
        let running = &self.running;
        self.pgids.retain(|id, _| running.contains_key(id));
        self.groups.set(self.pgids.values().copied().collect());
    }

    /// Bind the installation's human socket (DESIGN.md §27.12) and answer it from now on:
    /// queries and streams on the server's threads, actions on this one, between steps
    /// ([`Self::wait`], [`Self::step`]) and while a check or a verifier runs.
    ///
    /// # Errors
    /// The socket cannot be bound (another manager answers, or its directory is not
    /// private), its thread cannot start, or the first snapshot cannot be read.
    pub fn serve_humans(&mut self, opts: ServerOptions) -> Result<()> {
        self.serve(opts, Board::new())
    }

    /// [`Self::serve_humans`], and apply the plan of the control folder `control` when a
    /// person confirms `control_apply` there (DESIGN.md §27.4). The screens are shown that
    /// plan while it changes something, and the settings of the last applied policy in the
    /// language `lang` (the system's `LANG`) gives `[ui] locale = "auto"` (§32.2), both read
    /// again after every step and action.
    ///
    /// # Errors
    /// As [`Self::serve_humans`].
    pub fn serve_humans_with_control(
        &mut self,
        opts: ServerOptions,
        control: PathBuf,
        lang: Option<String>,
    ) -> Result<()> {
        self.serve(opts, Board::reading(control, lang))
    }

    /// [`Self::serve_humans`] with an explicitly configured [`Board`] (e.g., `with_detect`,
    /// `with_cli_probe`, `with_peek_store`, or `Board::reading`).
    ///
    /// # Errors
    /// As [`Self::serve_humans`].
    pub fn serve_humans_with_board(&mut self, opts: ServerOptions, board: Board) -> Result<()> {
        self.serve(opts, board)
    }

    /// Make and keep the report of `orch doctor` (§22.4) for what was `found` on the machine,
    /// as [`super::install::doctor`] does without a manager.
    ///
    /// # Errors
    /// A database failure.
    pub fn record_doctor(
        &mut self,
        found: crate::uxview::doctor::DoctorInputs,
        home: Option<&Path>,
    ) -> Result<()> {
        let now = self.clock.now();
        super::install::record_doctor(&mut self.conn, found, home, now)?;
        Ok(())
    }

    /// Return the live [`PeekStore`] attached to the human socket board, if serving.
    #[must_use]
    pub fn peek_store(&self) -> Option<Arc<Mutex<PeekStore>>> {
        self.humans.as_ref().map(|h| h.desk.board().peek_store())
    }

    /// Override the run mode reported on `EngineFacts` when no control folder policy is active.
    pub fn set_run_mode(&mut self, mode: orch_contract::RunMode) {
        if let Some(humans) = self.humans.as_mut() {
            humans.facts.modes.run_mode = mode;
        }
    }

    fn serve(&mut self, opts: ServerOptions, board: Board) -> Result<()> {
        let board = board
            .with_state_root(self.paths.root.clone())
            .with_repo(&self.repo);
        self.source_guard = board.folder_guard().clone();
        let now = self.clock.now();
        let (handler, desk) = Desk::pair_with(self.paths.stop_request(), epoch_now, board);
        let mut facts = EngineFacts::new(format!("run-{}-{now:.0}", std::process::id()), now);
        if !held_back(&self.conn) {
            facts.restarted_goals = under_way(&self.conn, &self.repo)?;
        }
        desk.board()
            .publish(&self.conn, &facts, now)
            .map_err(|_| Error::Invalid("cannot read the human feed"))?;
        let server = HumanServer::bind(&self.paths.human_socket(), Arc::new(handler), opts)
            .map_err(|_| Error::Invalid("cannot bind the human socket"))?;
        let stopper = server.stopper();
        let thread = std::thread::Builder::new()
            .name("orch-human".into())
            .spawn(move || server.serve())
            .map_err(|_| Error::Invalid("cannot start the human socket"))?;
        self.humans = Some(Humans {
            since: Instant::now(),
            desk,
            facts,
            stopper,
            thread: Some(thread),
        });
        Ok(())
    }

    /// Wait up to `wait` before the next step, answering every action that arrives
    /// meanwhile. Over as soon as the checks of an accepted action have ended and it is
    /// settled: the next step goes on from there. Without a human socket this only sleeps.
    pub fn wait(&mut self, wait: Duration) {
        if self.humans.is_none() {
            std::thread::sleep(wait);
            return;
        }
        let deadline = Instant::now() + wait;
        let running = self.running.len() as i64;
        loop {
            let (left, ticket) = loop {
                // A lease lost meanwhile ends the checks before they are settled.
                let _ = self.sync_lease();
                if self.settle_action() {
                    return;
                }
                let Some(humans) = self.humans.as_ref() else {
                    return;
                };
                let left = deadline.saturating_duration_since(Instant::now());
                let look = if humans.desk.board().checking() {
                    left.min(CHECKS_POLL)
                } else {
                    left
                };
                let ticket = humans.desk.next(look);
                if ticket.is_some() || look == left {
                    break (left, ticket);
                }
            };
            let Some(ticket) = ticket else {
                let _ = self.sync_lease();
                return;
            };
            let _ = self.sync_lease();
            let now = self.clock.now();
            if let Some(humans) = self.humans.as_ref() {
                reply(
                    &humans.desk,
                    &humans.facts,
                    &mut self.conn,
                    ticket,
                    running,
                    now,
                );
            }
            if left.is_zero() {
                return;
            }
        }
    }

    /// Apply the accepted action whose checks have ended, or tell the person why not.
    fn settle_action(&mut self) -> bool {
        let now = self.clock.now();
        self.humans.as_ref().is_some_and(|humans| {
            humans
                .desk
                .board()
                .settle_action(&mut self.conn, &humans.facts, now)
        })
    }

    /// The board of the human socket, if there is one.
    fn board(&self) -> Option<&Board> {
        self.humans.as_ref().map(|humans| humans.desk.board())
    }

    /// Answer the actions already waiting, before a step reads the database.
    fn answer_waiting(&mut self) {
        if self.humans.is_none() {
            return;
        }
        let _ = self.sync_lease();
        let running = self.running.len() as i64;
        loop {
            let ticket = {
                let Some(humans) = self.humans.as_ref() else {
                    return;
                };
                humans.desk.next(Duration::ZERO)
            };
            let Some(ticket) = ticket else {
                break;
            };
            let _ = self.sync_lease();
            let now = self.clock.now();
            if let Some(humans) = self.humans.as_ref() {
                reply(
                    &humans.desk,
                    &humans.facts,
                    &mut self.conn,
                    ticket,
                    running,
                    now,
                );
            }
        }
    }

    #[cfg(test)]
    pub(super) fn planning_busy(&self) -> bool {
        self.planning.busy()
    }

    /// Collect the finished planning call and, when `go_on`, take goals in screens 0 to 3 a
    /// step further.
    fn plan(&mut self, go_on: bool) -> Result<bool> {
        let facts = self.humans.as_ref().map(|h| &h.facts);
        let cx = planning::Context {
            git: &self.git,
            paths: &self.paths,
            repo: &self.repo,
            python: &self.python,
            guard: &self.source_guard,
            clock: self.clock,
            watched: facts.is_some_and(|f| f.lease == orch_contract::LeaseState::Held),
            undoing: self.board().is_some_and(Board::undoing),
            facts,
        };
        let mut changed = self.planning.collect(&mut self.conn, &cx)?;
        if go_on {
            changed |= self.planning.advance(&mut self.conn, &cx)?;
        }
        Ok(changed)
    }

    /// Store the finished milestone proofs and, when `go_on`, start the next.
    fn prove(&mut self, go_on: bool) -> Result<bool> {
        let mut changed = self.proofs.collect(&mut self.conn, self.clock)?;
        if go_on {
            changed |= self.proofs.advance(
                &mut self.conn,
                &self.git,
                &self.paths,
                &self.repo,
                self.clock,
            )?;
        }
        Ok(changed)
    }

    /// Observe foreground screen-lease expiry (`LeaseState::Lost` transition) and durably pause
    /// the queue for recovery (`RecoveryBanner`) before dispatching more work (DESIGN.md §27.6).
    fn sync_lease(&mut self) -> Result<bool> {
        let Some(next) = self.humans.as_ref().map(|h| h.desk.board().lease_state()) else {
            return Ok(false);
        };
        self.sync_lease_state(next)
    }

    fn sync_lease_state(&mut self, next: orch_contract::LeaseState) -> Result<bool> {
        let told = self.note_viewer(next).unwrap_or_else(|why| {
            eprintln!("summary: {why}");
            false
        });
        Ok(self.follow_lease(next)? || told)
    }

    /// Keep when a screen was last open, and when one opens again write what happened meanwhile
    /// (§26.6): after a lost lease or [`AWAY_S`], and after [`MORNING_S`] with the goals left.
    fn note_viewer(&mut self, next: orch_contract::LeaseState) -> Result<bool> {
        use crate::uxview::briefing;
        use orch_contract::LeaseState::{Held, Lost, Released};
        let Some(was) = self.humans.as_ref().map(|h| h.facts.lease) else {
            return Ok(false);
        };
        let now = self.clock.now();
        let left = was == Held && next == Released;
        if next != Held && !left {
            return Ok(false);
        }
        let came = next == Held && was != Held;
        if !came && !left && now - self.seen_at < SEEN_EVERY_S {
            return Ok(false);
        }
        self.seen_at = now;
        let last = orch_store::v4::get_ux_last_seen_at(&self.conn)?;
        orch_store::write(&mut self.conn, |tx| {
            orch_store::v4::set_ux_last_seen_at(tx, now, now)
        })?;
        let Some(last) = last.filter(|last| came && *last < now) else {
            return Ok(false);
        };
        let lost = was == Lost
            || crate::control::pause_reason(&self.conn)?.as_deref()
                == Some(crate::control::LEASE_LOST_PAUSE_REASON);
        let away = now - last;
        if (!lost && away <= AWAY_S) || orch_store::user_version(&self.conn)? < 4 {
            return Ok(false);
        }
        let write = if away > MORNING_S {
            briefing::generate_morning_briefing
        } else {
            briefing::generate_away_briefing
        };
        let share_target = crate::manager::apply::verify_share_target(&self.conn);
        Ok(write(&mut self.conn, last, share_target, now)?.is_some())
    }

    fn follow_lease(&mut self, next: orch_contract::LeaseState) -> Result<bool> {
        let Some(humans) = self.humans.as_mut() else {
            return Ok(false);
        };
        let prev = humans.facts.lease;
        let run_mode = if humans.desk.board().control().is_some() {
            crate::manager::apply::applied_config(&self.conn).map_or(
                humans.facts.modes.run_mode,
                |c| {
                    humans.facts.quota_accounts = super::live::accounts(&c);
                    c.policy.run.mode
                },
            )
        } else {
            humans.facts.modes.run_mode
        };
        // A lease lost while its rules were off pauses the work once they are in force.
        let prev = if run_mode == orch_contract::RunMode::Foreground
            && humans.facts.modes.run_mode != run_mode
            && prev == orch_contract::LeaseState::Lost
        {
            orch_contract::LeaseState::NotUsed
        } else {
            prev
        };
        // The screens show the mode in force and send `exit_choice` by it.
        humans.facts.modes.run_mode = run_mode;
        // The terminal that started this manager can go before its screen takes the lease.
        let next = if run_mode == orch_contract::RunMode::Foreground
            && next == orch_contract::LeaseState::NotUsed
            && humans.since.elapsed() >= crate::human::handler::LEASE_TTL
        {
            orch_contract::LeaseState::Lost
        } else {
            next
        };
        if run_mode != orch_contract::RunMode::Foreground || next == orch_contract::LeaseState::Held
        {
            self.lease_loss_pause_pending = false;
            humans.facts.lease = next;
            // Goals that were under way wait for the screen to send `recovery_resume`.
            if next == orch_contract::LeaseState::Held
                && prev != next
                && under_way(&self.conn, &self.repo)?.is_empty()
            {
                let now = self.clock.now();
                return Ok(orch_store::write(&mut self.conn, |tx| {
                    crate::control::lift_lease_loss_pause(tx, now).map_err(|_| {
                        orch_store::StoreError::Invalid("cannot lift the lease-loss pause")
                    })
                })?);
            }
            return Ok(false);
        }
        let needs_pause = self.lease_loss_pause_pending
            || (next == orch_contract::LeaseState::Lost && prev != orch_contract::LeaseState::Lost);
        if !needs_pause {
            humans.facts.lease = next;
            return Ok(false);
        }
        let effective_prev = if self.lease_loss_pause_pending {
            orch_contract::LeaseState::Held
        } else {
            prev
        };
        // Whoever asked for them does not see what comes of them.
        humans.desk.board().end_checks();
        let now = self.clock.now();
        match pause_on_foreground_lease_loss(
            &mut self.conn,
            effective_prev,
            orch_contract::LeaseState::Lost,
            run_mode,
            now,
        ) {
            Ok(wrote) => {
                self.lease_loss_pause_pending = false;
                humans.facts.lease = orch_contract::LeaseState::Lost;
                humans.facts.restarted_goals.clear();
                Ok(wrote)
            }
            Err(err) => {
                self.lease_loss_pause_pending = true;
                Err(err)
            }
        }
    }

    /// Keep the background jobs and the run mode together (§19.4, §23.2): in unattended mode a
    /// job that is gone is a row, and going back to foreground takes the jobs away. So does
    /// closing the screen between the promotion's first step and its last. Looked at once an
    /// hour and when the mode changes or the screen goes.
    fn check_jobs(&mut self, now: f64) -> Result<bool> {
        use orch_contract::{LeaseState, RunMode};
        let Some(platform) = self.board().and_then(Board::platform).map(Arc::clone) else {
            return Ok(false);
        };
        // An unreadable policy says nothing about the mode the person chose.
        let Some(policy) = crate::manager::apply::applied_policy(&self.conn) else {
            return Ok(false);
        };
        let mode = policy.run.mode;
        let alone = self
            .humans
            .as_ref()
            .is_some_and(|h| matches!(h.facts.lease, LeaseState::Lost | LeaseState::Released));
        if self
            .jobs_seen
            .is_some_and(|(seen, left, next)| (seen, left) == (mode, alone) && now < next)
        {
            return Ok(false);
        }
        self.jobs_seen = Some((mode, alone, now + super::setup::PERIOD_S));
        let missing = mode == RunMode::Unattended && !platform.registered();
        if mode == RunMode::Foreground
            && (platform.promoted() || alone && platform.promoting())
            && let Err(why) = platform.demote()
        {
            eprintln!("background jobs: {why}");
        }
        Ok(orch_store::write(&mut self.conn, |tx| {
            if !missing {
                return orch_store::notices::clear(tx, super::DAEMON_MISSING);
            }
            orch_store::notices::set(
                tx,
                &orch_store::notices::NewNotice {
                    key: super::DAEMON_MISSING,
                    kind: super::DAEMON_MISSING,
                    level: "high",
                    target_id: None,
                    text_ko: "The background jobs of unattended mode are not registered. Register them again.",
                    op: None,
                    args: None,
                },
                now,
            )
        })?)
    }

    /// Mask the values the person stored, read again only when one was stored or renamed, or
    /// after a while when one could not be read. The step waits for it: what starts next has to
    /// be masked for them. People are answered meanwhile.
    fn mask_kept(&mut self, now: f64) {
        let Some(platform) = self.board().and_then(Board::platform).map(Arc::clone) else {
            return;
        };
        let webhook = crate::manager::apply::applied_policy(&self.conn)
            .map(|p| p.alerts.webhook_url_keychain_ref)
            .unwrap_or_default();
        let kept = (
            crate::platform::setup_file::credentials(&platform.paths),
            webhook,
        );
        let known = self.masked.as_ref();
        if known.is_some_and(|(read, again)| *read == kept && now < *again) {
            return;
        }
        let mut answering = self
            .humans
            .as_ref()
            .map(|h| h.answering(&self.paths, self.clock, self.running.len() as i64));
        let all = super::ports::aside(
            answering.as_mut().map(|a| a as &mut dyn Pump),
            &mut self.conn,
            || platform.mask_kept(&kept.1),
        );
        let again = if all { f64::INFINITY } else { now + MASK_AGAIN };
        self.masked = Some((kept, again));
    }

    /// Tell the person what is new since the last look, through the channels turned on in
    /// `[alerts]` (§11.3).
    fn tell(&mut self) -> Result<()> {
        use crate::platform::notify;
        let now = self.clock.now();
        let sending = self.telling.as_ref().is_some_and(|t| !t.is_finished());
        if sending || now < self.tell_at {
            return Ok(());
        }
        self.tell_at = now + LOOK_EVERY;
        let Some(humans) = &self.humans else {
            return Ok(());
        };
        let board = humans.desk.board();
        let (Some(platform), Some(policy)) = (
            board.platform().map(Arc::clone),
            crate::manager::apply::applied_policy(&self.conn),
        ) else {
            return Ok(());
        };
        if !notify::wanted(&policy.alerts) {
            return Ok(notify::forget(&mut self.conn, now)?);
        }
        let rows = board.decide_now();
        let locale = crate::uxview::locale_of(policy.ui.locale, board.lang());
        let told = notify::due(&mut self.conn, &policy.alerts, &rows, now)?;
        self.telling = platform.tell(&policy.alerts, locale, told);
        Ok(())
    }

    /// Whether a full stop leaves this manager running with nothing to do: the system would
    /// start an unattended one again at once.
    fn stays_stopped(&self) -> bool {
        !self.ending
            && !runtime::signalled()
            && self
                .humans
                .as_ref()
                .is_some_and(|h| h.facts.modes.run_mode == orch_contract::RunMode::Unattended)
    }

    /// Bring the screens' feed up to date after a step. A recorded stop or pause already
    /// shows as `paused` (`EngineFacts::state`).
    fn publish(&mut self) {
        let _ = self.sync_lease();
        let Some(humans) = self.humans.as_mut() else {
            return;
        };
        // A person's own resume is no news about a restart.
        if !humans.facts.restarted_goals.is_empty() && held_back(&self.conn) {
            humans.facts.restarted_goals.clear();
        }
        // A feed that cannot be read now is brought up to date after the next step.
        let _ = humans
            .desk
            .board()
            .publish(&self.conn, &humans.facts, self.clock.now());
    }

    #[must_use]
    pub fn active(&self) -> usize {
        self.running.len()
    }

    /// A manager that a screen started ends by itself when no screen is there and nothing goes
    /// on, for [`UNWATCHED_END`] seconds (§26.7). The next `orch` starts one that carries on.
    fn end_unwatched(&mut self) -> Result<()> {
        use orch_contract::{LeaseState, RunMode};
        let left = self.humans.as_ref().is_some_and(|h| {
            h.facts.modes.run_mode == RunMode::Foreground
                && matches!(h.facts.lease, LeaseState::Lost | LeaseState::Released)
        });
        let quiet = left
            && self.running.is_empty()
            && !self.planning.busy()
            && !self.proofs.busy()
            && !self.board().is_some_and(Board::checking)
            && (crate::control::paused(&self.conn)? || !has_active_goal(&self.conn)?);
        if !quiet {
            self.unwatched_since = None;
            self.unwatched = false;
            return Ok(());
        }
        let now = self.clock.now();
        let since = *self.unwatched_since.get_or_insert(now);
        self.unwatched = now - since >= UNWATCHED_END;
        Ok(())
    }

    /// Stop admitting work and finish collecting already issued claims.
    pub fn request_stop(&mut self) {
        self.ending = true;
    }

    /// Whether the manager has stopped admitting work, after a stop request that still
    /// stands, a minute without a screen or an error that [`Self::step`] does not recover from.
    #[must_use]
    pub fn stopping(&self) -> bool {
        self.ending || self.full_stop || self.unwatched
    }

    /// Whether a person lifted the full stop this manager was about to end on, or came back
    /// to a manager that nobody had watched.
    fn lifted(&self) -> bool {
        !self.ending
            && !self.unwatched
            && !runtime::pending_stop(&self.paths)
            && read::active_stops(&self.conn)
                .is_ok_and(|stops| stops.iter().all(|s| s.scope != "all"))
    }

    /// Collect every available completion and advance the next eligible card.
    /// Call again after a short wait on Idle or Draining.
    ///
    /// # Errors
    /// Every failed tick. Like the reference, a git, pin, candidate or commit failure
    /// leaves the manager running: the card it concerned was already backed off or held,
    /// so call again. An inconsistent completion, a changed installation or a store
    /// error refuses further dispatch ([`Self::stopping`]); outstanding claims may still
    /// be drained.
    pub fn step(&mut self, judge: &mut dyn LiveJudge) -> Result<Step> {
        self.answer_waiting();
        if self.unwatched {
            let _ = self.end_unwatched();
        }
        let mut result = self.tick(judge);
        if result.as_ref().is_err_and(|e| !recoverable(e)) {
            self.ending = true;
        }
        if matches!(result, Ok(Step::Progress)) {
            // Checks of finished cards go on while the queue is paused.
            self.unwatched_since = None;
        }
        // Unknown now is asked again after the next step.
        let _ = self.end_unwatched();
        self.share_groups();
        // Asked during the step: answered now, before an executable whose manager stopped
        // ends and takes the socket with it.
        self.answer_waiting();
        if self.unwatched {
            let _ = self.end_unwatched();
        }
        // The person who just heard that the stop is lifted keeps the manager.
        if matches!(result, Ok(Step::Stopped)) && self.lifted() {
            self.full_stop = false;
            result = Ok(Step::Idle);
        }
        self.publish();
        // A notice that cannot be made is no reason to stop the work.
        let _ = self.tell();
        result
    }

    fn tick(&mut self, judge: &mut dyn LiveJudge) -> Result<Step> {
        let now = self.clock.now();
        let (stopped, pending) = {
            // A full stop from the socket leaves its file and hands its ticket on under
            // this lock: one recorded from its file here is answered after the tick.
            let _file = self.humans.as_ref().map(|h| h.desk.board().stop_file());
            (
                record_stop(&self.paths, &mut self.conn, now),
                runtime::pending_stop(&self.paths),
            )
        };
        // A stop lifted while its workers still end lets the manager go on (§11.2).
        self.full_stop = pending || *stopped.as_ref().unwrap_or(&self.full_stop);
        if self.full_stop {
            // A full stop ends every worker before collecting completions, so an
            // attempt aborted on the stop file is finished as superseded/stopped
            // rather than counted as an infrastructure failure.
            self.mark_full_stop();
        }
        if self.stopping()
            && let Some(board) = self.board()
        {
            board.end_checks();
        }
        let settled = self.settle_action();
        self.stop_scoped()?;
        self.hear(now);
        let (mut changed, collect_stopped) = self.collect()?;
        changed |= settled;
        // A drift disable lasts as long as the CLI version it was seen with (§5). Before the
        // stopping path, so that a drift just collected is noted with that version.
        changed |= crate::hold_actions::follow_drift(&mut self.conn, &self.paths.root, now)?;
        // A failed ref update stops the queue, which this process alone remembers.
        let undoing = self.board().is_some_and(Board::undoing);
        let stopped_queue = match self.delays.probe_after {
            Some(_) => Some("merge_queue_stopped"),
            None => undoing.then_some(stall::UNDO_CHECKS),
        };
        self.note_block(stall::merge_block_key(&self.repo), stopped_queue)?;
        self.record_groups()?;
        self.record_scopes()?;
        self.share_groups();
        for id in self.pool.initialized() {
            if self.running.contains_key(&id) {
                self.places.gate.record_stable(&id, now);
            }
        }
        let stopped = stopped? || collect_stopped;
        write_heartbeat(&self.paths.heartbeat(), std::process::id(), now)
            .map_err(|_| Error::Invalid("cannot write manager heartbeat"))?;
        // Before the stopping path: a job that is kept alive would start this manager again.
        changed |= self.check_jobs(now)?;
        if self.stopping() {
            self.planning.cancel();
            self.proofs.cancel();
            self.plan(false)?;
            self.prove(false)?;
            let idle = !self.planning.busy()
                && !self.proofs.busy()
                && !self.board().is_some_and(Board::checking);
            return Ok(if self.running.is_empty() && idle {
                if stopped {
                    remove_stop_request(&self.paths.stop_request());
                }
                if self.stays_stopped() {
                    Step::Idle
                } else {
                    Step::Stopped
                }
            } else {
                Step::Draining
            });
        }
        if orch_store::user_version(&self.conn)? >= 4
            && (!work::get_committing(&self.conn, Some(&self.repo))?.is_empty()
                || self.undo_landing_retry_after.is_none_or(|at| now >= at))
        {
            let recovered = crate::manager::undo::recover_pending_reverts(
                &mut self.conn,
                &self.repo,
                &self.git.path,
                &self.source_guard,
                now,
            )
            .map_err(|err| match err {
                crate::manager::undo::UndoError::Store(e) => Error::Store(e),
                _ => Error::Invalid("cannot recover pending undo reverts"),
            })?;
            if recovered.blocked_landing_sync_goals.is_empty() {
                self.undo_landing_retry_after = None;
            } else {
                self.undo_landing_retry_after = Some(now + UNDO_LANDING_RETRY_INTERVAL);
            }
            changed |= !recovered.finalized_merge_ids.is_empty()
                || !recovered.abandoned_merge_ids.is_empty()
                || !recovered.synced_landing_goals.is_empty();
        }
        if let Ok(wrote) = self.sync_lease() {
            changed |= wrote;
        }
        if now >= self.logins_at {
            self.logins_at = now + LOOK_EVERY;
            changed |= super::logins::sync(&mut self.conn, &self.paths, now)?;
            changed |= self.follow_clis()?;
            self.mask_kept(now);
        }
        let paused = crate::control::paused(&self.conn)? || self.lease_loss_pause_pending;
        changed |= self.plan(!paused)?;
        changed |= self.prove(!paused)?;
        let mut engine = step_engine(
            &mut self.conn,
            &self.repo,
            &self.git,
            &self.worktrees,
            None,
            &self.cards,
            self.clock,
        );
        engine.refresh_routes()?;
        if !work::get_committing(engine.conn, Some(&self.repo))?.is_empty() {
            changed |= engine.recover_merges()?.0;
            if !work::get_committing(engine.conn, Some(&self.repo))?.is_empty() {
                return Ok(Step::Idle);
            }
        }
        changed |= engine.settle_goals(!paused, None)?;
        // core.py runs the setup phase every tick. The engine is new each
        // tick, so its setup state lives here between ticks.
        engine.setup = std::mem::take(&mut self.setup);
        if std::mem::take(&mut self.delays.source_due) {
            engine.request_source_compare();
        }
        let setup = engine.setup_tick();
        self.setup = std::mem::take(&mut engine.setup);
        changed |= setup?;
        changed |= engine.promote(None)?;
        let cards = by_creation(engine.cards()?);
        self.delays.later.retain(|_, deadline| *deadline > now);
        self.sample(now)?;
        // One card's failure is reported after the others have had their turn.
        let mut failed = None;
        // Local pytest and blind reviews are synchronous. Prioritize draining
        // parallel workers over blocking their completion on a long check.
        if self.running.is_empty() {
            if self.resume(&cards, judge, paused, &mut failed)? {
                return failed.map_or(Ok(Step::Progress), Err);
            }
        } else {
            // Finish the current batch before admitting more. A steady backlog must not
            // prevent a completed card from being reviewed. Only a card that resume()
            // would act on counts: one it passes over would hold the workers to one.
            for card in cards.iter() {
                if self.due(card, paused)?.is_some() {
                    return Ok(if changed { Step::Progress } else { Step::Idle });
                }
            }
        }
        if !paused && !runtime::pending_stop(&self.paths) && self.places.gate.may_decide(now) {
            changed |= self.dispatch(&cards, &mut failed)?;
            // A worker that reported its group at its start is known before the next step.
            self.record_groups()?;
            self.share_groups();
        }
        if let Some(error) = failed {
            return Err(error);
        }
        Ok(if changed { Step::Progress } else { Step::Idle })
    }

    /// Pass on what the workers printed: their timeline, their activity and the limits they
    /// report. None of it is needed to go on, so a failure here never stops a step.
    fn hear(&mut self, now: f64) {
        let outputs = self.pool.heard();
        let Some(humans) = &self.humans else {
            return;
        };
        let board = humans.desk.board();
        let peek = board.peek_store();
        for (id, output) in outputs {
            let Some(work) = self.running.get(&id).map(|r| r.claim.work()) else {
                continue;
            };
            {
                let mut peek = peek.lock().unwrap_or_else(PoisonError::into_inner);
                for event in &output.events {
                    peek.record_event(&id, output.at, event);
                }
                if !output.line.is_empty() {
                    peek.record_raw_chunk(&id, &output.line);
                    peek.record_raw_chunk(&id, "\n");
                }
            }
            self.live.heard(&work.card.id, &id, &output);
            for seen in self.live.limits(&work.offering.limit_owner, &output) {
                let _ = crate::quota::record_observation(&mut self.conn, &seen);
            }
        }
        let running: Vec<_> = self
            .running
            .iter()
            .map(|(id, r)| (r.claim.work(), id))
            .collect();
        let pairs = running
            .iter()
            .map(|(w, id)| (w.card.id.as_str(), id.as_str()));
        board.emit_events(self.live.changes(pairs, now), now);
    }

    fn record_groups(&mut self) -> Result<()> {
        let groups: Vec<_> = self
            .pool
            .spawned()
            .into_iter()
            .filter(|(id, pgid)| *pgid > 1 && self.running.contains_key(id))
            .collect();
        if groups.is_empty() {
            return Ok(());
        }
        self.pgids.extend(groups.iter().cloned());
        orch_store::write(&mut self.conn, |tx| {
            groups
                .iter()
                .try_for_each(|(id, pgid)| work::set_attempt_pgid(tx, id, *pgid))
        })?;
        Ok(())
    }

    /// The path rules a running worker's snapshots broke (§7.3): a person hears of them at
    /// once, and they outlive this manager.
    fn record_scopes(&mut self) -> Result<()> {
        for running in self.running.values() {
            let Some(scope) = running.claim.take_scope() else {
                continue;
            };
            let job = running.claim.work();
            let facts = Facts {
                scope: Some(scope),
                ..Facts::default()
            };
            step_engine(
                &mut self.conn,
                &self.repo,
                &self.git,
                &self.worktrees,
                None,
                &self.cards,
                self.clock,
            )
            .record_facts(job.card, job.attempt_id, &job.offering.id, &facts)?;
        }
        Ok(())
    }

    // §17.5: at stage 3, shed one attempt every 20 s. It is stopped like a full stop,
    // but its card is ready again and the attempt does not count.
    fn sample(&mut self, now: f64) -> Result<()> {
        let measured: BTreeMap<_, _> = self.pool.measurements().into_iter().collect();
        for (id, bytes) in &measured {
            if let Some(running) = self.running.get_mut(id) {
                running.seen = running.seen.max(*bytes);
            }
        }
        let reservations = self
            .running
            .iter()
            .map(|(id, running)| Reservation {
                attempt_id: id.clone(),
                expected_peak: running.peak,
                current: measured.get(id).copied().unwrap_or(0).max(0),
                memory_max: None,
            })
            .collect::<Vec<_>>();
        let due = self.places.due(now);
        let state = self.places.sample(now, &reservations).cloned();
        if due {
            // A place that cannot be measured is taken as under pressure.
            let memory = state.as_ref().is_none_or(ShedState::memory_pressed);
            let cpu = self.places.cpu_busy();
            for running in self.running.values_mut() {
                running.pressure.sampled(memory, cpu);
            }
        }
        let Some(state) = state else {
            return Ok(());
        };
        if !state.shed_now {
            return Ok(());
        }
        let candidates: Vec<_> = self
            .running
            .iter()
            .filter(|(_, r)| !r.claim.stop_requested())
            .map(|(id, r)| {
                let card = r.claim.work().card;
                ShedCandidate {
                    attempt_id: id.clone(),
                    started_at: r.claim.inputs.started_at,
                    // The first milestone comes before the others (§25.4).
                    priority: i64::from(card.spec.milestone.as_deref() == Some("M1")),
                    recent_progress: self.live.recent_progress(&card.id, now),
                    // Nothing looks for two workers doing the same thing yet.
                    duplicate_suspect: false,
                    merging: false,
                    judge: false,
                    broker_action: false,
                    commander: false,
                }
            })
            .collect();
        let Some(victim) = pick_victim(&candidates) else {
            return Ok(());
        };
        let id = victim.attempt_id.clone();
        let running = &self.running[&id];
        running.claim.request_stop(StopKind::Shed);
        self.pool.cancel(&id);
        self.places.record_shed(now);
        let card = running.claim.work().card.id.clone();
        let reasons: Vec<_> = state
            .reasons
            .iter()
            .map(super::places::reason)
            .take(5)
            .collect();
        orch_store::write(&mut self.conn, |tx| {
            super::engine::event(
                tx,
                "shed",
                crate::events::Level::Warn,
                &[("attempt", &id), ("card", &card), ("host", "mac")],
                serde_json::json!({"stage": state.stage, "reasons": reasons}),
                now,
            )
        })?;
        Ok(())
    }

    /// §11.2: a person's card, offering or vendor stop ends the running attempts it names, as
    /// a full stop ends them all. The stop is in the store once it was answered.
    fn stop_scoped(&mut self) -> Result<()> {
        if self.running.is_empty() {
            return Ok(());
        }
        let stops = read::active_stops(&self.conn)?;
        for (id, running) in &self.running {
            if running.claim.stop_requested() {
                continue;
            }
            let job = running.claim.work();
            let named = stops.iter().any(|s| {
                let target = s.target.as_deref();
                match s.scope.as_str() {
                    "card" => target == Some(job.card.id.as_str()),
                    "offering" => target == Some(job.offering.id.as_str()),
                    "vendor" => target == Some(job.offering.model_vendor.as_str()),
                    _ => false,
                }
            });
            if named {
                running.claim.request_stop(StopKind::Scoped);
                self.pool.cancel(id);
            }
        }
        Ok(())
    }

    fn mark_full_stop(&mut self) {
        for (id, running) in &self.running {
            if running.claim.stop_kind() != Some(StopKind::All) {
                running.claim.request_stop(StopKind::All);
                self.pool.cancel(id);
            }
        }
    }

    fn collect(&mut self) -> Result<(bool, bool)> {
        let mut changed = false;
        let mut recorded_stop = false;
        let mut first_error = None;
        while let Some(done) = self.pool.try_join() {
            // A stop file may arrive while draining completions; persist it and
            // mark every running claim before applying an abort as infra.
            if !self.stopping() && runtime::pending_stop(&self.paths) {
                match record_stop(&self.paths, &mut self.conn, self.clock.now()) {
                    Ok(true) => {
                        self.full_stop = true;
                        recorded_stop = true;
                        self.mark_full_stop();
                    }
                    Ok(false) => {}
                    Err(e) => {
                        first_error.get_or_insert(e);
                    }
                }
            }
            // Its last lines, before the screens' timeline of it closes.
            self.hear(self.clock.now());
            // A completed earlier generation cannot consume a current claim.
            let Some(running) = self.running.remove(&done.attempt_id) else {
                continue;
            };
            self.places.gate.record_ended(&done.attempt_id);
            self.live.finish(&done.card_id);
            if let Some(humans) = &self.humans {
                humans
                    .desk
                    .board()
                    .peek_store()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .finish_attempt(&done.attempt_id);
            }
            let job = running.claim.work();
            if job.card.id != done.card_id || job.offering.id != done.offering_id {
                first_error.get_or_insert(Error::Invalid("worker completion identity mismatch"));
                continue;
            }
            let ran_out = done.result.ran_out() && !running.claim.stop_requested();
            let mut finished = self.finish(&running, done.result);
            if finished.is_ok() && ran_out && running.seen > 0 {
                finished = peaks::record(
                    &mut self.conn,
                    &job.offering.harness,
                    job.card.spec.kind,
                    running.seen,
                    self.clock.now(),
                );
            }
            match finished {
                Ok(()) => changed = true,
                Err(e) => {
                    first_error.get_or_insert(e);
                }
            }
        }
        first_error.map_or(Ok((changed, recorded_stop)), Err)
    }

    fn finish(&mut self, running: &Running, result: WorkResult) -> Result<()> {
        let (result, mut facts) = result.split();
        facts.pressure = running.pressure;
        // A failure that keeps no work brings no facts either.
        facts.scope = facts.scope.or_else(|| running.claim.take_scope());
        let ended = match &result {
            WorkResult::Infra(failure) => Some(*failure),
            _ => None,
        };
        // A run that was stopped or that started no CLI tells nothing of it.
        let told = facts.usage.is_some() && !matches!(result, WorkResult::Stopped { .. })
            || matches!(result, WorkResult::Collected(ref turn) if !turn.stopped);
        step_engine(
            &mut self.conn,
            &self.repo,
            &self.git,
            &self.worktrees,
            Some(&running.config),
            &self.cards,
            self.clock,
        )
        .finish_claim(&running.claim, result.observed(facts))?;
        clis::served(
            &mut self.conn,
            &running.claim.work().offering.id,
            self.clock.now(),
        )?;
        self.note_cli(running, ended, told)
    }

    /// What an ended run tells of the CLI version it ran (§4.7).
    fn note_cli(
        &mut self,
        running: &Running,
        ended: Option<WorkerFailure>,
        told: bool,
    ) -> Result<()> {
        let platform = self.board().and_then(Board::platform);
        let (Some(platform), Some(version)) = (platform, &running.cli) else {
            return Ok(());
        };
        let job = running.claim.work();
        let harness = &job.offering.harness;
        let Some(cap) = platform.clis.iter().find(|c| c.harness == harness) else {
            return Ok(());
        };
        let paths = &self.paths;
        let after = match ended {
            Some(failure) if failure.is_drift() => {
                let sign = failure == WorkerFailure::WrongVersion;
                follow::drifted(
                    paths,
                    harness,
                    cap.tested_versions,
                    version,
                    &job.card.id,
                    sign,
                )
            }
            Some(WorkerFailure::UpgradeRequired) => follow::outdated(paths, harness, version),
            _ => {
                if told {
                    follow::ran(paths, harness, version);
                }
                return Ok(());
            }
        };
        if after == After::Stopped {
            self.clis_at = 0.0;
        }
        clis::after(&mut self.conn, harness, version, &after, self.clock.now())
    }

    /// Look at the CLIs on PATH beside the steps, for those the routes use: at the start,
    /// every six hours, and every ten minutes while one has no copy to run (§4.7).
    fn follow_clis(&mut self) -> Result<bool> {
        let now = self.clock.now();
        if let Some(looking) = self.clis.take_if(|looking| looking.is_finished()) {
            let looks = looking.join().unwrap_or_default();
            let soon = looks
                .iter()
                .any(|(_, look)| matches!(look, Followed::Stopped { .. } | Followed::Now { .. }));
            self.clis_at = now + if soon { CLIS_SOON } else { CLIS_EVERY };
            return clis::record(&mut self.conn, &looks, now);
        }
        if self.clis.is_some() || now < self.clis_at {
            return Ok(false);
        }
        let Some(platform) = self.board().and_then(Board::platform).map(Arc::clone) else {
            return Ok(false);
        };
        self.clis_at = now + CLIS_SOON;
        let used: Vec<String> = {
            let mut routes = self
                .conn
                .prepare("SELECT DISTINCT harness FROM offerings WHERE in_config = 1")
                .map_err(orch_store::StoreError::from)?;
            let rows = routes
                .query_map([], |row| row.get(0))
                .map_err(orch_store::StoreError::from)?;
            rows.collect::<std::result::Result<_, _>>()
                .map_err(orch_store::StoreError::from)?
        };
        let mut ours = platform.clis.clone();
        ours.retain(|cap| used.iter().any(|harness| harness == cap.harness));
        if ours.is_empty() {
            return Ok(false);
        }
        self.clis = std::thread::Builder::new()
            .name("orch-clis".into())
            .spawn(move || {
                let look = |cap: orch_harness::Capability| {
                    let found = (platform.find)(cap.harness);
                    let look = follow::follow(&platform.paths, &cap, found.as_deref());
                    (cap.harness.to_owned(), look)
                };
                ours.into_iter().map(look).collect()
            })
            .ok();
        Ok(false)
    }

    fn resume(
        &mut self,
        cards: &[Card],
        judge: &mut dyn LiveJudge,
        paused: bool,
        failed: &mut Option<Error>,
    ) -> Result<bool> {
        for card in cards {
            let Some(previous) = self.due(card, paused)? else {
                continue;
            };
            let attempt = read::list_attempts_for_card(&self.conn, &card.id)?
                .pop()
                .ok_or(Error::Invalid("missing saved worker attempt"))?;
            let config = applied::routes(&self.conn, kind_str(card.spec.kind))?;
            self.places.follow(&config);
            runtime::validate_environment(&self.conn, &self.git, card, &config)?;
            let mut answering = self
                .humans
                .as_ref()
                .map(|h| h.answering(&self.paths, self.clock, 0));
            self.places.clear_blocked();
            let advanced = runtime::advance(
                PhaseContext {
                    paths: &self.paths,
                    conn: &mut self.conn,
                    canonical: &self.git,
                    clock: self.clock,
                },
                card,
                &attempt.id,
                Some(&self.python),
                Some(ReviewMode::Resident {
                    judge,
                    places: &mut self.places,
                    delays: &mut self.delays,
                    pump: answering.as_mut().map(|a| a as &mut dyn Pump),
                }),
            );
            let Some(turn) = self.isolate(card, advanced, failed)? else {
                continue;
            };
            // A verdict that admission refused leaves the card judging.
            let refused = !self.places.blocked_reasons().is_empty()
                && read::get_card(&self.conn, &card.id)?.is_some_and(|r| r.state == "judging");
            self.note_card_block(&card.id, refused.then_some("admission"))?;
            self.clear_step_errors(card)?;
            // Applied from the socket during this turn: the next step goes on with the new
            // policy, without the wait an unchanged turn gets.
            if !runtime::policy_current(&self.conn, &config.snapshot) {
                return Ok(true);
            }
            if turn != previous && turn != Turn::Idle {
                return Ok(true);
            }
            // Temporary verifier failures and unfinished checks leave the original
            // result in place. Do not spin or starve independent work.
            let delay = if turn == Turn::Judging { 60.0 } else { 10.0 };
            self.delays
                .later
                .entry(card.id.clone())
                .or_insert(self.clock.now() + delay);
        }
        Ok(false)
    }

    /// The turn [`Self::resume`] gives this card now. None for a card that is not in review,
    /// waits out a delay, a backoff, the check of its merge queue or those of an undo before
    /// its merge, is stopped, or is paused before its judge or merge.
    fn due(&self, card: &Card, paused: bool) -> Result<Option<Turn>> {
        let turn = match card.state {
            CardState::Checking | CardState::RedCheck => Turn::Checking,
            CardState::Judging if !paused => Turn::Judging,
            CardState::Queued | CardState::Merging if !paused => Turn::Queued,
            _ => return Ok(None),
        };
        let waits = self.delays.later.contains_key(&card.id)
            || (turn == Turn::Queued
                && (self.board().is_some_and(Board::undoing)
                    || self
                        .delays
                        .probe_after
                        .is_some_and(|at| self.clock.now() < at)));
        Ok((!waits && self.eligible(card)?).then_some(turn))
    }

    fn eligible(&self, c: &Card) -> Result<bool> {
        Ok(!runtime::pending_stop(&self.paths)
            && !read::active_stops(&self.conn)?.iter().any(|s| {
                s.scope == "all" || (s.scope == "card" && s.target.as_deref() == Some(&c.id))
            })
            && read::get_goal(&self.conn, &c.goal_id)?
                .is_some_and(|g| g.state == "active" && g.repo_id == self.repo)
            && work::get_card_retry(&self.conn, &c.id)?
                .is_none_or(|r| r.not_before <= self.clock.now()))
    }

    /// Keep a git, pin, candidate or commit failure to the card it came from: the card
    /// backs off and is held once it keeps failing, and the others go on. `None` for such
    /// a failure, which is left in `failed` for the step to report.
    fn isolate<T>(
        &mut self,
        card: &Card,
        result: Result<T>,
        failed: &mut Option<Error>,
    ) -> Result<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(error) if recoverable(&error) => {
                self.card_failed(card, &step_errors(card), &error)?;
                failed.get_or_insert(error);
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// The step that had failed for this card went through. Only that step may say so: a
    /// question asked before it, or a claim that started nothing, touched none of it.
    fn clear_step_errors(&mut self, card: &Card) -> Result<()> {
        let streak = step_errors(card);
        if read::kv_get(&self.conn, &streak)?.is_some_and(|n| n != 0) {
            orch_store::write(&mut self.conn, |tx| {
                kv_set(tx, &streak, &serde_json::json!(0), self.clock.now())
            })?;
        }
        Ok(())
    }

    /// Back off a card whose step failed, unless the step already held it or backed it off.
    fn card_failed(&mut self, card: &Card, streak: &str, error: &Error) -> Result<()> {
        let now = self.clock.now();
        let Some(row) = read::get_card(&self.conn, &card.id)? else {
            return Ok(());
        };
        let mut retry = work::get_card_retry(&self.conn, &card.id)?.unwrap_or_default();
        if matches!(row.state.as_str(), "held" | "merged" | "cancelled") || retry.not_before > now {
            return Ok(());
        }
        let n = read::kv_get(&self.conn, streak)?
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            .min(u64::from(INFRA_LIMIT)) as u32
            + 1;
        orch_store::write(&mut self.conn, |tx| {
            if n >= INFRA_LIMIT {
                kv_set(tx, streak, &serde_json::json!(0), now)?;
                let why = format!("failed {n} times in a row: {error}");
                return holds::hold(tx, card, HoldKind::Infra, &why, None, None, now);
            }
            retry.not_before = now + 30.0 * f64::from(1u32 << (n - 1));
            work::save_card_retry(tx, &card.id, &retry, now)?;
            kv_set(tx, streak, &serde_json::json!(n), now)
        })?;
        Ok(())
    }

    fn ready(&mut self, config: &Config) -> Result<Readiness> {
        // People are answered during the preflight and the baseline run. Workers may be
        // running: a stop answered now reaches them at the next step.
        let mut answering = self
            .humans
            .as_ref()
            .map(|h| h.answering(&self.paths, self.clock, self.running.len() as i64));
        let (paths, python) = (&self.paths, &self.python);
        let runner = super::ports::aside(
            answering.as_mut().map(|a| a as &mut dyn Pump),
            &mut self.conn,
            || runtime::runner(paths, python),
        )?;
        let Some(full) = runtime::full_test(&self.conn, &self.repo)? else {
            return Ok(Readiness::Known);
        };
        let input = Baseline {
            tree: self.git.tree_of(crate::mergeq::MAIN_REF)?,
            environment: runner.identity().to_owned(),
            policy: config.snapshot.hash.clone(),
            full,
        };
        if self.baseline.as_ref() == Some(&input) {
            return Ok(Readiness::Known);
        }
        let git = &self.git;
        let (usable, stopped) = super::ports::aside(
            answering.as_mut().map(|a| a as &mut dyn Pump),
            &mut self.conn,
            || {
                let usable = runner
                    .run(git, &input.tree, &input.full, true)
                    .is_ok_and(|run| run.usable_baseline());
                // Asked at once, before the stop can be lifted again.
                (usable, !usable && runner.interrupted())
            },
        );
        if stopped {
            return Ok(Readiness::Stopped);
        }
        if !usable || self.git.tree_of(crate::mergeq::MAIN_REF)? != input.tree {
            return Ok(Readiness::Unusable);
        }
        self.baseline = Some(input);
        Ok(Readiness::Ran)
    }

    /// Keep, or clear, why a ready card could not start when nothing else in the database
    /// shows it ([`stall`]).
    fn note_dispatch_block(&mut self, why: Option<&str>) -> Result<()> {
        self.note_block(stall::dispatch_block_key(&self.repo), why)
    }

    /// As [`Self::note_dispatch_block`], for a cause that concerns this card alone.
    fn note_card_block(&mut self, card: &str, why: Option<&str>) -> Result<()> {
        self.note_block(stall::card_block_key(card), why)
    }

    fn note_block(&mut self, key: String, why: Option<&str>) -> Result<()> {
        let noted = read::kv_get(&self.conn, &key)?;
        if noted.as_ref().and_then(|v| v.as_str()) == why {
            return Ok(());
        }
        let now = self.clock.now();
        orch_store::write(&mut self.conn, |tx| {
            kv_set(tx, &key, &serde_json::json!(why), now)
        })?;
        Ok(())
    }

    /// The result of a check before dispatch, a failure noted as the reason cards wait.
    fn note_failed_check<T>(&mut self, result: Result<T>) -> Result<T> {
        if result.is_err() {
            self.note_dispatch_block(Some("environment_check_failed"))?;
        }
        result
    }

    fn dispatch(&mut self, cards: &[Card], failed: &mut Option<Error>) -> Result<bool> {
        let now = self.clock.now();
        if self.baseline_retry.is_some_and(|until| now < until) {
            return Ok(false);
        }
        self.binding_retry.retain(|_, until| now < *until);
        let mut checked = false;
        for card in cards.iter().filter(|c| c.state == CardState::Ready) {
            if self.delays.later.contains_key(&card.id)
                || !self.eligible(card)?
                || !rules::deps_ready(card, cards)
            {
                continue;
            }
            let mut config = applied::routes(&self.conn, kind_str(card.spec.kind))?;
            // The policy's memory mode and number of workers reach the shed controller even
            // while this card waits: the next step's measurement uses them.
            self.places.follow(&config);
            // As many run as the person set (§7.4): no other card starts before one ends, so
            // none of the checks below is worth its time. [`stall`] tells why they wait.
            if self.places.full(self.running.len()) {
                // The one thing a refused admission would have done: free the disk that the
                // workers still running need.
                if self.places.low_disk() {
                    step_engine(
                        &mut self.conn,
                        &self.repo,
                        &self.git,
                        &self.worktrees,
                        Some(&config),
                        &self.cards,
                        self.clock,
                    )
                    .sweep_kept_worktrees(true)?;
                }
                return Ok(false);
            }
            config
                .workers
                .retain(|o| !self.binding_retry.contains_key(&o.id));
            if config.workers.is_empty() {
                self.note_card_block(&card.id, Some("worker_unavailable"))?;
                continue;
            }
            let policy = config
                .snapshot
                .files
                .get("policy.toml")
                .map_or("", String::as_str);
            if card.spec.kind == CardKind::Build
                && backpressure::blocked(&self.conn, &self.repo, policy) != Some(false)
            {
                continue;
            }
            if !checked {
                let checked_environment =
                    runtime::validate_environment(&self.conn, &self.git, card, &config);
                self.note_failed_check(checked_environment)?;
                let readiness = self.ready(&config);
                let readiness = self.note_failed_check(readiness)?;
                // Applied while the preflight or the baseline ran: nothing starts with the
                // policy read before, and the next step checks again with the new one.
                let current = runtime::policy_current(&self.conn, &config.snapshot);
                // A baseline that just ran was the repository's own code, which may have
                // changed the repository since the check above. Check it again whether or not
                // a card may start, so that the step fails before more work runs on it. Under
                // a policy applied meanwhile the next step's preflight checks instead.
                if readiness != Readiness::Known && current {
                    runtime::validate_environment(&self.conn, &self.git, card, &config)?;
                }
                // Neither a reason nor a delay: the run is tried again once the stop is lifted.
                if readiness == Readiness::Stopped {
                    return Ok(false);
                }
                if readiness == Readiness::Unusable {
                    self.baseline_retry = Some(self.clock.now() + 30.0);
                    self.note_dispatch_block(Some("baseline_unusable"))?;
                    return Ok(false);
                }
                self.baseline_retry = None;
                self.note_dispatch_block(None)?;
                checked = true;
                if !current {
                    return Ok(false);
                }
            }
            // Only a card that its claim would take to admission pays for the integrity
            // check and the measurement, which otherwise took most of a step whose Ready
            // cards wait on a busy lineage. The claim asks the same questions again after
            // them, so a card that starts is checked after the decision that it may, and
            // as close to its launch as before.
            let may_start = step_engine(
                &mut self.conn,
                &self.repo,
                &self.git,
                &self.worktrees,
                Some(&config),
                &self.cards,
                self.clock,
            )
            .may_claim(&self.git, &card.id);
            if self.isolate(card, may_start, failed)? != Some(true) {
                continue;
            }
            let checked_environment =
                runtime::validate_environment(&self.conn, &self.git, card, &config);
            self.note_failed_check(checked_environment)?;
            self.sample(self.clock.now())?;
            let mut engine = step_engine(
                &mut self.conn,
                &self.repo,
                &self.git,
                &self.worktrees,
                Some(&config),
                &self.cards,
                self.clock,
            );
            engine.admission = Some(&mut self.places);
            let mut bound = None;
            let mut unavailable = None;
            let mut asked = false;
            let claim = engine.claim_worker(&self.git, &card.id, |route| {
                asked = true;
                if runtime::pending_stop(&self.paths) {
                    return false;
                }
                match self.pool.bind(&card.id, route) {
                    Ok(seat) => bound = seat,
                    Err(failure) => unavailable = Some((failure, route.clone())),
                }
                bound.is_some() && !runtime::pending_stop(&self.paths)
            });
            let Some(claim) = self.isolate(card, claim, failed)? else {
                continue;
            };
            if let Some((failure, route)) = unavailable {
                let now = self.clock.now();
                let (reason, delay) = match failure {
                    WorkerFailure::LoginRequired => ("worker login required", 60.0),
                    WorkerFailure::Drift => ("worker binding unavailable", 60.0),
                    _ => ("temporary worker binding failure", 30.0),
                };
                // A missing local adapter must not keep winning the ladder
                // or permanently disable routes used by another installation.
                self.binding_retry.insert(route.id.clone(), now + delay);
                orch_store::write(&mut self.conn, |tx| {
                    if matches!(
                        failure,
                        WorkerFailure::LimitReached | WorkerFailure::LimitUntil(_)
                    ) {
                        failure.apply_route(tx, &route, config.workers.iter(), now)?;
                    }
                    super::engine::event(
                        tx,
                        "admission_blocked",
                        crate::events::Level::Warn,
                        &[("host", "mac")],
                        serde_json::json!({"reasons":[reason]}),
                        now,
                    )
                })?;
            }
            if claim.is_some() {
                self.clear_step_errors(card)?;
            }
            let Some(claim) = claim else {
                if asked {
                    self.note_card_block(&card.id, Some("worker_unavailable"))?;
                } else if !self.places.blocked_reasons().is_empty() {
                    self.note_card_block(&card.id, Some("admission"))?;
                }
                continue;
            };
            self.note_card_block(&card.id, None)?;
            let claim = Arc::new(claim);
            let job = claim.work();
            let id = job.attempt_id.to_owned();
            let peak = peaks::expected(&self.conn, &job.offering.harness, card.spec.kind)?;
            let cli = crate::hold_actions::pinned_version(&self.paths.root, &job.offering.harness);
            let running = Running {
                claim,
                config,
                peak,
                seen: 0,
                pressure: Pressure::default(),
                cli,
            };
            self.places.gate.record_admit(&id, self.clock.now());
            let seat = bound.ok_or(Error::Invalid("claim has no worker binding"))?;
            match self.pool.start(seat, Arc::clone(&running.claim)) {
                Ok(()) => {
                    if let Some(humans) = &self.humans {
                        humans
                            .desk
                            .board()
                            .peek_store()
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .start_attempt(&id, &card.id, None);
                        self.live.start(&card.id, &id, self.clock.now());
                    }
                    self.running.insert(id, running);
                }
                Err(WorkerFailure::Transient) if runtime::pending_stop(&self.paths) => {
                    self.places.gate.record_ended(&id);
                    if record_stop(&self.paths, &mut self.conn, self.clock.now())? {
                        self.full_stop = true;
                        self.mark_full_stop();
                    }
                    running.claim.request_stop(StopKind::All);
                    self.finish(&running, WorkResult::Stopped { tree: None })?;
                }
                Err(failure) => {
                    self.places.gate.record_ended(&id);
                    self.finish(&running, WorkResult::Infra(failure))?;
                }
            }
            return Ok(true);
        }
        Ok(false)
    }
}

/// The cards by creation, then id. They are read in insertion order, which nearly always is
/// this one, so only a read out of this order is copied.
fn by_creation(cards: Arc<[Card]>) -> Arc<[Card]> {
    let order = |a: &Card, b: &Card| a.created_at.total_cmp(&b.created_at).then(a.id.cmp(&b.id));
    if cards.is_sorted_by(|a, b| order(a, b).is_le()) {
        return cards;
    }
    let mut sorted = cards.to_vec();
    sorted.sort_by(order);
    sorted.into()
}

/// Whether a stop or a pause keeps the manager from going on by itself.
fn held_back(conn: &Connection) -> bool {
    crate::control::paused(conn).unwrap_or(true)
        || read::active_stops(conn).map_or(true, |stops| stops.iter().any(|s| s.scope == "all"))
}

fn has_active_goal(conn: &Connection) -> std::result::Result<bool, orch_store::StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM goals WHERE state = 'active')",
        [],
        |r| r.get(0),
    )?)
}

/// The goals of `repo` that an earlier manager left between launch and their last merge.
fn under_way(
    conn: &Connection,
    repo: &str,
) -> std::result::Result<BTreeSet<String>, orch_store::StoreError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(BTreeSet::new());
    }
    let mut stmt = conn.prepare(
        "SELECT id FROM goals WHERE repo_id = ?1 AND state = 'active' \
         AND phase IN ('preparing', 'launching', 'running')",
    )?;
    let ids = stmt.query_map([repo], |r| r.get(0))?;
    Ok(ids.collect::<std::result::Result<_, _>>()?)
}

/// The `kv` key counting a card's failed steps in a row.
fn step_errors(card: &Card) -> String {
    format!("card:{}:step_errors", card.id)
}

/// A tick failure that concerns one card's git work, which the next tick retries or has
/// already held, rather than the manager's own state.
fn recoverable(error: &Error) -> bool {
    matches!(
        error,
        Error::Git(_) | Error::Pin(_) | Error::Candidate(_) | Error::Commit(_)
    )
}

/// The engine for one resident step. It never runs a worker itself: workers are
/// claimed and finished here, and each keeps its work under `worktrees`. With a
/// policy snapshot it uses that snapshot's worker and verifier routes. It reads the
/// cards again only if something was written since `cards` was filled.
fn step_engine<'a>(
    conn: &'a mut Connection,
    repo: &'a str,
    git: &'a Canonical,
    worktrees: &'a Path,
    config: Option<&'a Config>,
    cards: &CardCache,
    clock: &'a dyn Clock,
) -> Engine<'a> {
    let (workers, verifiers) = config.map_or((&[][..], &[][..]), |c| {
        (c.workers.as_slice(), c.verifiers.as_slice())
    });
    let mut engine =
        Engine::for_phase(conn, repo, git, workers, None, clock).with_verifiers(verifiers);
    engine.worktrees = Some(worktrees);
    engine.read_cards = Rc::clone(cards);
    engine
}

#[cfg(test)]
pub(super) mod tests {
    use std::cell::Cell;
    use std::convert::Infallible;
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    use orch_store::write::kv_set;

    use super::*;
    use crate::gitops::{Git, GitOptions, Run};
    use crate::manager::engine::CARD_READS;
    use crate::manager::ports::{Judge, Review, Verdict};
    use crate::manager::runtime::ENVIRONMENT_CHECKS;
    use crate::manager::{apply, local};
    use crate::mergeq::MAIN_REF;

    mod slow_checks;

    pub(in crate::manager) type Test<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    struct At;
    impl Clock for At {
        fn now(&self) -> f64 {
            2.0
        }
    }

    /// No card ever starts or is reviewed, so nothing is bound, started or judged.
    #[derive(Default)]
    pub(in crate::manager) struct Nothing {
        sampled: Cell<usize>,
    }

    impl Pool for Nothing {
        type Bound = Infallible;

        fn bind(
            &mut self,
            _: &str,
            _: &Offering,
        ) -> std::result::Result<Option<Infallible>, WorkerFailure> {
            Ok(None)
        }

        fn start(
            &mut self,
            bound: Infallible,
            _: Arc<Claim>,
        ) -> std::result::Result<(), WorkerFailure> {
            match bound {}
        }

        fn try_join(&mut self) -> Option<Completion> {
            None
        }

        fn measurements(&self) -> Vec<(String, i64)> {
            self.sampled.set(self.sampled.get() + 1);
            Vec::new()
        }
    }

    impl Judge for Nothing {
        fn judge(&mut self, _: Review<'_>) -> Verdict {
            unreachable!("no card waits for a verdict")
        }
    }

    /// Every route has a seat, and a started worker runs until the test ends.
    #[derive(Default)]
    struct Seats {
        binds: usize,
        /// The environment checks of the step so far at each bind.
        checked_at_bind: Vec<usize>,
        started: Vec<String>,
        sampled: Cell<usize>,
    }

    impl Pool for Seats {
        type Bound = ();

        fn bind(
            &mut self,
            _: &str,
            _: &Offering,
        ) -> std::result::Result<Option<()>, WorkerFailure> {
            self.binds += 1;
            self.checked_at_bind
                .push(ENVIRONMENT_CHECKS.with(std::cell::Cell::get));
            Ok(Some(()))
        }

        fn start(&mut self, (): (), claim: Arc<Claim>) -> std::result::Result<(), WorkerFailure> {
            self.started.push(claim.work().card.id.clone());
            Ok(())
        }

        fn try_join(&mut self) -> Option<Completion> {
            None
        }

        fn measurements(&self) -> Vec<(String, i64)> {
            self.sampled.set(self.sampled.get() + 1);
            Vec::new()
        }
    }

    /// A Mac with room for another worker, measured now.
    fn roomy() -> Option<MacPoint> {
        Some(MacPoint {
            ts: At.now(),
            h: 64 << 30,
            pressure: "normal".into(),
            disk_free: Some(120 << 30),
            ..MacPoint::default()
        })
    }

    /// A registered repo with one merged card in a done goal, in a file database so that
    /// another connection's commits show.
    pub(in crate::manager) fn registered(root: &Path) -> Test<StatePaths> {
        let paths = StatePaths::new(root.canonicalize()?);
        fs::set_permissions(&paths.root, fs::Permissions::from_mode(0o700))?;
        for name in ["repos", "worktrees", "repos/R1.git"] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(paths.root.join(name))?;
        }
        let path = paths.root.join("repos/R1.git");
        let path_text = path.to_str().ok_or("non-UTF-8 path")?;
        let git = Git::new(&paths.root.join("gitconfig"), GitOptions::default())?;
        git.run(&["init", "--bare", "-q", path_text], &Run::default())?;
        let baseline = Canonical::new(git, &path).integrity_baseline()?;
        let mut db = orch_store::open(paths.db())?;
        orch_store::migrate(&mut db)?;
        orch_store::write(&mut db, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at)
                    VALUES ('R1', 'src', ?1, 'main', 1)",
                [path_text],
            )?;
            tx.execute_batch(
                "INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, updated_at)
                    VALUES ('G1', 'R1', 'goal', 'done', '[]', 1, 1);
                INSERT INTO lineages (id, repo_id, owns_paths, test_ids, created_at, updated_at)
                    VALUES ('L1', 'R1', '[]', '[]', 1, 1);",
            )?;
            kv_set(tx, "repo:R1:integrity", &baseline, 1.0)
        })?;
        card(&mut db, "C00001", "merged", 1.0)?;
        Ok(paths)
    }

    pub(in crate::manager) fn apply_policy(db: &mut Connection, hosts: &str) -> Test {
        let policy = apply::tests::folder(hosts, apply::tests::ROUTES);
        let plan = apply::plan(db, policy.path())?;
        apply::apply(db, policy.path(), &plan.hash, 1.0)?;
        Ok(())
    }

    /// [`registered`] with an empty commit on main, the test routes applied, the goal active
    /// and one ready card, C00002, that may start. The integrity baseline is taken again
    /// with main in place.
    fn startable(root: &Path) -> Test<(StatePaths, Connection)> {
        let paths = registered(root)?;
        let mut db = orch_store::open(paths.db())?;
        let git = runtime::registered(&paths, &db, "R1")?;
        let empty = git.write_tree(&BTreeMap::new())?;
        git.set_ref(MAIN_REF, &git.commit_for_tree(&empty, None)?)?;
        let baseline = git.integrity_baseline()?;
        apply_policy(&mut db, "[hosts.mac]\nkind = 'mac'\n")?;
        orch_store::write(&mut db, |tx| {
            tx.execute("UPDATE goals SET state = 'active'", [])?;
            kv_set(tx, "repo:R1:integrity", &baseline, 1.0)
        })?;
        card(&mut db, "C00002", "ready", 2.0)?;
        Ok((paths, db))
    }

    /// Make main one commit of one file.
    fn commit_main(git: &Canonical, path: &str, text: &str) -> Test {
        let write = |args: &[&str], data: &[u8]| -> Test<String> {
            let out = git.run(
                args,
                Run {
                    input: Some(data),
                    ..Run::default()
                },
            )?;
            Ok(String::from_utf8(out.stdout)?.trim().to_owned())
        };
        let blob = write(&["hash-object", "-w", "--stdin"], text.as_bytes())?;
        let tree = write(
            &["mktree"],
            format!("100644 blob {blob}\t{path}\n").as_bytes(),
        )?;
        git.set_ref(MAIN_REF, &git.commit_for_tree(&tree, None)?)?;
        Ok(())
    }

    fn card(conn: &mut Connection, id: &str, state: &str, created_at: f64) -> Test {
        orch_store::write(conn, |tx| {
            tx.execute(
                "INSERT INTO cards
                    (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, created_at, updated_at)
                 VALUES (?1, 'G1', 'R1', 'L1', ?1, 'chore',
                         json_object('slug', ?1, 'kind', 'chore', 'title', 'T',
                                     'instructions', 'Edit t.txt'),
                         ?2, ?3, ?3)",
                (id, state, created_at),
            )?;
            Ok(())
        })?;
        Ok(())
    }

    /// The cards the resident's engines share, as the last step left them.
    fn shared(resident: &Resident<'_, Nothing>) -> Arc<[Card]> {
        let cards = resident.cards.borrow();
        Arc::clone(&cards.as_ref().expect("a step reads the cards").1)
    }

    fn ids(cards: &[Card]) -> Vec<&str> {
        cards.iter().map(|c| c.id.as_str()).collect()
    }

    /// Card reads on this thread since the last call.
    fn reads() -> usize {
        CARD_READS.with(|n| n.replace(0))
    }

    /// Environment checks on this thread since the last call.
    fn checks() -> usize {
        ENVIRONMENT_CHECKS.with(|n| n.replace(0))
    }

    #[test]
    fn steps_read_the_cards_again_only_after_a_write() -> Test {
        let tmp = tempfile::tempdir()?;
        let paths = registered(tmp.path())?;
        let python = paths.root.join("python");
        let mut measure = || None;
        let mut resident =
            Resident::open(&paths, "R1", &python, Nothing::default(), &mut measure, &At)?;
        let mut judge = Nothing::default();
        assert_eq!(resident.step(&mut judge)?, Step::Idle);
        let first = shared(&resident);
        assert_eq!(ids(&first), ["C00001"]);
        reads();
        assert_eq!(resident.step(&mut judge)?, Step::Idle);
        assert_eq!(reads(), 0);
        assert!(Arc::ptr_eq(&first, &shared(&resident)));

        card(&mut resident.conn, "C00002", "merged", 1.0)?;
        assert_eq!(resident.step(&mut judge)?, Step::Idle);
        let second = shared(&resident);
        assert_eq!(ids(&second), ["C00001", "C00002"]);
        assert_eq!(resident.step(&mut judge)?, Step::Idle);
        assert!(Arc::ptr_eq(&second, &shared(&resident)));
        assert!(Arc::ptr_eq(&second, &by_creation(Arc::clone(&second))));

        // Committed by another program, and created before the others.
        card(&mut orch_store::open(paths.db())?, "C00003", "merged", 0.5)?;
        assert_eq!(resident.step(&mut judge)?, Step::Idle);
        let third = shared(&resident);
        assert_eq!(ids(&third), ["C00001", "C00002", "C00003"]);
        assert_eq!(ids(&by_creation(third)), ["C00003", "C00001", "C00002"]);
        Ok(())
    }

    #[test]
    fn ready_cards_that_cannot_start_are_neither_read_again_nor_checked() -> Test {
        let Some(python) = local::test_python::python() else {
            return Ok(());
        };
        let tmp = tempfile::tempdir()?;
        let paths = registered(tmp.path())?;
        let mut db = orch_store::open(paths.db())?;
        apply_policy(&mut db, "[hosts.mac]\nkind = 'mac'\n")?;
        // A card of their lineage runs, so none of the ready ones may start.
        orch_store::write(&mut db, |tx| {
            tx.execute_batch(
                "UPDATE goals SET state = 'active'; UPDATE cards SET state = 'running';",
            )?;
            Ok(())
        })?;
        for id in ["C00002", "C00003", "C00004"] {
            card(&mut db, id, "ready", 1.0)?;
        }
        let mut measure = || None;
        let mut resident =
            Resident::open(&paths, "R1", &python, Nothing::default(), &mut measure, &At)?;
        let mut judge = Nothing::default();
        assert_eq!(resident.step(&mut judge)?, Step::Idle);
        reads();
        checks();
        resident.pool.sampled.set(0);
        assert_eq!(resident.step(&mut judge)?, Step::Idle);
        // The step's own measurement, and none for a card that cannot start.
        assert_eq!(resident.pool.sampled.get(), 1);
        // The preflight before the first ready card checks once a step; no card is checked
        // for a start it cannot make.
        assert_eq!(checks(), 1);
        // Each ready card's engine asks with the step's card read.
        assert_eq!(reads(), 0);
        Ok(())
    }

    /// A full test of main, which the preflight runs as the baseline.
    fn with_full_test(db: &mut Connection) -> Test {
        orch_store::write(db, |tx| {
            let full = serde_json::json!({"runner": "pytest", "argv": ["pytest", "-q"]});
            kv_set(tx, "repo:R1:full_test", &full, 1.0)
        })?;
        Ok(())
    }

    /// A full test that adds a hook to the canonical repository as it is collected, and that
    /// hook. Unless `usable`, its collection then fails, so it is no usable baseline.
    fn hooking_test(paths: &StatePaths, usable: bool) -> Test<(String, PathBuf)> {
        let hooks = paths.root.join("repos/R1.git/hooks");
        let test = format!(
            "import pathlib\n\n\
             hooks = pathlib.Path({:?})\n\
             hooks.mkdir(exist_ok=True)\n\
             (hooks / 'post-checkout').write_text('#!/bin/sh\\n')\n\
             {}\n\
             def test_hook():\n    \
                 pass\n",
            hooks.to_str().ok_or("non-UTF-8 path")?,
            if usable {
                ""
            } else {
                "raise RuntimeError('not collectable')\n"
            },
        );
        Ok((test, hooks.join("post-checkout")))
    }

    #[test]
    fn a_card_that_may_start_is_checked_and_measured_again_before_its_claim() -> Test {
        let Some(python) = local::test_python::python() else {
            return Ok(());
        };
        let tmp = tempfile::tempdir()?;
        let (paths, db) = startable(tmp.path())?;
        let mut measure = roomy;
        let mut resident =
            Resident::open(&paths, "R1", &python, Seats::default(), &mut measure, &At)?;
        let mut judge = Nothing::default();
        checks();
        assert_eq!(resident.step(&mut judge)?, Step::Progress);
        assert_eq!(resident.pool.started, ["C00002"]);
        assert_eq!(
            read::get_card(&db, "C00002")?.ok_or("card")?.state,
            "running"
        );
        // The preflight's check, then the card's own once it may start, both before its
        // seat was bound.
        assert_eq!(resident.pool.checked_at_bind, [2]);
        assert_eq!(checks(), 2);
        // The step's measurement, then the card's own, which its admission used.
        assert_eq!(resident.pool.sampled.get(), 2);
        Ok(())
    }

    #[test]
    fn a_repository_changed_after_the_preflight_keeps_the_card_from_starting() -> Test {
        let Some(python) = local::test_python::python() else {
            return Ok(());
        };
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        // The full test adds a hook to the canonical repository while the preflight runs it
        // as the baseline, after the preflight's first check passed.
        let (test, hook) = hooking_test(&paths, true)?;
        let git = runtime::registered(&paths, &db, "R1")?;
        commit_main(&git, "test_hook.py", &test)?;
        with_full_test(&mut db)?;
        let mut measure = roomy;
        let mut resident =
            Resident::open(&paths, "R1", &python, Seats::default(), &mut measure, &At)?;
        let mut judge = Nothing::default();
        checks();
        assert!(matches!(
            resident.step(&mut judge),
            Err(Error::Invalid("repository or applied policy changed"))
        ));
        assert!(hook.is_file());
        // The preflight checks again after the baseline and refuses the changed repository
        // before the card is claimed.
        assert_eq!(checks(), 2);
        assert_eq!(resident.pool.binds, 0);
        assert!(resident.pool.started.is_empty());
        assert!(read::list_attempts_for_card(&db, "C00002")?.is_empty());
        assert_eq!(read::get_card(&db, "C00002")?.ok_or("card")?.state, "ready");
        Ok(())
    }

    #[test]
    fn a_baseline_run_that_changes_the_repository_fails_the_step_even_when_no_card_may_start()
    -> Test {
        let Some(python) = local::test_python::python() else {
            return Ok(());
        };
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        // A card of its lineage runs, so C00002 may not start.
        orch_store::write(&mut db, |tx| {
            tx.execute("UPDATE cards SET state = 'running' WHERE id = 'C00001'", [])?;
            Ok(())
        })?;
        with_full_test(&mut db)?;
        let git = runtime::registered(&paths, &db, "R1")?;
        commit_main(&git, "test_ok.py", "def test_ok():\n    pass\n")?;
        let mut measure = roomy;
        let mut resident =
            Resident::open(&paths, "R1", &python, Seats::default(), &mut measure, &At)?;
        let mut judge = Nothing::default();
        checks();
        assert_eq!(resident.step(&mut judge)?, Step::Idle);
        // The preflight's check, and its check after the baseline ran.
        assert_eq!(checks(), 2);
        assert_eq!(resident.step(&mut judge)?, Step::Idle);
        // The baseline of this main tree is known: the preflight checks once, as in any step.
        // A failed check stops the dispatch for good, so this step comes before that one.
        assert_eq!(checks(), 1);
        // Main moves to a full test that adds a hook, which the next preflight runs.
        let (test, hook) = hooking_test(&paths, true)?;
        commit_main(&git, "test_hook.py", &test)?;
        assert!(matches!(
            resident.step(&mut judge),
            Err(Error::Invalid("repository or applied policy changed"))
        ));
        assert!(hook.is_file());
        assert_eq!(checks(), 2);
        assert!(resident.stopping());
        assert_eq!(resident.pool.binds, 0);
        assert!(read::list_attempts_for_card(&db, "C00002")?.is_empty());
        Ok(())
    }

    #[test]
    fn an_unusable_baseline_run_that_changes_the_repository_fails_the_step_too() -> Test {
        let Some(python) = local::test_python::python() else {
            return Ok(());
        };
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let (test, hook) = hooking_test(&paths, false)?;
        let git = runtime::registered(&paths, &db, "R1")?;
        commit_main(&git, "test_hook.py", &test)?;
        with_full_test(&mut db)?;
        let mut measure = roomy;
        let mut resident =
            Resident::open(&paths, "R1", &python, Seats::default(), &mut measure, &At)?;
        let mut judge = Nothing::default();
        checks();
        // Not the wait for a usable baseline: the repository changed while it ran.
        assert!(matches!(
            resident.step(&mut judge),
            Err(Error::Invalid("repository or applied policy changed"))
        ));
        assert!(hook.is_file());
        assert_eq!(checks(), 2);
        assert_eq!(resident.pool.binds, 0);
        Ok(())
    }

    #[test]
    fn a_policy_applied_while_the_baseline_runs_starts_nothing_until_the_next_step() -> Test {
        let Some(python) = local::test_python::python() else {
            return Ok(());
        };
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        with_full_test(&mut db)?;
        // Another writer applies the same files anew while the baseline runs, as a person
        // confirming the plan on the human socket would.
        let file = paths.db();
        let test = format!(
            "import sqlite3\n\n\
             def test_apply_again():\n    \
                 db = sqlite3.connect({:?})\n    \
                 db.execute('INSERT INTO policy_snapshots(hash, files, applied_at) \
                             SELECT hash, files, applied_at + 1 FROM policy_snapshots \
                             ORDER BY id DESC LIMIT 1')\n    \
                 db.commit()\n    \
                 db.close()\n",
            file.to_str().ok_or("non-UTF-8 path")?,
        );
        commit_main(
            &runtime::registered(&paths, &db, "R1")?,
            "test_apply.py",
            &test,
        )?;
        let mut measure = roomy;
        let mut resident =
            Resident::open(&paths, "R1", &python, Seats::default(), &mut measure, &At)?;
        let mut judge = Nothing::default();
        checks();
        assert_eq!(resident.step(&mut judge)?, Step::Idle);
        // Nothing starts under the policy read before, and the step does not fail: the next
        // preflight checks under the new one.
        assert_eq!(checks(), 1);
        assert!(!resident.stopping());
        assert_eq!(resident.pool.binds, 0);
        assert_eq!(resident.step(&mut judge)?, Step::Progress);
        assert_eq!(resident.pool.started, ["C00002"]);
        // The baseline of these files is known: the preflight's check and the card's own.
        assert_eq!(checks(), 2);
        Ok(())
    }

    #[test]
    fn the_check_refuses_a_policy_applied_after_the_routes_were_read() -> Test {
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let git = runtime::registered(&paths, &db, "R1")?;
        let row = read::get_card(&db, "C00002")?.ok_or("card")?;
        let card = super::super::codec::card_from_row(&row)?;
        let read_before = applied::routes(&db, "chore")?;
        runtime::validate_environment(&db, &git, &card, &read_before)?;
        apply_policy(&mut db, "[hosts.mac]\nkind = 'mac'\n# applied again\n")?;
        assert!(matches!(
            runtime::validate_environment(&db, &git, &card, &read_before),
            Err(Error::Invalid("repository or applied policy changed"))
        ));
        runtime::validate_environment(&db, &git, &card, &applied::routes(&db, "chore")?)?;
        Ok(())
    }

    #[test]
    fn open_recovers_pending_undo_revert_before_ordinary_merge_recovery() -> Test {
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let git = runtime::registered(&paths, &db, "R1")?;
        let base_sha = git.rev_parse("refs/heads/main")?;
        commit_main(&git, "undo_target.txt", "before revert\n")?;
        let c1_sha = git.rev_parse("refs/heads/main")?;
        commit_main(&git, "undo_target.txt", "")?;
        let revert_sha = git.rev_parse("refs/heads/main")?;

        // Seed M1 (merged) and M2 (committing revert_of = M1) already present on canonical main.
        orch_store::write(&mut db, |tx| {
            tx.execute(
                "UPDATE cards SET state = 'merged', updated_at = 95.0 WHERE id = 'C00001'",
                [],
            )?;
            tx.execute(
                "INSERT INTO merges \
                 (id, card_id, repo_id, candidate_sha, expected_old_sha, status, \
                  enqueued_at, updated_at, merged_at) \
                 VALUES ('M1', 'C00001', 'R1', ?1, ?2, 'merged', 90.0, 95.0, 95.0)",
                (&c1_sha, &base_sha),
            )?;
            tx.execute(
                "INSERT INTO merges \
                 (id, card_id, repo_id, candidate_sha, expected_old_sha, status, \
                  enqueued_at, updated_at, revert_of) \
                 VALUES ('M2', 'C00001', 'R1', ?1, ?2, 'committing', 96.0, 96.0, 'M1')",
                (&revert_sha, &c1_sha),
            )?;
            Ok(())
        })?;

        let python = PathBuf::from("/usr/bin/python3");
        let mut measure = roomy;
        let _resident = Resident::open(&paths, "R1", &python, Seats::default(), &mut measure, &At)?;

        // M2 must be finalized by undo recovery (card held with hold_kind = human_undo), NOT
        // mistakenly settled as a normal card merge by engine.recover().
        let m2_status: String =
            db.query_row("SELECT status FROM merges WHERE id = 'M2'", [], |r| {
                r.get(0)
            })?;
        assert_eq!(m2_status, "merged");
        let card = read::get_card(&db, "C00001")?.ok_or("card C00001")?;
        assert_eq!(card.state, "held");
        assert_eq!(card.hold_kind.as_deref(), Some("human_undo"));
        Ok(())
    }

    #[test]
    fn foreground_lease_loss_transition_pauses_and_skips_unattended_mode() -> Test {
        let tmp = tempfile::tempdir()?;
        let (_paths, mut db) = startable(tmp.path())?;
        orch_store::write(&mut db, |tx| {
            orch_store::v4::set_goal_phase(tx, "G1", "running", 90.0)
        })?;

        // Unattended mode ignores lease loss.
        assert!(!pause_on_foreground_lease_loss(
            &mut db,
            orch_contract::LeaseState::Held,
            orch_contract::LeaseState::Lost,
            orch_contract::RunMode::Unattended,
            100.0,
        )?);
        assert!(!crate::control::paused(&db)?);

        // Foreground transition into Lost durably pauses and surfaces RecoveryBanner.
        assert!(pause_on_foreground_lease_loss(
            &mut db,
            orch_contract::LeaseState::Held,
            orch_contract::LeaseState::Lost,
            orch_contract::RunMode::Foreground,
            101.0,
        )?);
        assert!(crate::control::paused(&db)?);
        let mut facts = EngineFacts::new("run-lease", 90.0);
        facts.lease = orch_contract::LeaseState::Lost;
        let snap =
            crate::uxview::snapshot(&db, &facts, 102.0, &mut crate::uxview::TodoVersions::new())
                .map_err(|_| Error::Invalid("snapshot"))?;
        assert_eq!(snap.engine.state, orch_contract::EngineState::Paused);
        assert_eq!(snap.engine.paused_reason.as_deref(), Some("lease_lost"));
        assert!(snap.recovery.is_some());

        // Subsequent Lost -> Lost ticks do NOT re-pause after recovery_resume clears the pause.
        orch_store::write(&mut db, |tx| {
            crate::control::recovery_resume(tx, &["G1".to_owned()], 103.0)
                .map(|_| ())
                .map_err(|_| orch_store::StoreError::Invalid("recovery_resume"))
        })?;
        assert!(!crate::control::paused(&db)?);
        assert!(!pause_on_foreground_lease_loss(
            &mut db,
            orch_contract::LeaseState::Lost,
            orch_contract::LeaseState::Lost,
            orch_contract::RunMode::Foreground,
            104.0,
        )?);
        assert!(!crate::control::paused(&db)?);
        Ok(())
    }

    /// U34: a goal the last manager left goes on by itself, and the screen says so. A pause
    /// of a person is no restart to report.
    #[test]
    fn a_restart_names_the_goals_it_goes_on_with() -> Test {
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        orch_store::write(&mut db, |tx| {
            orch_store::v4::set_goal_phase(tx, "G1", "running", 90.0)
        })?;
        let mut measure = roomy;
        let mut resident = Resident::open(
            &paths,
            "R1",
            Path::new("/usr/bin/python3"),
            Seats::default(),
            &mut measure,
            &At,
        )?;
        resident.serve_humans(ServerOptions::new(Arc::new(|_| {
            crate::human::server::PeerContext::new(
                None,
                crate::peercheck::PeerVerdict {
                    level: crate::peercheck::PeerLevel::Operate,
                    reasons: Vec::new(),
                    agent: None,
                },
            )
        })))?;
        let facts = resident.humans.as_ref().ok_or("no screens")?.facts.clone();
        let shown =
            |db: &Connection| crate::uxview::snapshot(db, &facts, 100.0, &mut Default::default());
        let snap = shown(&db)?;
        let banner = snap.recovery.ok_or("no banner")?;
        assert_eq!(
            (banner.cause.as_str(), banner.goal_ids),
            ("restart", vec!["G1".to_owned()])
        );
        assert!(
            snap.goals
                .iter()
                .all(|g| g.interrupted == (g.goal_id == "G1"))
        );
        orch_store::write(&mut db, |tx| {
            orch_store::write::kv_set(tx, "paused", &serde_json::json!({"since": 95.0}), 95.0)
        })?;
        assert_eq!(shown(&db)?.recovery, None);
        // Once the person resumes, the restart is old news.
        resident.publish();
        let facts = &resident.humans.as_ref().ok_or("no screens")?.facts;
        assert!(facts.restarted_goals.is_empty());
        Ok(())
    }

    /// §26.7: with no screen, a manager whose queue is paused or that has no goal ends after a
    /// minute. A lost screen's pause goes when one is back and no goal was interrupted.
    #[test]
    fn a_manager_no_screen_watches_ends_once_nothing_goes_on() -> Test {
        use orch_contract::LeaseState::{Held, Lost, Released};
        struct Later(Cell<f64>);
        impl Clock for Later {
            fn now(&self) -> f64 {
                self.0.get()
            }
        }
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        orch_store::write(&mut db, |tx| {
            orch_store::v4::set_goal_phase(tx, "G1", "intake", 90.0)
        })?;
        let clock = Later(Cell::new(100.0));
        let mut measure = roomy;
        let mut resident = Resident::open(
            &paths,
            "R1",
            Path::new("/usr/bin/python3"),
            Seats::default(),
            &mut measure,
            &clock,
        )?;
        resident.serve_humans(ServerOptions::new(Arc::new(|_| {
            crate::human::server::PeerContext::new(
                None,
                crate::peercheck::PeerVerdict {
                    level: crate::peercheck::PeerLevel::Operate,
                    reasons: Vec::new(),
                    agent: None,
                },
            )
        })))?;
        let ends = |resident: &mut Resident<'_, _>, lease| -> std::result::Result<bool, Error> {
            resident.sync_lease_state(lease)?;
            for wait in [0.0, 59.0, 2.0] {
                clock.0.set(clock.0.get() + wait);
                assert!(!resident.stopping());
                resident.end_unwatched()?;
            }
            // The next one starts as a new manager would.
            resident.unwatched_since = None;
            Ok(std::mem::take(&mut resident.unwatched))
        };
        // G1 is active and goes on in the background; a lost screen pauses the queue.
        assert!(!ends(&mut resident, Held)?);
        assert!(!ends(&mut resident, Released)?);
        assert!(ends(&mut resident, Lost)?);
        assert!(crate::control::paused(&db)?);
        // G1 was not under way, so no banner could ask to resume it.
        assert!(!ends(&mut resident, Held)?);
        assert!(!crate::control::paused(&db)?);
        assert!(!ends(&mut resident, Released)?);
        orch_store::write(&mut db, |tx| {
            tx.execute("UPDATE goals SET state = 'done'", [])?;
            Ok(())
        })?;
        assert!(ends(&mut resident, Released)?);

        // No screen came at all: the same as a lost one, once a lease's time is over.
        let humans = resident.humans.as_mut().ok_or("no screens")?;
        humans.facts.lease = orch_contract::LeaseState::NotUsed;
        resident.sync_lease()?;
        assert!(!ends(&mut resident, orch_contract::LeaseState::NotUsed)?);
        let humans = resident.humans.as_mut().ok_or("no screens")?;
        humans.since = Instant::now()
            .checked_sub(crate::human::handler::LEASE_TTL)
            .ok_or("clock")?;
        assert!(ends(&mut resident, orch_contract::LeaseState::NotUsed)?);

        // A screen that came during a long step is shown before the step ends, so it renews.
        let humans = resident.humans.as_ref().ok_or("no screens")?;
        let board = humans.desk.board();
        board.take_lease().map_err(|_| "the lease is free")?;
        let mut answering = humans.answering(&paths, &clock, 0);
        answering.begin(&mut db);
        assert_eq!(board.shown_lease(), Some(Lost));
        answering.serve(&mut db, Duration::ZERO);
        assert_eq!(board.shown_lease(), Some(Held));

        // A goal that was under way keeps the pause until the screen resumes it.
        orch_store::write(&mut db, |tx| {
            tx.execute("UPDATE goals SET state = 'active'", [])?;
            orch_store::v4::set_goal_phase(tx, "G1", "running", 90.0)
        })?;
        assert!(ends(&mut resident, Lost)?);
        resident.sync_lease_state(Held)?;
        assert!(crate::control::paused(&db)?);
        Ok(())
    }

    /// The minute is over, but the manager still answers until its next step: a person who
    /// comes back by then keeps it.
    #[test]
    fn a_screen_that_comes_back_before_the_unwatched_end_keeps_the_manager() -> Test {
        struct Later(Cell<f64>);
        impl Clock for Later {
            fn now(&self) -> f64 {
                self.0.get()
            }
        }
        for back in [false, true] {
            let tmp = tempfile::tempdir()?;
            let (paths, db) = startable(tmp.path())?;
            db.execute("UPDATE goals SET state = 'done'", [])?;
            let clock = Later(Cell::new(100.0));
            let python = PathBuf::from("/usr/bin/python3");
            let mut measure = roomy;
            let mut resident = Resident::open(
                &paths,
                "R1",
                &python,
                Seats::default(),
                &mut measure,
                &clock,
            )?;
            resident.serve_humans(ServerOptions::new(Arc::new(|_| {
                crate::human::server::PeerContext::new(
                    None,
                    crate::peercheck::PeerVerdict {
                        level: crate::peercheck::PeerLevel::Operate,
                        reasons: Vec::new(),
                        agent: None,
                    },
                )
            })))?;
            // The terminal that started it went before its screen came.
            resident.humans.as_mut().ok_or("no screens")?.since = Instant::now()
                .checked_sub(crate::human::handler::LEASE_TTL)
                .ok_or("clock")?;
            for wait in [0.0, 61.0] {
                assert!(!resident.stopping());
                clock.0.set(clock.0.get() + wait);
                assert_ne!(resident.step(&mut Nothing::default())?, Step::Stopped);
            }
            assert!(resident.stopping());
            if back {
                let humans = resident.humans.as_ref().ok_or("no screens")?;
                let taken = humans.desk.board().take_lease();
                taken.map_err(|_| "the lease is free")?;
            }
            let step = resident.step(&mut Nothing::default())?;
            assert_eq!(step == Step::Stopped, !back, "{step:?}");
            assert_eq!(resident.stopping(), !back);
        }
        Ok(())
    }

    /// §22.3: the lease rules are off in unattended mode. A screen that never came, or one that
    /// went without an exit choice, pauses nothing there, so `orch status` (the live snapshot)
    /// must not call the engine paused while work goes on.
    #[test]
    fn an_unattended_manager_without_a_screen_reads_as_running() -> Test {
        let tmp = tempfile::tempdir()?;
        let (paths, _db) = startable(tmp.path())?;
        let python = PathBuf::from("/usr/bin/python3");
        let mut measure = roomy;
        let mut resident =
            Resident::open(&paths, "R1", &python, Seats::default(), &mut measure, &At)?;
        resident.serve_humans(ServerOptions::new(Arc::new(|_| {
            crate::human::server::PeerContext::new(
                None,
                crate::peercheck::PeerVerdict {
                    level: crate::peercheck::PeerLevel::Operate,
                    reasons: Vec::new(),
                    agent: None,
                },
            )
        })))?;
        resident.set_run_mode(orch_contract::RunMode::Unattended);
        // No screen took the lease within a lease's time.
        let humans = resident.humans.as_mut().ok_or("no screens")?;
        humans.since = Instant::now()
            .checked_sub(crate::human::handler::LEASE_TTL)
            .ok_or("clock")?;
        resident.sync_lease()?;
        assert!(!crate::control::paused(&resident.conn)?);
        let facts = &resident.humans.as_ref().ok_or("no screens")?.facts;
        let snap = crate::uxview::snapshot(
            &resident.conn,
            facts,
            200.0,
            &mut crate::uxview::TodoVersions::new(),
        )
        .map_err(|_| Error::Invalid("snapshot"))?;
        assert_eq!(snap.engine.paused_reason, None);
        assert_eq!(snap.engine.state, orch_contract::EngineState::Running);
        Ok(())
    }

    /// A lease lost in unattended mode stops nothing; once a person applies foreground mode,
    /// the manager without a screen pauses as any foreground one does.
    #[test]
    fn a_lease_lost_unattended_pauses_only_once_foreground_is_applied() -> Test {
        use orch_contract::LeaseState::{Held, Lost};
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let policy = apply::tests::folder("[hosts.mac]\nkind = 'mac'\n", apply::tests::ROUTES);
        let set_mode = |db: &mut Connection, mode: &str, now: f64| -> Test {
            fs::write(
                policy.path().join("policy.toml"),
                format!("[run]\nmode = \"{mode}\"\n"),
            )?;
            let plan = apply::plan(db, policy.path())?;
            apply::apply(db, policy.path(), &plan.hash, now)?;
            Ok(())
        };
        set_mode(&mut db, "unattended", 2.0)?;
        let python = PathBuf::from("/usr/bin/python3");
        let mut measure = roomy;
        let mut resident =
            Resident::open(&paths, "R1", &python, Seats::default(), &mut measure, &At)?;
        resident.serve_humans_with_control(
            ServerOptions::new(Arc::new(|_| {
                crate::human::server::PeerContext::new(
                    None,
                    crate::peercheck::PeerVerdict {
                        level: crate::peercheck::PeerLevel::Operate,
                        reasons: Vec::new(),
                        agent: None,
                    },
                )
            })),
            policy.path().to_owned(),
            None,
        )?;
        let shown = |resident: &Resident<'_, Seats>| -> std::result::Result<_, Error> {
            let facts = &resident
                .humans
                .as_ref()
                .ok_or(Error::Invalid("screens"))?
                .facts;
            let mut versions = crate::uxview::TodoVersions::new();
            let snap = crate::uxview::snapshot(&resident.conn, facts, 200.0, &mut versions)
                .map_err(|_| Error::Invalid("snapshot"))?;
            Ok((snap.engine.state, snap.engine.paused_reason))
        };
        resident.sync_lease_state(Held)?;
        resident.sync_lease_state(Lost)?;
        assert!(!crate::control::paused(&db)?);
        assert_eq!(
            shown(&resident)?,
            (orch_contract::EngineState::Running, None)
        );

        set_mode(&mut db, "foreground", 3.0)?;
        assert!(resident.sync_lease_state(Lost)?);
        assert!(crate::control::paused(&db)?);
        assert_eq!(
            shown(&resident)?,
            (
                orch_contract::EngineState::Paused,
                Some("lease_lost".to_owned())
            )
        );
        Ok(())
    }

    /// Nothing to start, so that a step needs no Python with pytest.
    fn without_work(root: &Path) -> Test<(StatePaths, Connection)> {
        let (paths, db) = startable(root)?;
        db.execute("UPDATE cards SET state = 'cancelled'", [])?;
        Ok((paths, db))
    }

    fn operator() -> ServerOptions {
        ServerOptions::new(Arc::new(|_| {
            crate::human::server::PeerContext::new(
                None,
                crate::peercheck::PeerVerdict {
                    level: crate::peercheck::PeerLevel::Operate,
                    reasons: Vec::new(),
                    agent: None,
                },
            )
        }))
    }

    #[test]
    fn the_clis_on_path_are_looked_at_beside_the_steps() -> Test {
        use crate::platform::promote::tests::{launchctl, platform};
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = without_work(tmp.path())?;
        let policy = apply::tests::folder("[hosts.mac]\nkind = 'mac'\n", apply::tests::ROUTES);
        let plan = apply::plan(&db, policy.path())?;
        apply::apply(&mut db, policy.path(), &plan.hash, 2.0)?;
        let clock = StepClock(Cell::new(100.0));
        let mut measure = roomy;
        let mut judge = Nothing::default();
        let mut resident = resident_at(&paths, &clock, &mut measure)?;
        let asked: Arc<Mutex<Vec<String>>> = Arc::default();
        let mut platform = platform(&paths.root, launchctl(true));
        platform.clis = ["claude", "never-in-a-route"]
            .map(|harness| orch_harness::Capability {
                harness,
                ..follow::tests::CAP
            })
            .into();
        let heard = Arc::clone(&asked);
        platform.find = Arc::new(move |name| {
            heard.lock().unwrap().push(name.to_owned());
            None
        });
        let board =
            Board::reading(policy.path().to_owned(), None).with_platform(Arc::new(platform));
        resident.serve_humans_with_board(operator(), board)?;
        let row = |db: &Connection| orch_store::notices::get(db, "cli_stopped:claude");

        resident.step(&mut judge)?;
        let looked = |resident: &Resident<'_, Seats>| {
            for _ in 0..500 {
                if resident.clis.as_ref().is_none_or(JoinHandle::is_finished) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("the look at the CLIs does not end");
        };
        looked(&resident);
        assert_eq!(*asked.lock().unwrap(), ["claude"], "a route uses it");
        assert!(row(&db)?.is_none());
        clock.0.set(100.0 + LOOK_EVERY);
        resident.step(&mut judge)?;
        assert_eq!(row(&db)?.map(|n| n.level), Some("high".to_owned()));
        // Without a copy to run it looks again after ten minutes.
        clock.0.set(100.0 + CLIS_SOON);
        resident.step(&mut judge)?;
        assert!(resident.clis.is_none());
        clock.0.set(110.0 + CLIS_SOON);
        resident.step(&mut judge)?;
        looked(&resident);
        assert_eq!(asked.lock().unwrap().len(), 2);
        Ok(())
    }

    /// §19.4, §23.2: in unattended mode a job that is gone is a row, a full stop leaves the
    /// manager running, and going back to foreground takes the jobs away.
    #[test]
    fn the_background_jobs_follow_the_run_mode() -> Test {
        use crate::platform::promote::tests::{launchctl, platform};
        use orch_contract::{PromoteStep, StepStatus};
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = without_work(tmp.path())?;
        let policy = apply::tests::folder("[hosts.mac]\nkind = 'mac'\n", apply::tests::ROUTES);
        let set_mode = |db: &mut Connection, mode: &str, now: f64| -> Test {
            fs::write(
                policy.path().join("policy.toml"),
                format!("[run]\nmode = \"{mode}\"\n"),
            )?;
            let plan = apply::plan(db, policy.path())?;
            apply::apply(db, policy.path(), &plan.hash, now)?;
            Ok(())
        };
        set_mode(&mut db, "unattended", 2.0)?;
        let clock = StepClock(Cell::new(100.0));
        let mut measure = roomy;
        let mut judge = Nothing::default();
        let mut resident = resident_at(&paths, &clock, &mut measure)?;
        let tools = launchctl(true);
        let platform = Arc::new(platform(&paths.root, tools.clone()));
        let board =
            Board::reading(policy.path().to_owned(), None).with_platform(Arc::clone(&platform));
        resident.serve_humans_with_board(operator(), board)?;
        let row = |db: &Connection| orch_store::notices::get(db, crate::manager::DAEMON_MISSING);

        assert_eq!(resident.step(&mut judge)?, Step::Progress);
        assert!(row(&db)?.is_some());
        // Notices are off until the person turns them on.
        assert!(resident.telling.is_none());
        // Looked at once an hour, not at every step.
        platform.run(PromoteStep::Daemon, true)?;
        platform.run(PromoteStep::Finish, true)?;
        tools.taken();
        resident.step(&mut judge)?;
        assert!(row(&db)?.is_some() && tools.taken().is_empty());
        clock.0.set(100.0 + super::super::setup::PERIOD_S);
        resident.step(&mut judge)?;
        assert!(row(&db)?.is_none());

        // The system would start a manager that ends on the stop at once.
        orch_store::write(&mut db, |tx| {
            crate::control::stop(tx, "all", None, 0, 200.0)
                .map(|_| ())
                .map_err(|_| orch_store::StoreError::Invalid("stop"))
        })?;
        assert_eq!(resident.step(&mut judge)?, Step::Idle);
        assert!(resident.stopping());
        orch_store::write(&mut db, |tx| {
            crate::control::resume(tx, "all", None, 300.0)
                .map(|_| ())
                .map_err(|_| orch_store::StoreError::Invalid("resume"))
        })?;

        set_mode(&mut db, "foreground", 4000.0)?;
        resident.step(&mut judge)?;
        assert!(!platform.registered() && !platform.promoted());
        assert_eq!(
            crate::platform::setup_file::step(&paths, PromoteStep::Daemon),
            StepStatus::Pending
        );
        Ok(())
    }

    /// §23.2: a person who registered the jobs and closed the screen before the last step
    /// stays in foreground mode, which has none. So does one who goes back during a full stop,
    /// where the job that is kept alive would start the manager again.
    #[test]
    fn foreground_mode_keeps_no_background_jobs() -> Test {
        use crate::platform::promote::tests::{launchctl, platform};
        use orch_contract::LeaseState::{Held, Lost};
        use orch_contract::PromoteStep;
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = without_work(tmp.path())?;
        let policy = apply::tests::folder("[hosts.mac]\nkind = 'mac'\n", apply::tests::ROUTES);
        let set_mode = |db: &mut Connection, mode: &str, now: f64| -> Test {
            fs::write(
                policy.path().join("policy.toml"),
                format!("[run]\nmode = \"{mode}\"\n"),
            )?;
            let plan = apply::plan(db, policy.path())?;
            apply::apply(db, policy.path(), &plan.hash, now)?;
            Ok(())
        };
        set_mode(&mut db, "foreground", 2.0)?;
        let clock = StepClock(Cell::new(100.0));
        let mut measure = roomy;
        let mut judge = Nothing::default();
        let mut resident = resident_at(&paths, &clock, &mut measure)?;
        let platform = Arc::new(platform(&paths.root, launchctl(true)));
        let board =
            Board::reading(policy.path().to_owned(), None).with_platform(Arc::clone(&platform));
        resident.serve_humans_with_board(operator(), board)?;
        resident.sync_lease_state(Held)?;
        platform.run(PromoteStep::Daemon, false)?;
        let mut at = 100.0;
        let mut look = |resident: &mut Resident<'_, Seats>, lease| -> Test {
            resident.sync_lease_state(lease)?;
            at += super::super::setup::PERIOD_S;
            resident.check_jobs(at)?;
            Ok(())
        };
        look(&mut resident, Held)?;
        assert!(platform.registered(), "the person is still at it");
        look(&mut resident, Lost)?;
        assert!(!platform.registered());

        platform.run(PromoteStep::Daemon, false)?;
        platform.run(PromoteStep::Finish, false)?;
        set_mode(&mut db, "unattended", 20_000.0)?;
        clock.0.set(20_001.0);
        resident.step(&mut judge)?;
        orch_store::write(&mut db, |tx| {
            crate::control::stop(tx, "all", None, 0, 20_002.0)
                .map(|_| ())
                .map_err(|_| orch_store::StoreError::Invalid("stop"))
        })?;
        assert_eq!(resident.step(&mut judge)?, Step::Idle);
        assert!(platform.registered());
        set_mode(&mut db, "foreground", 20_003.0)?;
        resident.step(&mut judge)?;
        assert!(!platform.registered() && !platform.promoted());
        Ok(())
    }

    /// §6.4: a keychain can be locked right after the login of the person.
    #[test]
    fn a_kept_value_that_cannot_be_read_yet_is_masked_later() -> Test {
        use crate::platform::Ran;
        use crate::platform::promote::tests::platform;
        use crate::platform::setup_file::record_credential;
        use crate::platform::tests::{Recorded, ok};
        let tmp = tempfile::tempdir()?;
        let (paths, _db) = without_work(tmp.path())?;
        let clock = StepClock(Cell::new(100.0));
        let mut measure = roomy;
        let mut judge = Nothing::default();
        let mut resident = resident_at(&paths, &clock, &mut measure)?;
        let open = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let unlocked = Arc::clone(&open);
        let tools = Arc::new(Recorded::new(move |argv| match argv {
            [.., "hf-token", "-w"] => ok("first-kept-value"),
            [.., "-w"] if unlocked.load(std::sync::atomic::Ordering::SeqCst) => {
                ok("second-kept-value")
            }
            _ => Ran::default(),
        }));
        record_credential(&paths, "hf-token", 1.0)?;
        let platform = Arc::new(platform(&paths.root, tools.clone()));
        let board = Board::new().with_platform(platform);
        resident.serve_humans_with_board(operator(), board)?;
        let masked = |value: &str| crate::redact::current().has_registered(value);
        resident.step(&mut judge)?;
        assert!(masked("first-kept-value"));
        record_credential(&paths, "openai-api", 2.0)?;
        clock.0.set(100.0 + LOOK_EVERY);
        resident.step(&mut judge)?;
        assert!(masked("first-kept-value") && !masked("second-kept-value"));
        // It is not asked for at every look: a locked keychain may ask the person.
        tools.taken();
        clock.0.set(100.0 + 2.0 * LOOK_EVERY);
        resident.step(&mut judge)?;
        assert!(tools.taken().is_empty());
        open.store(true, std::sync::atomic::Ordering::SeqCst);
        clock.0.set(200.0 + CLIS_SOON);
        resident.step(&mut judge)?;
        assert!(masked("first-kept-value") && masked("second-kept-value"));
        tools.taken();
        clock.0.set(300.0 + 2.0 * CLIS_SOON);
        resident.step(&mut judge)?;
        assert!(tools.taken().is_empty(), "all of them are masked");
        Ok(())
    }

    #[test]
    fn serve_humans_wires_state_root_and_peek_store() -> Test {
        let tmp = tempfile::tempdir()?;
        let (paths, _db) = startable(tmp.path())?;
        let python = PathBuf::from("/usr/bin/python3");
        let mut measure = roomy;
        let mut resident =
            Resident::open(&paths, "R1", &python, Seats::default(), &mut measure, &At)?;
        let opts = ServerOptions::new(Arc::new(|_| {
            crate::human::server::PeerContext::new(
                None,
                crate::peercheck::PeerVerdict {
                    level: crate::peercheck::PeerLevel::Operate,
                    reasons: Vec::new(),
                    agent: None,
                },
            )
        }));
        resident.serve_humans(opts)?;
        let peek = resident.peek_store().ok_or("peek_store missing")?;
        {
            let mut guard = peek.lock().unwrap();
            assert!(guard.start_attempt("A00001", "C00001", None));
            guard.record_raw_chunk("A00001", "hello from resident worker\n");
        }
        assert!(
            peek.lock()
                .unwrap()
                .raw_log_page("A00001", 0)
                .is_some_and(|p| p
                    .lines
                    .iter()
                    .any(|l| l.text.contains("hello from resident worker")))
        );
        Ok(())
    }

    #[test]
    fn the_away_briefing_after_a_lost_lease_keeps_the_applied_verify_share_target() -> Test {
        for (share, target) in [(None, 0.7), (Some("0.57"), 0.57)] {
            let tmp = tempfile::tempdir()?;
            let (paths, mut db) = startable(tmp.path())?;
            if let Some(share) = share {
                let policy =
                    apply::tests::folder("[hosts.mac]\nkind = 'mac'\n", apply::tests::ROUTES);
                fs::write(
                    policy.path().join("policy.toml"),
                    format!("[quality]\nverify_share_target = {share}\n"),
                )?;
                let plan = apply::plan(&db, policy.path())?;
                apply::apply(&mut db, policy.path(), &plan.hash, 2.0)?;
            }
            // A new hold gives the briefing something to tell.
            card(&mut db, "C00003", "held", 20.0)?;
            let python = PathBuf::from("/usr/bin/python3");
            let mut measure = roomy;
            let clock = StepClock(Cell::new(10.0));
            let mut resident = Resident::open(
                &paths,
                "R1",
                &python,
                Seats::default(),
                &mut measure,
                &clock,
            )?;
            resident.serve_humans(operator())?;
            resident.sync_lease_state(orch_contract::LeaseState::Held)?;
            clock.0.set(25.0);
            assert!(resident.sync_lease_state(orch_contract::LeaseState::Lost)?);
            let none: i64 = resident
                .conn
                .query_row("SELECT COUNT(*) FROM briefings", [], |r| r.get(0))?;
            assert_eq!(none, 0, "written when the screen is back");
            clock.0.set(30.0);
            assert!(resident.sync_lease_state(orch_contract::LeaseState::Held)?);
            let payload: String =
                resident
                    .conn
                    .query_row("SELECT payload_json FROM briefings", [], |r| r.get(0))?;
            let payload: serde_json::Value = serde_json::from_str(&payload)?;
            assert_eq!(payload["scope"], "away");
            assert_eq!(
                (&payload["period_from"], &payload["period_to"]),
                (&10.0.into(), &30.0.into())
            );
            assert_eq!(payload["verify_share"]["target"], target);
        }
        Ok(())
    }

    /// Closing the screen and opening it again soon tells nothing; after half an hour it is the
    /// short summary and after six hours the morning's, each from when the screen was last open.
    #[test]
    fn a_summary_covers_the_time_without_a_screen() -> Test {
        use orch_contract::LeaseState::{Held, Released};
        const HOUR: f64 = 3600.0;
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let python = PathBuf::from("/usr/bin/python3");
        let mut measure = roomy;
        let clock = StepClock(Cell::new(HOUR));
        let mut resident = Resident::open(
            &paths,
            "R1",
            &python,
            Seats::default(),
            &mut measure,
            &clock,
        )?;
        resident.serve_humans(operator())?;
        let written = |db: &Connection| -> Test<Vec<(String, f64, f64)>> {
            let mut stmt =
                db.prepare("SELECT scope, period_from, period_to FROM briefings ORDER BY rowid")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        };
        // Nobody has looked before: there is no time to sum up.
        assert!(!resident.sync_lease_state(Held)?);
        // The screen stays open for an hour, then is closed.
        clock.0.set(1.99 * HOUR);
        resident.sync_lease_state(Held)?;
        clock.0.set(2.0 * HOUR);
        resident.sync_lease_state(Released)?;

        // Something happens, but the person is back within minutes and sees it on the screen.
        card(&mut db, "C00003", "held", 2.1 * HOUR)?;
        clock.0.set(2.2 * HOUR);
        assert!(!resident.sync_lease_state(Held)?);
        resident.sync_lease_state(Released)?;
        assert_eq!(written(&db)?, []);

        card(&mut db, "C00004", "held", 2.5 * HOUR)?;
        clock.0.set(3.2 * HOUR);
        assert!(resident.sync_lease_state(Held)?);
        let away = ("away".to_owned(), 2.2 * HOUR, 3.2 * HOUR);
        assert_eq!(written(&db)?, std::slice::from_ref(&away));
        resident.sync_lease_state(Released)?;

        // Overnight nothing new happened; the goal is still to be done today.
        clock.0.set(10.0 * HOUR);
        assert!(resident.sync_lease_state(Held)?);
        let morning = ("morning".to_owned(), 3.2 * HOUR, 10.0 * HOUR);
        assert_eq!(written(&db)?, [away, morning]);
        let left: String = db.query_row(
            "SELECT json_extract(payload_json, '$.items[0].message.key') FROM briefings \
             WHERE scope = 'morning'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(left, "brief.item.goal_open");
        Ok(())
    }

    #[test]
    fn foreground_lease_loss_write_failure_blocks_dispatch_and_retries_once_without_repausing()
    -> Test {
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        orch_store::write(&mut db, |tx| {
            orch_store::v4::set_goal_phase(tx, "G1", "running", 90.0)
        })?;
        let python = PathBuf::from("/usr/bin/python3");
        let mut measure = roomy;
        let mut resident =
            Resident::open(&paths, "R1", &python, Seats::default(), &mut measure, &At)?;
        let opts = ServerOptions::new(Arc::new(|_| {
            crate::human::server::PeerContext::new(
                None,
                crate::peercheck::PeerVerdict {
                    level: crate::peercheck::PeerLevel::Operate,
                    reasons: Vec::new(),
                    agent: None,
                },
            )
        }));
        resident.serve_humans(opts)?;

        // Inject a transient SQLite failure when recording the durable `paused` flag.
        resident.conn.execute_batch(
            "CREATE TRIGGER fail_paused_kv BEFORE INSERT ON kv \
             WHEN NEW.key = 'paused' \
             BEGIN SELECT RAISE(ABORT, 'inject pause failure'); END;",
        )?;

        assert!(
            resident
                .sync_lease_state(orch_contract::LeaseState::Lost)
                .is_err()
        );
        assert!(resident.lease_loss_pause_pending);
        assert_ne!(
            resident.humans.as_ref().ok_or("humans")?.facts.lease,
            orch_contract::LeaseState::Lost
        );
        assert!(!crate::control::paused(&resident.conn)?);

        // Even while `kv(paused)` could not be written, dispatch stays blocked.
        let mut judge = Nothing::default();
        assert_eq!(resident.step(&mut judge)?, Step::Idle);
        assert!(resident.pool.started.is_empty());
        assert!(resident.lease_loss_pause_pending);

        // Once SQLite accepts writes again, retrying records `paused` once and settles `facts.lease`.
        resident
            .conn
            .execute_batch("DROP TRIGGER fail_paused_kv;")?;
        assert!(resident.sync_lease_state(orch_contract::LeaseState::Lost)?);
        assert!(!resident.lease_loss_pause_pending);
        assert_eq!(
            resident.humans.as_ref().ok_or("humans")?.facts.lease,
            orch_contract::LeaseState::Lost
        );
        assert!(crate::control::paused(&resident.conn)?);
        let pause_events: i64 = resident.conn.query_row(
            "SELECT COUNT(*) FROM events WHERE kind = 'paused'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(pause_events, 1);

        // After `recovery_resume`, subsequent `Lost -> Lost` ticks do not re-pause.
        orch_store::write(&mut resident.conn, |tx| {
            crate::control::recovery_resume(tx, &["G1".to_owned()], 105.0)
                .map(|_| ())
                .map_err(|_| orch_store::StoreError::Invalid("recovery_resume"))
        })?;
        assert!(!crate::control::paused(&resident.conn)?);
        assert!(!resident.sync_lease_state(orch_contract::LeaseState::Lost)?);
        assert!(!crate::control::paused(&resident.conn)?);
        let pause_events_after: i64 = resident.conn.query_row(
            "SELECT COUNT(*) FROM events WHERE kind = 'paused'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(pause_events_after, 1);
        Ok(())
    }

    /// A done and briefed goal G3 whose one card, C00003, merged `goal_feature.txt` into main.
    /// Returns canonical and that merge's commit.
    fn merged_goal(paths: &StatePaths, db: &mut Connection) -> Test<(Canonical, String)> {
        let git = runtime::registered(paths, db, "R1")?;
        let base_sha = git.rev_parse("refs/heads/main")?;
        commit_main(&git, "goal_feature.txt", "goal work\n")?;
        let goal_sha = git.rev_parse("refs/heads/main")?;
        orch_store::write(db, |tx| {
            tx.execute(
                "INSERT INTO goals (id, repo_id, prompt, state, phase, allowed_effects, \
                 created_at, updated_at) \
                 VALUES ('G3', 'R1', 'Undo target', 'done', 'briefing', '[]', 90.0, 96.0)",
                [],
            )?;
            tx.execute(
                "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
                 created_at, updated_at) \
                 VALUES ('C00003', 'G3', 'R1', 'L1', 'C00003', 'chore', \
                 json_object('slug', 'C00003', 'kind', 'chore', 'title', 'Done card', \
                 'instructions', 'Edit goal_feature.txt'), 'merged', 90.0, 95.0)",
                [],
            )?;
            tx.execute(
                "INSERT INTO merges (id, card_id, repo_id, candidate_sha, expected_old_sha, \
                 status, enqueued_at, updated_at, merged_at) \
                 VALUES ('M3', 'C00003', 'R1', ?1, ?2, 'merged', 92.0, 95.0, 95.0)",
                (&goal_sha, &base_sha),
            )?;
            Ok(())
        })?;
        Ok((git, goal_sha))
    }

    /// A goal G3 landed as branch `orch/G3` in the clone `src` of canonical, which a lock keeps
    /// from moving. Returns canonical, the goal's commit and the lock's path.
    fn landed_goal(
        paths: &StatePaths,
        db: &mut Connection,
        src: &Path,
    ) -> Test<(Canonical, String, PathBuf)> {
        let (git, goal_sha) = merged_goal(paths, db)?;

        let clone_out = std::process::Command::new("git")
            .args(["clone", "--quiet"])
            .arg(&git.path)
            .arg(src)
            .output()?;
        assert!(
            clone_out.status.success(),
            "git clone failed: {clone_out:?}"
        );
        let branch_out = std::process::Command::new("git")
            .current_dir(src)
            .args(["branch", "-f", "orch/G3", &goal_sha])
            .output()?;
        assert!(
            branch_out.status.success(),
            "git branch failed: {branch_out:?}"
        );

        let src_str = src.to_str().ok_or("non-UTF-8 source path")?;
        orch_store::write(db, |tx| {
            tx.execute(
                "UPDATE repos SET source_path = ?1 WHERE id = 'R1'",
                [src_str],
            )?;
            // Hold C00002 so the normal step's `Step::Progress` comes purely from undo recovery.
            tx.execute(
                "UPDATE cards SET state = 'held', updated_at = 95.0 WHERE id = 'C00002'",
                [],
            )?;
            tx.execute("UPDATE goals SET phase = 'landed' WHERE id = 'G3'", [])?;
            tx.execute(
                "INSERT INTO landings (goal_id, repo_id, target, branch, sha, state, \
                 created_at, updated_at) \
                 VALUES ('G3', 'R1', 'branch', 'orch/G3', ?1, 'landed', 96.0, 96.0)",
                [&goal_sha],
            )?;
            Ok(())
        })?;

        // With `refs/heads/orch/G3.lock` there, an undo commits the canonical revert (leaving 0
        // committing rows) and records `undo_goal_pending:G3` in `kv`.
        let lock_dir = src.join(".git/refs/heads/orch");
        std::fs::create_dir_all(&lock_dir)?;
        let lock_path = lock_dir.join("G3.lock");
        std::fs::write(&lock_path, "locked\n")?;
        Ok((git, goal_sha, lock_path))
    }

    /// The goal undo of [`landed_goal`], interrupted before the landing sync: canonical's revert
    /// committed, `undo_goal_pending:G3` recorded, and the clone's `orch/G3` still at the goal
    /// commit, as the lock blocked the sync. The undo checks the clone against `guard`.
    fn pending_branch_undo(
        paths: &StatePaths,
        db: &mut Connection,
        src: &Path,
        guard: &FolderGuard,
    ) -> Test<(Canonical, String, PathBuf)> {
        let (git, goal_sha, lock_path) = landed_goal(paths, db, src)?;
        let undo_res = crate::manager::undo::execute_undo_goal_with_check(
            db,
            &git.path,
            Some(src),
            guard,
            "G3",
            110.0,
            |_, _| Ok(true),
        )
        .map_err(|e| format!("{e:?}"))?;
        assert!(
            matches!(
                undo_res,
                crate::manager::undo::UndoGoalOutcome::LandingSyncFailed { .. }
            ),
            "expected LandingSyncFailed, got {undo_res:?}"
        );
        assert!(work::get_committing(db, Some("R1"))?.is_empty());
        assert_eq!(pending_count(db)?, 1);

        Ok((git, goal_sha, lock_path))
    }

    fn pending_count(c: &Connection) -> Test<i64> {
        Ok(c.query_row(
            "SELECT COUNT(*) FROM kv WHERE key = 'undo_goal_pending:G3'",
            [],
            |r| r.get(0),
        )?)
    }

    pub(in crate::manager) struct StepClock(pub(in crate::manager) std::cell::Cell<f64>);

    impl Clock for StepClock {
        fn now(&self) -> f64 {
            self.0.get()
        }
    }

    /// The resident of `paths`, opened at `clock`'s time.
    fn resident_at<'a>(
        paths: &StatePaths,
        clock: &'a StepClock,
        measure: &'a mut dyn FnMut() -> Option<MacPoint>,
    ) -> Test<Resident<'a, Seats>> {
        let python = PathBuf::from("/usr/bin/python3");
        Ok(Resident::open(
            paths,
            "R1",
            &python,
            Seats::default(),
            measure,
            clock,
        )?)
    }

    #[test]
    fn tick_retries_pending_goal_undo_landing_sync_when_no_committing_rows_exist() -> Test {
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        // Point `repos.source_path` at an isolated absolute clone (never relative), outside the
        // state root, where the source guard of landing and undo recovery refuses a source.
        let outside = tempfile::tempdir()?;
        let src = outside.path().canonicalize()?.join("source-repo");
        let (git, _, lock_path) =
            pending_branch_undo(&paths, &mut db, &src, &source_guard(&paths))?;

        // Open `Resident` while the lock is STILL held so `Resident::open` cannot sync it yet,
        // and sets the initial retry backoff interval.
        let clock = StepClock(std::cell::Cell::new(120.0));
        let mut measure = roomy;
        let mut resident = resident_at(&paths, &clock, &mut measure)?;
        assert!(work::get_committing(&resident.conn, Some("R1"))?.is_empty());
        assert_eq!(pending_count(&resident.conn)?, 1);
        assert_eq!(
            resident.undo_landing_retry_after,
            Some(120.0 + UNDO_LANDING_RETRY_INTERVAL)
        );

        // Advance G3 to `briefing` while landing sync is still blocked; repeated ticks (both
        // inside and past the retry interval) must NOT overwrite `briefing` back to `running`.
        orch_store::write(&mut resident.conn, |tx| {
            orch_store::v4::set_goal_phase(tx, "G3", "briefing", 121.0)
        })?;
        let goal_phase = |c: &Connection| {
            c.query_row::<String, _, _>("SELECT phase FROM goals WHERE id = 'G3'", [], |r| r.get(0))
        };
        let mut judge = Nothing::default();
        clock.0.set(122.0);
        assert_eq!(resident.step(&mut judge)?, Step::Idle);
        assert_eq!(goal_phase(&resident.conn)?, "briefing");

        clock.0.set(131.0);
        assert_eq!(resident.step(&mut judge)?, Step::Idle);
        assert_eq!(goal_phase(&resident.conn)?, "briefing");
        assert_eq!(
            resident.undo_landing_retry_after,
            Some(131.0 + UNDO_LANDING_RETRY_INTERVAL)
        );
        assert_eq!(pending_count(&resident.conn)?, 1);

        // Release the lock: inside the backoff interval `tick` stays throttled (no git spawn),
        // then once the interval elapses one ordinary `step` finishes the sync while preserving
        // G3's `briefing` phase.
        std::fs::remove_file(&lock_path)?;
        clock.0.set(135.0);
        assert_eq!(resident.step(&mut judge)?, Step::Idle);
        assert_eq!(pending_count(&resident.conn)?, 1);

        clock.0.set(131.0 + UNDO_LANDING_RETRY_INTERVAL);
        assert_eq!(resident.step(&mut judge)?, Step::Progress);
        assert_eq!(goal_phase(&resident.conn)?, "briefing");
        assert_eq!(resident.undo_landing_retry_after, None);
        assert_eq!(pending_count(&resident.conn)?, 0);
        let canonical_main = git.rev_parse("refs/heads/main")?;
        let src_branch_out = std::process::Command::new("git")
            .current_dir(&src)
            .args(["rev-parse", "refs/heads/orch/G3"])
            .output()?;
        assert!(src_branch_out.status.success());
        let src_branch_sha = String::from_utf8(src_branch_out.stdout)?.trim().to_owned();
        assert_eq!(src_branch_sha, canonical_main);
        let reverted_rows: i64 = resident.conn.query_row(
            "SELECT COUNT(*) FROM landings WHERE goal_id = 'G3' AND state = 'reverted'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(reverted_rows, 1);
        Ok(())
    }

    /// What a git run in `src` would leave there: every path under it, with its size and mtime.
    fn source_state(src: &Path) -> Vec<String> {
        crate::manager::landing::lures::listing(&[src.to_owned()])
    }

    #[test]
    fn recovery_runs_no_git_in_a_source_inside_the_state_root() -> Test {
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        // Recorded before the clone came to lie inside the state root, or by a manager that
        // never checked: recovery must still refuse it.
        let src = paths.root.join("source-repo");
        let (_, goal_sha, lock_path) =
            pending_branch_undo(&paths, &mut db, &src, &FolderGuard::default())?;
        std::fs::remove_file(&lock_path)?;
        let before = source_state(&src);

        let clock = StepClock(std::cell::Cell::new(120.0));
        let mut measure = roomy;
        let mut resident = resident_at(&paths, &clock, &mut measure)?;
        assert_eq!(pending_count(&resident.conn)?, 1);
        assert_eq!(
            resident.undo_landing_retry_after,
            Some(120.0 + UNDO_LANDING_RETRY_INTERVAL)
        );
        let mut judge = Nothing::default();
        clock.0.set(120.0 + UNDO_LANDING_RETRY_INTERVAL);
        assert_eq!(resident.step(&mut judge)?, Step::Idle);
        assert_eq!(pending_count(&resident.conn)?, 1);
        assert_eq!(
            resident.undo_landing_retry_after,
            Some(120.0 + 2.0 * UNDO_LANDING_RETRY_INTERVAL)
        );
        let landed: String = resident.conn.query_row(
            "SELECT state FROM landings WHERE goal_id = 'G3'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(landed, "landed");
        // No git wrote there: no ref, reflog, index or `FETCH_HEAD` changed.
        assert_eq!(source_state(&src), before);
        drop(resident);
        let branch = std::fs::read_to_string(src.join(".git/refs/heads/orch/G3"))?;
        assert_eq!(branch.trim(), goal_sha);
        Ok(())
    }

    #[test]
    fn tick_recovery_takes_the_guard_of_the_served_board() -> Test {
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        // Outside the state root, but inside a root only the served board forbids.
        let forbidden = tempfile::tempdir()?;
        let forbidden = forbidden.path().canonicalize()?;
        let src = forbidden.join("source-repo");
        let (_, goal_sha, lock_path) =
            pending_branch_undo(&paths, &mut db, &src, &source_guard(&paths))?;

        // The lock holds the sync off at open, whose guard allows the clone.
        let clock = StepClock(std::cell::Cell::new(120.0));
        let mut measure = roomy;
        let mut resident = resident_at(&paths, &clock, &mut measure)?;
        assert_eq!(pending_count(&resident.conn)?, 1);
        let opts = ServerOptions::new(Arc::new(|_| {
            crate::human::server::PeerContext::new(
                None,
                crate::peercheck::PeerVerdict {
                    level: crate::peercheck::PeerLevel::Operate,
                    reasons: Vec::new(),
                    agent: None,
                },
            )
        }));
        resident.serve_humans_with_board(opts, Board::new().with_forbidden_root(forbidden))?;
        std::fs::remove_file(&lock_path)?;
        let before = source_state(&src);

        let mut judge = Nothing::default();
        clock.0.set(120.0 + UNDO_LANDING_RETRY_INTERVAL);
        assert_eq!(resident.step(&mut judge)?, Step::Idle);
        assert_eq!(pending_count(&resident.conn)?, 1);
        assert_eq!(
            resident.undo_landing_retry_after,
            Some(120.0 + 2.0 * UNDO_LANDING_RETRY_INTERVAL)
        );
        assert_eq!(source_state(&src), before);
        drop(resident);
        let branch = std::fs::read_to_string(src.join(".git/refs/heads/orch/G3"))?;
        assert_eq!(branch.trim(), goal_sha);
        Ok(())
    }
}
