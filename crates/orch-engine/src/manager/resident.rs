//! One installation lock, one database writer, and owned claims for local
//! workers. Only the manager thread may apply a completion or advance main.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use orch_harness::event::EventBody;
use orch_store::write::kv_set;
use orch_store::{Connection, read, v4, work};

use super::applied::{self, Config};
use super::attempt::INFRA_LIMIT;
use super::awake::{KeepAwake, LOOK_S, cards_go_on};
use super::claim::{Claim, StopKind};
use super::end_mark::EndMark;
use super::engine::{CardCache, Engine, Error, Result};
use super::live::{Live, Output};
use super::logins::{LoginCheck, Logins};
use super::pace::Pace;
use super::packages::{self, Packages};
use super::pinned::follow::{self, After, Followed};
use super::places::{Admission as _, Places};
use super::planning::{self, Planner, Planning};
use super::ports::{Clock, Facts, LiveJudge, Pressure, Pump, WorkResult, WorkerFailure, aside};
use super::proofs::Proofs;
use super::runtime::{self, PhaseContext, ReviewMode, Turn};
use super::{backpressure, clis, holds, integrity, kept, oneway, peaks, rules, stall};
use crate::admission::{
    Mode, PRIOR_TEST_EXTRA, Point, Reservation, ShedCandidate, ShedState, pick_victim, prior_peak,
};
use crate::criteria::DoneCriterion;
use crate::estimate;
use crate::gitops::Canonical;
use crate::hold_actions::LOGIN_REASON;
use crate::human::handler::{Board, Desk, Ticket, unseen_design};
use crate::human::late::Doing;
use crate::human::server::{
    HumanServer, PeerCheck, Refusal, ServerOptions, Stopper, live_peer_check,
};
use crate::model::{Card, CardKind, CardState, HoldKind, kind_str};
use crate::peercheck::{HumanCheck, PeerLevel};
use crate::phase0::folder::FolderGuard;
use crate::phase0::gate;
use crate::router::Offering;
use crate::stacks::Tools;
use crate::state::{ManagerLock, StatePaths, epoch_now, write_heartbeat};
use crate::uxview::diagnosis::model_name;
use crate::uxview::peek::PeekStore;
use crate::uxview::{EngineFacts, Shared};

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
    /// Whether its provider refused a request for now.
    refused: bool,
    /// The version of the CLI it runs.
    cli: Option<String>,
}

// Only a collectable pre-dispatch baseline can be shared by waiting
// workers. Neither acceptance nor the merge recheck uses this shortcut.
#[derive(PartialEq)]
struct Baseline {
    tree: String,
    environment: String,
    full: DoneCriterion,
}

/// What the preflight's [`Resident::ready`] found, and whether it ran the repository's own
/// code to find it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Readiness {
    /// Ready without running the repository's code: there is no full test, or a usable
    /// baseline of this main tree and interpreter is already known.
    Known,
    /// The full test has to run on main first, once no worker runs.
    Waits,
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

/// What the Mac swaps without a worker, by hour of the day ([`Places::learned`]).
const SWAP_HOURS: &str = "place:mac:swap_hours";

/// Seconds between two tries to make git give up what a short disk needs.
const FREE_DISK_EVERY_S: f64 = 600.0;

/// How often the workers are looked after while something slow goes on beside them.
const BESIDE: Duration = Duration::from_millis(250);

/// Seconds between two looks at the kept values and the CLIs, and for something to tell the
/// person outside the screen.
const LOOK_EVERY: f64 = 5.0;

/// The values the person stored, by their dates, and the name the webhook address is kept under.
type Kept = (Vec<(String, f64)>, String);

/// How soon a kept value that could not be read, as behind a locked keychain, is read again.
const MASK_AGAIN: f64 = 60.0;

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

/// The refused requests kept while the database takes none.
const REFUSALS_KEPT: usize = 256;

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
    /// The lineage of the card whose review goes on beside the workers, and what that may take.
    review: Option<(String, i64)>,
    conn: Connection,
    git: Arc<Canonical>,
    paths: StatePaths,
    repo: String,
    python: PathBuf,
    tools: Tools,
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
    /// When git last gave up what it kept for finished cards ([`Self::free_disk`]).
    disk_freed: Option<f64>,
    binding_retry: BTreeMap<String, f64>,
    /// How many workers each account takes after its provider refused some for now (§17.6).
    pace: Pace,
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
    /// The undos that waited when recovery last looked, and why, as the event log has them.
    undo_waits: Vec<(String, super::undo::LandingBlockReason)>,
    /// What an earlier manager left in progress, while a changed repository keeps it from
    /// being settled.
    unrecovered: Option<Vec<Left>>,
    /// When a repository that stopped the queue is looked at again.
    look_at: Option<f64>,
    /// What undo recovery checks the person's source repository against before it runs git
    /// there, as landing does ([`source_guard`]): the human board's guard once
    /// [`Resident::serve_humans`] bound the socket.
    source_guard: FolderGuard,
    /// When `ux:last_seen_at` was last written ([`Self::note_viewer`]).
    seen_at: f64,
    /// The run mode the background jobs were last looked at in, whether the screen had gone,
    /// and when to look again.
    jobs_seen: Option<(orch_contract::RunMode, bool, f64)>,
    /// When to look next at the kept values and the CLIs ([`LOOK_EVERY`]).
    kept_at: f64,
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
    /// What keeps the Mac awake, and when to look next whether it has to.
    awake: Option<(Box<dyn KeepAwake>, f64)>,
    /// Screens 0 to 3, once [`Resident::with_planner`] connected a planner. Its thread is
    /// joined before the lock goes.
    planning: Planning,
    proofs: Proofs,
    logins: Logins,
    packages: Packages,
    live: Live,
    /// What goes on beside this thread, for the screens.
    underway: Shared,
    /// Which part of a step this thread is at, for the log: the board's once
    /// [`Resident::serve_humans`] bound the socket.
    doing: Arc<Doing>,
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
    underway: Shared,
    /// Requests the socket refused, from its threads, until the manager writes them down.
    refusals: mpsc::Receiver<Refusal>,
    /// Those of them the database has not taken yet, the newest [`REFUSALS_KEPT`].
    unwritten: Vec<Refusal>,
    /// The screens could not be brought up to date, and [`note_feed`] wrote it down.
    stale: bool,
    stopper: Stopper,
    thread: Option<std::thread::JoinHandle<std::io::Result<()>>>,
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
/// dispatch. `running` workers go on meanwhile.
struct Answering<'b> {
    desk: &'b Desk,
    facts: &'b EngineFacts,
    underway: &'b Shared,
    clock: &'b dyn Clock,
    running: i64,
    /// The lease the feed shows.
    lease: orch_contract::LeaseState,
}

impl<'b> Answering<'b> {
    /// The step's facts with `lease` in place of the one it started with, and what goes on now.
    fn facts_with(&self, lease: orch_contract::LeaseState) -> Cow<'b, EngineFacts> {
        let underway = self.underway.now();
        if lease == self.facts.lease && underway == self.facts.underway {
            return Cow::Borrowed(self.facts);
        }
        Cow::Owned(EngineFacts {
            lease,
            underway,
            ..self.facts.clone()
        })
    }

    /// Whether the screen of a foreground manager is lost, which the next step records.
    fn lost(&self, conn: &Connection) -> bool {
        self.lease == orch_contract::LeaseState::Lost
            && self.desk.board().live_run_mode(conn, self.facts)
                == orch_contract::RunMode::Foreground
    }
}

impl Pump for Answering<'_> {
    fn begin(&mut self, conn: &mut Connection) {
        let facts = self.facts_with(self.lease);
        // A feed that cannot be read now is brought up to date after the step.
        let _ = self.desk.board().publish(conn, &facts, self.clock.now());
    }

    fn serve(&mut self, conn: &mut Connection, wait: Duration) {
        use orch_contract::{LeaseState, RunMode};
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

/// Write down `failed`, why the screens could not be brought up to date: they go on showing
/// what they have, and cannot say so themselves. `stale` keeps it to one event until the feed
/// can be read again. Returns whether it failed.
fn note_feed(
    conn: &mut Connection,
    stale: &mut bool,
    failed: Option<&crate::uxview::SnapshotError>,
    now: f64,
) -> bool {
    let Some(why) = failed else {
        *stale = false;
        return false;
    };
    if !*stale {
        let payload = serde_json::json!({
            "ok": false,
            "note": "the screens could not be brought up to date",
            "error": why.to_string(),
        });
        let level = crate::events::Level::High;
        let noted = orch_store::write(conn, |tx| {
            super::engine::event(tx, "integrity", level, &[], payload, now)
        });
        *stale = noted.is_ok();
    }
    true
}

impl Humans {
    fn answering<'b>(
        &'b self,
        clock: &'b dyn Clock,
        running: usize,
        lease: orch_contract::LeaseState,
    ) -> Answering<'b> {
        Answering {
            desk: &self.desk,
            facts: &self.facts,
            underway: &self.underway,
            clock,
            running: running as i64,
            lease,
        }
    }
}

/// Goes on with the manager's step while a check, a judge or the baseline run works on a
/// helper thread: people are answered, and the workers are looked after as between two steps.
struct Beside<'r, 'a, P: Pool> {
    resident: &'r mut Resident<'a, P>,
    /// Whether more workers may start meanwhile.
    admit: bool,
    /// The lease the feed shows.
    lease: orch_contract::LeaseState,
    /// When the workers were last looked after.
    at: Option<Instant>,
    /// The memory rules refused the judge.
    refused: bool,
    /// The first error of looking after the workers. The step ends with it.
    failed: Option<Error>,
}

impl<P: Pool> Beside<'_, '_, P> {
    fn look_after(&mut self, conn: &mut Connection) {
        if self.at.is_some_and(|at| at.elapsed() < BESIDE) {
            return;
        }
        std::mem::swap(&mut self.resident.conn, conn);
        let done = self
            .resident
            .go_on(self.admit && self.failed.is_none(), self.lease);
        std::mem::swap(&mut self.resident.conn, conn);
        if let Err(error) = done {
            self.failed.get_or_insert(error);
        }
        self.at = Some(Instant::now());
    }
}

impl<P: Pool> Pump for Beside<'_, '_, P> {
    fn begin(&mut self, conn: &mut Connection) {
        let r = &*self.resident;
        if let Some(humans) = &r.humans {
            humans
                .answering(r.clock, r.running.len(), self.lease)
                .begin(conn);
        }
        self.look_after(conn);
    }

    fn serve(&mut self, conn: &mut Connection, wait: Duration) {
        let r = &*self.resident;
        if let Some(humans) = &r.humans {
            let mut answering = humans.answering(r.clock, r.running.len(), self.lease);
            answering.serve(conn, wait);
            self.lease = answering.lease;
        } else {
            std::thread::sleep(wait);
        }
        self.look_after(conn);
    }

    fn needs_main(&self) -> bool {
        self.resident.board().is_some_and(Board::undoing)
    }

    fn admit(
        &mut self,
        conn: &mut Connection,
        now: f64,
        card: &str,
        peak: i64,
    ) -> Result<(bool, bool)> {
        let r = &mut *self.resident;
        // Its own place is already set aside: only the workers count against it.
        let workers = r.reservations(&r.measured());
        let admitted = r.places.admit_review(conn, now, card, &workers, peak)?;
        self.refused = !admitted.0;
        Ok(admitted)
    }
}

/// What the turn of the cards in review came to.
enum Reviewed {
    /// A card went on: the next step starts from there.
    Progress,
    Idle,
    /// A card waits for memory that the workers hold.
    Waits,
}

/// What the review of a card may take from this turn on: its tests, and the judge that
/// follows them (§17.3).
fn review_peak(turn: &Turn, kind: CardKind, config: &Config) -> i64 {
    let judge = config
        .verifiers
        .iter()
        .map(|o| prior_peak(&o.harness, kind, Some(false), Some(false)))
        .max()
        .filter(|_| *turn != Turn::Queued);
    judge.unwrap_or(0).max(PRIOR_TEST_EXTRA)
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

/// A card and its attempt whose worktree an earlier manager left.
type Left = (read::CardRow, String);

/// Settle what an earlier manager left in progress.
fn recover_left(
    conn: &mut Connection,
    repo: &str,
    git: &Canonical,
    worktrees: &Path,
    clock: &dyn Clock,
    left: &[Left],
) -> Result<()> {
    let mut engine = Engine::for_phase(conn, repo, git, &[], None, clock);
    engine.worktrees = Some(worktrees);
    // No worker is left in these directories: keep them for inspection and sweep them
    // later, like a failed final snapshot's.
    for (card, id) in left {
        engine.record_kept_worktree(&super::codec::card_from_row(card)?, id)?;
    }
    engine.recover()?;
    Ok(())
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
    let _part = desk.board().doing().within("an action");
    let stopped = |conn: &Connection| crate::control::has_full_stop(conn).unwrap_or(false);
    let was_stopped = stopped(conn);
    // A stop pressed meanwhile leaves its file after this, or has its ticket waiting.
    let file = was_stopped.then(|| desk.board().stop_file());
    let shows_folders = ticket.shows_folders();
    ticket.answer(|req| {
        if !shows_folders && let Some(refused) = unseen_design(conn, req)? {
            return Ok(refused);
        }
        desk.board().answer(conn, facts, req, running, now)
    });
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
        measure: &'a mut dyn FnMut() -> Option<Point>,
        clock: &'a dyn Clock,
    ) -> Result<Self> {
        if !python.is_absolute() {
            return Err(Error::Invalid("an absolute Python executable is required"));
        }
        let (lock, mut conn) = runtime::lock_state(paths)?;
        let full_stop = record_stop(paths, &mut conn, clock.now())?;
        let git = Arc::new(runtime::canonical(paths, &conn, repo)?);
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
            let dirs = runtime::worker_dirs(paths, &attempt.id);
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
        let mut undo_waits = Vec::new();
        let source_guard = source_guard(paths);
        // A changed repository keeps no manager from its start (§24.2): the person sees why
        // the queue stands still, and what was left in progress is settled once they resume.
        let intact = integrity::intact(&mut conn, &git, repo, clock.now())?;
        if intact && orch_store::user_version(&conn)? >= 4 {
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
            let waits = recovered.blocked_landing_sync_goals;
            super::undo::tell_waits(&mut conn, repo, &mut undo_waits, waits, now)?;
        }
        orch_store::write(&mut conn, |tx| {
            super::worker_failure::retry_routes(tx, clock.now())
        })?;
        // A screen may be there before the first step, but nobody saw the time since then.
        crate::phase0::drive::stop_unseen_launches(&mut conn)?;
        if intact {
            recover_left(&mut conn, repo, &git, &worktrees, clock, &left)?;
        }
        let mut places = Places::new(measure, Mode::Max);
        places.learn_swap(read::kv_get(&conn, SWAP_HOURS)?.unwrap_or_default());
        let underway = Shared::default();
        Ok(Self {
            pool,
            running: BTreeMap::new(),
            review: None,
            conn,
            git,
            paths: paths.clone(),
            repo: repo.into(),
            python: python.into(),
            tools: Tools::from_env(),
            worktrees,
            clock,
            places,
            delays: runtime::Delays::default(),
            setup: super::setup::Setup::for_state(paths),
            cards: CardCache::default(),
            baseline: None,
            baseline_retry: None,
            disk_freed: None,
            binding_retry: BTreeMap::new(),
            pace: Pace::default(),
            ending: false,
            full_stop,
            lease_loss_pause_pending: false,
            unwatched_since: None,
            unwatched: false,
            undo_landing_retry_after,
            undo_waits,
            unrecovered: (!intact).then_some(left),
            look_at: (!intact).then_some(0.0),
            source_guard,
            seen_at: 0.0,
            jobs_seen: None,
            kept_at: 0.0,
            clis_at: 0.0,
            clis: None,
            masked: None,
            tell_at: 0.0,
            telling: None,
            humans: None,
            pgids: BTreeMap::new(),
            groups: Groups::default(),
            awake: None,
            planning: Planning::default(),
            proofs: Proofs::telling(underway.clone()),
            logins: Logins::default(),
            packages: Packages::default(),
            live: Live::default(),
            underway,
            doing: Arc::default(),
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

    /// Keep the computer awake with `awake` while something goes on without a person.
    #[must_use]
    pub fn with_awake(mut self, awake: Box<dyn KeepAwake>) -> Self {
        self.awake = Some((awake, f64::NEG_INFINITY));
        self
    }

    /// Before each step, so that one with a long check does not sleep in it.
    fn keep_awake(&mut self) -> Result<()> {
        let now = self.clock.now();
        let Some((awake, next)) = &mut self.awake else {
            return Ok(());
        };
        if now < *next {
            return Ok(());
        }
        *next = now + LOOK_S;
        let needed = !self.running.is_empty()
            || self.proofs.busy()
            || self.planning.goes_on(&self.conn, &self.repo)?
            || cards_go_on(&self.conn, &self.repo, now)?;
        awake.keep(needed, now);
        Ok(())
    }

    /// Watch the logins of the routes with `check` (§6.3).
    #[must_use]
    pub fn with_login_check(mut self, check: LoginCheck) -> Self {
        self.logins = Logins::new(check);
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

    fn serve(&mut self, mut opts: ServerOptions, board: Board) -> Result<()> {
        let (refused, refusals) = mpsc::channel();
        opts.on_refusal = Some(Box::new(move |refusal| {
            // The manager that would write it down is gone.
            let _ = refused.send(refusal.clone());
        }));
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
        let first = desk.board().publish(&self.conn, &facts, now);
        if note_feed(&mut self.conn, &mut false, first.as_ref().err(), now) {
            return Err(Error::Invalid("cannot read the human feed"));
        }
        let server = HumanServer::bind(&self.paths.human_socket(), Arc::new(handler), opts)
            .map_err(|_| Error::Invalid("cannot bind the human socket"))?;
        self.doing = Arc::clone(desk.board().doing());
        let stopper = server.stopper();
        let thread = std::thread::Builder::new()
            .name("orch-human".into())
            .spawn(move || server.serve())
            .map_err(|_| Error::Invalid("cannot start the human socket"))?;
        self.humans = Some(Humans {
            since: Instant::now(),
            desk,
            facts,
            underway: self.underway.clone(),
            refusals,
            unwritten: Vec::new(),
            stale: false,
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
        self.doing.enter("the wait between two steps");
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
    pub(super) fn with_tools(mut self, tools: Tools) -> Self {
        self.tools = tools;
        self
    }

    /// What the screens show, once [`Self::serve_humans`] bound the socket.
    #[cfg(test)]
    pub(super) fn shown(&self) -> Option<orch_contract::Snapshot> {
        self.board()?.shown()
    }

    #[cfg(test)]
    pub(super) fn planning_busy(&self) -> bool {
        self.planning.busy()
    }

    /// Collect the finished planning call and the answer to a person's question about a held
    /// card, ask the next one and, when `go_on`, take goals in screens 0 to 3 a step further.
    fn plan(&mut self, go_on: bool) -> Result<bool> {
        let facts = self.humans.as_ref().map(|h| &h.facts);
        let watched = facts.is_some_and(|f| f.lease == orch_contract::LeaseState::Held);
        let cx = planning::Context {
            git: &self.git,
            paths: &self.paths,
            repo: &self.repo,
            python: &self.python,
            tools: &self.tools,
            guard: &self.source_guard,
            clock: self.clock,
            watched,
            undoing: self.board().is_some_and(Board::undoing),
            facts,
        };
        let mut changed = self.planning.collect(&mut self.conn, &cx)?;
        if let Some(harness) = self.planning.no_login.take() {
            self.logins.doubt(&harness);
        }
        // Also while the queue is paused, as it is after a lost screen: the time runs on, and
        // the goal would start as soon as someone is back.
        if !watched {
            changed |= crate::phase0::drive::stop_unseen_launches(&mut self.conn)?;
        }
        changed |= self.planning.collect_cause(&mut self.conn, &cx)?;
        if !self.stopping() {
            changed |= self.planning.ask_cause(&mut self.conn, &cx)?;
        }
        if go_on {
            changed |= self.planning.advance(&mut self.conn, &cx)?;
        }
        self.underway.set_steps(self.planning.steps());
        let told = std::mem::take(&mut self.planning.told);
        if let Some(board) = self.board() {
            board.emit_events(told, self.clock.now());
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

    /// Take the package change in progress further and, when `go_on`, start the next (§25.5).
    fn install_packages(&mut self, go_on: bool) -> Result<bool> {
        let mut changed = self.packages.collect(&mut self.conn, self.clock)?;
        if go_on {
            let cx = packages::Context {
                git: &self.git,
                paths: &self.paths,
                repo: &self.repo,
                python: &self.python,
                clock: self.clock,
                undoing: self.board().is_some_and(Board::undoing),
            };
            changed |= self.packages.advance(&mut self.conn, &cx)?;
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

    /// Write down what the socket refused or limited (§2.1). The server gives the same refusal
    /// at most once a minute.
    fn note_refusals(&mut self) -> Result<()> {
        let Some(humans) = self.humans.as_mut() else {
            return Ok(());
        };
        humans.unwritten.extend(humans.refusals.try_iter());
        let over = humans.unwritten.len().saturating_sub(REFUSALS_KEPT);
        humans.unwritten.drain(..over);
        if humans.unwritten.is_empty() {
            return Ok(());
        }
        let now = self.clock.now();
        orch_store::write(&mut self.conn, |tx| {
            for refusal in &humans.unwritten {
                let mut about = serde_json::json!({
                    "about": "peer_refused",
                    "reason": refusal.reason,
                    "level": refusal.level.as_str(),
                });
                if let Some(op) = refusal.op {
                    about["op"] = op.into();
                }
                if let Some(name) = &refusal.name {
                    about["name"] = name.as_str().into();
                }
                let level = if refusal.level == PeerLevel::Deny {
                    crate::events::Level::Warn
                } else {
                    crate::events::Level::Info
                };
                super::engine::event(tx, "peer_refused", level, &[], about, now)?;
            }
            Ok(())
        })?;
        humans.unwritten.clear();
        Ok(())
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
    fn mask_kept(&mut self, now: f64) -> Result<()> {
        let Some(platform) = self.board().and_then(Board::platform).map(Arc::clone) else {
            return Ok(());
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
            return Ok(());
        }
        let new = known.is_none_or(|(read, _)| *read != kept);
        let (unread, _, failed) = self.beside(false, |conn, pump| {
            aside(Some(pump), conn, || platform.mask_kept(&kept.1))
        })?;
        if new {
            for why in &unread {
                eprintln!("not masked until it can be read: {why}");
            }
        }
        let again = if unread.is_empty() {
            f64::INFINITY
        } else {
            now + MASK_AGAIN
        };
        self.masked = Some((kept, again));
        failed.map_or(Ok(()), Err)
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
        let rows = board.rows();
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
        let _ = self.note_refusals();
        let Some(humans) = self.humans.as_mut() else {
            return;
        };
        // A person's own resume is no news about a restart.
        if !humans.facts.restarted_goals.is_empty() && held_back(&self.conn) {
            humans.facts.restarted_goals.clear();
        }
        let now = self.clock.now();
        // No event carries a changed row: the screens read everything anew, and drop the
        // confirmation a person may be reading. The row waits for the answer.
        if !humans.desk.board().confirming(now) {
            humans.facts.places = self.places.row(now).cloned().into_iter().collect();
        }
        humans.facts.underway = self.underway.now();
        // A feed that cannot be read now is brought up to date after the next step.
        let sent = humans.desk.board().publish(&self.conn, &humans.facts, now);
        note_feed(&mut self.conn, &mut humans.stale, sent.as_ref().err(), now);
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
            && !self.packages.busy()
            && !self.board().is_some_and(Board::checking)
            && (crate::control::paused(&self.conn)? || !self.goals_go_on()?);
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

    /// Whether a goal is active, or its cards are merged and the manager still has its proofs, a
    /// repair or its briefing to make. One whose failed proof waits for a person does not go on.
    fn goals_go_on(&self) -> Result<bool> {
        if has_active_goal(&self.conn)? {
            return Ok(true);
        }
        if orch_store::user_version(&self.conn)? < 4 {
            return Ok(false);
        }
        for goal in gate::unbriefed_goals(&self.conn, Some(&self.repo))? {
            if gate::goes_on(&self.conn, &goal)? || gate::unwritten(&self.conn, &goal)?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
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
        self.doing.enter("the start of a step");
        self.answer_waiting();
        if self.unwatched {
            let _ = self.end_unwatched();
        }
        // Unknown now is asked again a little later.
        let _ = self.keep_awake();
        let mut result = self.tick(judge);
        if result.as_ref().is_err_and(|e| !recoverable(e)) {
            self.ending = true;
        }
        self.doing.enter("the end of a step");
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
        self.doing.enter("the screens");
        self.publish();
        self.doing.enter("the notices");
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
        self.doing.enter("the end of an accepted action");
        let settled = self.settle_action();
        self.doing.enter("the workers");
        let (mut changed, collect_stopped) = self.look_after(now)?;
        changed |= settled;
        self.doing.enter("the upkeep of the cards");
        // A drift disable lasts as long as the CLI version it was seen with (§5). Before the
        // stopping path, so that a drift just collected is noted with that version.
        changed |= crate::hold_actions::follow_drift(&mut self.conn, &self.paths.root, now)?;
        changed |= super::cancel::end_left(&mut self.conn, &self.git, &self.repo, now)?;
        // A failed ref update stops the queue, which this process alone remembers.
        let undoing = self.board().is_some_and(Board::undoing);
        let stopped_queue = match self.delays.probe_after {
            Some(_) => Some("merge_queue_stopped"),
            None => undoing.then_some(stall::UNDO_CHECKS),
        };
        self.note_block(stall::merge_block_key(&self.repo), stopped_queue)?;
        let stopped = stopped? || collect_stopped;
        self.doing.enter("the background jobs");
        // Before the stopping path: a job that is kept alive would start this manager again.
        changed |= self.check_jobs(now)?;
        if self.stopping() {
            self.doing.enter("a stop");
            self.planning.cancel();
            self.proofs.cancel();
            self.packages.cancel();
            self.plan(false)?;
            self.prove(false)?;
            self.install_packages(false)?;
            let idle = !self.planning.busy()
                && !self.proofs.busy()
                && !self.packages.busy()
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
        self.doing.enter("the look at the repository");
        let mut repository_changed = crate::control::repository_changed(&self.conn)?;
        if !repository_changed && self.look_at.take().is_some() {
            // A person resumed. What a resume cannot accept, such as a `main` that is gone, stops
            // the queue again before anything uses the repository.
            repository_changed = !integrity::intact(&mut self.conn, &self.git, &self.repo, now)?;
        }
        if !repository_changed
            && orch_store::user_version(&self.conn)? >= 4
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
            super::undo::tell_waits(
                &mut self.conn,
                &self.repo,
                &mut self.undo_waits,
                recovered.blocked_landing_sync_goals.clone(),
                now,
            )?;
            if let Some(humans) = &self.humans {
                let board = humans.desk.board();
                board.undos_recovered(&mut self.conn, &self.repo, &recovered, now);
            }
            changed |= !recovered.finalized_merge_ids.is_empty()
                || !recovered.abandoned_merge_ids.is_empty()
                || !recovered.synced_landing_goals.is_empty()
                || !recovered.unlanded_goals.is_empty();
        }
        if let Ok(wrote) = self.sync_lease() {
            changed |= wrote;
        }
        self.doing.enter("the logins");
        changed |= self.logins.step(&mut self.conn, now)?;
        if now >= self.kept_at {
            self.doing.enter("the kept values and the CLIs");
            self.kept_at = now + LOOK_EVERY;
            changed |= super::tokens::sync(&mut self.conn, &self.paths, now)?;
            changed |= self.follow_clis()?;
            self.mask_kept(now)?;
        }
        let paused = crate::control::paused(&self.conn)? || self.lease_loss_pause_pending;
        if repository_changed || self.board().is_some_and(Board::undoing) {
            // It moves the repository's main at its end.
            self.planning.cancel_preparation();
        }
        self.doing.enter("the planning");
        changed |= self.plan(!paused)?;
        self.doing.enter("the proofs");
        changed |= self.prove(!paused)?;
        self.doing.enter("the packages");
        // The failure of a package change or of one card is reported after the others have had
        // their turn.
        let mut failed = None;
        match self.install_packages(!paused) {
            Err(error) if recoverable(&error) => failed = Some(error),
            done => changed |= done?,
        }
        self.doing.enter("the look at the repository");
        if repository_changed {
            // Checks, repairs and merges all use the repository: none goes on before a
            // person resumes. Workers that still run are measured and shed as ever.
            self.sample(now)?;
            // Looking again only keeps what the person is shown up to date.
            if self.look_at.is_none_or(|at| now >= at) {
                self.look_at = Some(now + integrity::LOOK_AGAIN_S);
                integrity::intact(&mut self.conn, &self.git, &self.repo, now)?;
            }
            return Ok(if changed { Step::Progress } else { Step::Idle });
        }
        if let Some(left) = &self.unrecovered {
            recover_left(
                &mut self.conn,
                &self.repo,
                &self.git,
                &self.worktrees,
                self.clock,
                left,
            )?;
            self.unrecovered = None;
            changed = true;
        }
        let mut engine = step_engine(
            &mut self.conn,
            &self.repo,
            &self.git,
            &self.worktrees,
            None,
            &self.cards,
            self.clock,
        );
        self.doing.enter("the merges under way");
        engine.refresh_routes()?;
        if !work::get_committing(engine.conn, Some(&self.repo))?.is_empty() {
            changed |= engine.recover_merges()?.0;
            if !work::get_committing(engine.conn, Some(&self.repo))?.is_empty() {
                return Ok(Step::Idle);
            }
        }
        self.doing.enter("the goals");
        changed |= engine.settle_goals(!paused, None)?;
        if !paused
            && orch_store::user_version(engine.conn)? >= 4
            && super::finish::waits_in_auto(engine.conn, &self.repo)?
        {
            // As before a landing that a person confirms (§7.1).
            if !integrity::intact(engine.conn, &self.git, &self.repo, now)? {
                return Ok(Step::Progress);
            }
            let events =
                super::finish::land_alone(engine.conn, &self.repo, &self.source_guard, now)?;
            changed |= !events.is_empty();
            if let Some(humans) = &self.humans {
                humans.desk.board().emit_events(events, now);
            }
        }
        self.doing.enter("the setup");
        // core.py runs the setup phase every tick. The engine is new each
        // tick, so its setup state lives here between ticks.
        engine.setup = std::mem::take(&mut self.setup);
        if std::mem::take(&mut self.delays.source_due) {
            engine.request_source_compare();
        }
        let setup = engine.setup_tick();
        self.setup = std::mem::take(&mut engine.setup);
        changed |= setup?;
        self.doing.enter("a merge");
        changed |= engine.promote(None)?;
        let cards = in_turn(engine.cards()?);
        self.delays.later.retain(|_, deadline| *deadline > now);
        self.places.keep_waiting(&cards);
        self.doing.enter("the memory measure");
        self.sample(now)?;
        // One review at a time goes on beside the workers, and more of them start meanwhile
        // ([`Beside`]).
        self.doing.enter("a review");
        let reviewed = self.resume(&cards, judge, paused, &mut failed)?;
        if matches!(reviewed, Reviewed::Progress) {
            return failed.map_or(Ok(Step::Progress), Err);
        }
        // A steady backlog must not keep a completed card from its review: what the workers
        // give back is for it first.
        if !matches!(reviewed, Reviewed::Waits)
            && !paused
            && !runtime::pending_stop(&self.paths)
            && self.places.gate.may_decide(now)
        {
            self.doing.enter("the start of workers");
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

    /// What every step does for the workers that run, and says that the manager is alive.
    /// Returns whether a completion was applied, and whether a stop was recorded with it.
    fn look_after(&mut self, now: f64) -> Result<(bool, bool)> {
        self.stop_scoped()?;
        self.hear(now);
        let collected = self.collect()?;
        self.record_groups()?;
        self.record_scopes()?;
        self.share_groups();
        for id in self.pool.initialized() {
            if self.running.contains_key(&id) {
                self.places.gate.record_stable(&id, now);
            }
        }
        self.beat(now)?;
        Ok(collected)
    }

    /// Say that the manager is alive.
    fn beat(&self, now: f64) -> Result<()> {
        write_heartbeat(&self.paths.heartbeat(), std::process::id(), now)
            .map_err(|_| Error::Invalid("cannot write manager heartbeat"))
    }

    /// The part of a step that does not wait for a check, a judge or the baseline run
    /// ([`Beside`]): the workers are looked after and, when `admit`, the next one starts.
    fn go_on(&mut self, admit: bool, lease: orch_contract::LeaseState) -> Result<()> {
        let _part = self.doing.within("the workers beside a check");
        if runtime::pending_stop(&self.paths) {
            // What runs beside the workers ends on this request too. The next step records it.
            self.mark_full_stop();
            // What ends can take longer than the watchdog's patience (§18.1).
            return self.beat(self.clock.now());
        }
        let now = self.clock.now();
        self.look_after(now)?;
        // Without a worker there is nothing to shed, and one starts only on a fresh measure.
        if admit || !self.running.is_empty() {
            self.sample(now)?;
        }
        let lost = self.lease_loss_pause_pending
            || self.humans.as_ref().is_some_and(|humans| {
                humans
                    .answering(self.clock, self.running.len(), lease)
                    .lost(&self.conn)
            });
        let mut failed = None;
        if admit
            && !lost
            && !crate::control::paused(&self.conn)?
            && self.places.gate.may_decide(now)
        {
            let cards = step_engine(
                &mut self.conn,
                &self.repo,
                &self.git,
                &self.worktrees,
                None,
                &self.cards,
                self.clock,
            )
            .cards()?;
            self.dispatch(&in_turn(cards), &mut failed)?;
            self.record_groups()?;
            self.share_groups();
        }
        if let Some(humans) = &self.humans {
            humans
                .answering(self.clock, self.running.len(), lease)
                .begin(&mut self.conn);
        }
        failed.map_or(Ok(()), Err)
    }

    /// Run `work`, which has something slow in it, with a pump that goes on with the rest of
    /// the manager's step meanwhile. Returns with its result whether the memory rules refused
    /// a judge, and what went wrong beside it.
    ///
    /// There is one connection, and it is the only writer: `work` holds it, and lends it back
    /// for each look at the workers. A stand-in without tables keeps its place here, so a use
    /// at any other time fails instead of writing beside `work`.
    fn beside<T>(
        &mut self,
        admit: bool,
        work: impl FnOnce(&mut Connection, &mut (dyn Pump + '_)) -> T,
    ) -> Result<(T, bool, Option<Error>)> {
        let stand_in = Connection::open_in_memory()
            .map_err(|_| Error::Invalid("cannot open a stand-in database"))?;
        let mut conn = std::mem::replace(&mut self.conn, stand_in);
        let lease = self
            .humans
            .as_ref()
            .map_or(orch_contract::LeaseState::NotUsed, |h| h.facts.lease);
        let mut pump = Beside {
            resident: self,
            admit,
            lease,
            at: None,
            refused: false,
            failed: None,
        };
        let done = work(&mut conn, &mut pump);
        let Beside {
            refused, failed, ..
        } = pump;
        self.conn = conn;
        Ok((done, refused, failed))
    }

    /// Pass on what the workers printed: their timeline, their activity and the limits they
    /// report. None of it is needed to go on, so a failure here never stops a step.
    fn hear(&mut self, now: f64) {
        let outputs = self.pool.heard();
        for (id, output) in &outputs {
            let Some(running) = self.running.get_mut(id) else {
                continue;
            };
            running.refused |= super::live::refused_for_now(output);
            if let Some(limit) = super::live::past_limit(output) {
                let (used, all) = (running.claim.work().offering, running.config.all.iter());
                let _ = super::worker_failure::note_credits(&mut self.conn, limit, used, all, now);
            }
        }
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
            for event in &output.events {
                if let EventBody::Init(init) = &event.body
                    && let Some(model) = init.model.as_deref().and_then(model_name)
                {
                    // Only shown: a database without the column goes without it.
                    let _ = orch_store::write(&mut self.conn, |tx| {
                        v4::set_attempt_reported_model(tx, &id, &model)
                    });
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

    /// What each worker takes now, as far as it was measured.
    fn measured(&self) -> BTreeMap<String, i64> {
        self.pool.measurements().into_iter().collect()
    }

    fn reservations(&self, measured: &BTreeMap<String, i64>) -> Vec<Reservation> {
        self.running
            .iter()
            .map(|(id, running)| Reservation {
                attempt_id: id.clone(),
                expected_peak: running.peak,
                current: measured.get(id).copied().unwrap_or(0).max(0),
                memory_max: None,
            })
            .collect()
    }

    // §17.5: at stage 3, shed one attempt every 20 s. It is stopped like a full stop,
    // but its card is ready again and the attempt does not count.
    fn sample(&mut self, now: f64) -> Result<()> {
        let measured = self.measured();
        for (id, bytes) in &measured {
            if let Some(running) = self.running.get_mut(id) {
                running.seen = running.seen.max(*bytes);
            }
        }
        let mut reservations = self.reservations(&measured);
        if let Some((_, peak)) = self.review {
            reservations.push(Reservation {
                attempt_id: "review".into(),
                expected_peak: peak,
                current: 0,
                memory_max: None,
            });
        }
        if self.planning.busy() || self.proofs.busy() {
            self.places.not_quiet();
        }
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
        if let Some(hours) = self.places.learned(now) {
            orch_store::write(&mut self.conn, |tx| kv_set(tx, SWAP_HOURS, &hours, now))?;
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
    /// a full stop ends them all, and the end of a goal those of its cards. Each is in the
    /// store once it was answered.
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
            if named || super::cancel::cancelled(&self.conn, &job.card.goal_id)? {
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
            let refused = match &done.result {
                WorkResult::Infra(WorkerFailure::AgyQuotaLeft) => true,
                WorkResult::Infra(WorkerFailure::Transient) => running.refused,
                _ => false,
            };
            if refused {
                let owner = &job.offering.limit_owner;
                let others = self.running_on(owner);
                self.pace.refused(owner, others, self.clock.now());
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
            if finished.is_ok() && ran_out {
                let (spec, model) = (&job.card.spec, &job.offering.model);
                estimate::record_attempt(&mut self.conn, &done.attempt_id, spec, model);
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

    /// How many workers run on the account `owner`.
    fn running_on(&self, owner: &str) -> usize {
        let owners = self.running.values().map(|r| r.claim.work().offering);
        owners.filter(|o| o.limit_owner == owner).count()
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
        // What the worker did reached the repository's directory, too, if it wrote there.
        let now = self.clock.now();
        integrity::intact(&mut self.conn, &self.git, &self.repo, now)?;
        clis::served(&mut self.conn, &running.claim.work().offering.id, now)?;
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

    /// Whether the policy and the repository are still those `card` was read with. A changed
    /// repository stops the queue.
    fn unchanged(&mut self, card: &Card, config: &Config) -> Result<bool> {
        let look = runtime::validate_environment(&self.conn, &self.git, card, config)?;
        if look.changes.is_empty() {
            return Ok(true);
        }
        let now = self.clock.now();
        integrity::stop(&mut self.conn, &self.repo, &look, now)?;
        Ok(false)
    }

    /// Take the first card in review that can go on a turn further: its check, its judge, its
    /// merge. Beside workers it needs room of its own; alone it goes on as it always did.
    fn resume(
        &mut self,
        cards: &[Card],
        judge: &mut dyn LiveJudge,
        paused: bool,
        failed: &mut Option<Error>,
    ) -> Result<Reviewed> {
        let mut waits = false;
        for card in cards {
            let Some(previous) = self.due(card, paused)? else {
                continue;
            };
            let attempt = read::list_attempts_for_card(&self.conn, &card.id)?
                .pop()
                .ok_or(Error::Invalid("missing saved worker attempt"))?;
            let config = applied::routes(&self.conn, kind_str(card.spec.kind))?;
            self.places.follow(&config);
            let peak = review_peak(&previous, card.spec.kind, &config);
            if !self.running.is_empty() && !self.review_fits(&card.id, peak)? {
                self.note_card_block(&card.id, Some("admission"))?;
                waits = true;
                continue;
            }
            if !self.unchanged(card, &config)? {
                return Ok(Reviewed::Progress);
            }
            let (paths, git, python, home) = (
                self.paths.clone(),
                Arc::clone(&self.git),
                self.python.clone(),
                self.source_guard.home.clone(),
            );
            let clock = self.clock;
            let mut delays = self.delays.lend();
            let underway = self.underway.clone();
            let admit = !self.review_waits(cards, &card.id, paused)?;
            self.review = Some((card.lineage_id.clone(), peak));
            let beside = self.beside(admit, |conn, pump| {
                runtime::advance(
                    PhaseContext {
                        paths: &paths,
                        conn,
                        canonical: &git,
                        clock,
                    },
                    card,
                    &attempt.id,
                    Some(&python),
                    Some(ReviewMode::Resident {
                        judge: &mut *judge,
                        home: home.as_deref(),
                        delays: &mut delays,
                        underway: &underway,
                        pump: Some(pump),
                    }),
                )
            });
            self.review = None;
            self.delays = delays;
            if let Some(harness) = self.delays.no_login.take() {
                self.logins.doubt(&harness);
            }
            let (advanced, refused, beside_failed) = beside?;
            let turn = self.isolate(card, advanced, failed)?;
            if let Some(error) = beside_failed {
                if !recoverable(&error) {
                    return Err(error);
                }
                failed.get_or_insert(error);
            }
            let Some(turn) = turn else {
                continue;
            };
            // A verdict that admission refused leaves the card judging.
            let refused = refused
                && read::get_card(&self.conn, &card.id)?.is_some_and(|r| r.state == "judging");
            self.note_card_block(&card.id, refused.then_some("admission"))?;
            self.clear_step_errors(card)?;
            // Applied from the socket during this turn: the next step goes on with the new
            // policy, without the wait an unchanged turn gets.
            if !runtime::policy_current(&self.conn, &config.snapshot) {
                return Ok(Reviewed::Progress);
            }
            if turn != previous && turn != Turn::Idle {
                return Ok(Reviewed::Progress);
            }
            // Temporary verifier failures and unfinished checks leave the original
            // result in place. Do not spin or starve independent work.
            let delay = if turn == Turn::Judging { 60.0 } else { 10.0 };
            self.delays
                .later
                .entry(card.id.clone())
                .or_insert(self.clock.now() + delay);
        }
        Ok(if waits {
            Reviewed::Waits
        } else {
            Reviewed::Idle
        })
    }

    /// Whether another card in review than `next` was refused for memory and still waits for it.
    /// No worker starts while `next` is checked or judged then: it would take the room first.
    fn review_waits(&self, cards: &[Card], next: &str, paused: bool) -> Result<bool> {
        for card in cards.iter().filter(|c| c.id != next) {
            if self.due(card, paused)?.is_some()
                && read::kv_get(&self.conn, &stall::card_block_key(&card.id))?
                    .is_some_and(|why| why == "admission")
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the memory rules let a review of `card` that may take `peak` go on beside the
    /// workers.
    fn review_fits(&mut self, card: &str, peak: i64) -> Result<bool> {
        let workers = self.reservations(&self.measured());
        let now = self.clock.now();
        let (allowed, low_disk) =
            self.places
                .admit_review(&mut self.conn, now, card, &workers, peak)?;
        if low_disk {
            step_engine(
                &mut self.conn,
                &self.repo,
                &self.git,
                &self.worktrees,
                None,
                &self.cards,
                self.clock,
            )
            .sweep_kept_worktrees(true)?;
            self.free_disk()?;
        }
        Ok(allowed)
    }

    /// The turn [`Self::resume`] gives this card now. None for a card that is not in review,
    /// waits out a delay, a backoff, the check of its merge queue, those of an undo or a
    /// person's word before its merge, is stopped, or is paused before its judge or merge.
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
        let asked =
            turn == Turn::Queued && oneway::asks(&self.conn, &card.goal_id, &card.id)?.is_some();
        Ok((!waits && !asked && self.eligible(card)?).then_some(turn))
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

    /// The disk is below its floor (§17.3): the snapshots of finished cards go, then the
    /// objects that nothing needs any more. Best effort, and tried again only after a while:
    /// it can take minutes and free nothing.
    fn free_disk(&mut self) -> Result<()> {
        let now = self.clock.now();
        if self
            .disk_freed
            .is_some_and(|last| now - last < FREE_DISK_EVERY_S)
        {
            return Ok(());
        }
        self.disk_freed = Some(now);
        let (finished, needed) = kept::snapshots(&self.conn, &self.repo)?;
        let git = Arc::clone(&self.git);
        let ((), _, failed) = self.beside(false, |conn, pump| {
            aside(Some(pump), conn, || {
                kept::drop_snapshots(&git, &finished, &needed);
            });
        })?;
        failed.map_or(Ok(()), Err)
    }

    fn ready(&mut self) -> Result<Readiness> {
        let (paths, python) = (self.paths.clone(), self.python.clone());
        let source = runtime::source(&self.conn, &self.repo)?;
        let mocks = crate::loopback::mocks(&self.conn, &self.repo)?;
        let (runner, _, failed) = self.beside(false, |conn, pump| {
            aside(Some(pump), conn, || {
                runtime::runner(&paths, &python, source, mocks)
            })
        })?;
        let runner = runner?;
        if let Some(error) = failed {
            return Err(error);
        }
        let Some(full) = runtime::full_test(&self.conn, &self.repo)? else {
            return Ok(Readiness::Known);
        };
        let input = Baseline {
            tree: self.git.tree_of(crate::mergeq::MAIN_REF)?,
            environment: runner.identity().to_owned(),
            full,
        };
        if self.baseline.as_ref() == Some(&input) {
            return Ok(Readiness::Known);
        }
        // A check may have measured this tree, as the recheck of the last merge does (DN-13).
        let key = super::applied::snapshot_of(&self.conn).map(|policy| {
            let place = super::readiness::Place::local(&runner, &policy);
            super::readiness::full_test_key(&place, &input.full)
        });
        if let Some(key) = &key
            && super::baseline::stored(&self.conn, &self.repo, &input.tree, key)?.is_some()
        {
            self.baseline = Some(input);
            return Ok(Readiness::Known);
        }
        // It takes as long as a check, and no place is set aside for it (§17.5): it runs
        // neither beside the workers nor beside a review.
        if !self.running.is_empty() || self.review.is_some() {
            return Ok(Readiness::Waits);
        }
        let git = Arc::clone(&self.git);
        self.underway.set_full_test(true);
        let ran = self.beside(false, |conn, pump| {
            aside(Some(pump), conn, || {
                let usable = runner
                    .run(&git, &input.tree, &input.full, true)
                    .ok()
                    .filter(|run| run.usable_baseline());
                // Asked at once, before the stop can be lifted again.
                let stopped = usable.is_none() && runner.interrupted();
                (usable, stopped)
            })
        });
        self.underway.set_full_test(false);
        let ((usable, stopped), _, failed) = ran?;
        if let Some(error) = failed {
            return Err(error);
        }
        if stopped {
            return Ok(Readiness::Stopped);
        }
        let Some(run) = usable else {
            return Ok(Readiness::Unusable);
        };
        if self.git.tree_of(crate::mergeq::MAIN_REF)? != input.tree {
            return Ok(Readiness::Unusable);
        }
        if let Some(key) = &key {
            let (repo, now) = (self.repo.clone(), self.clock.now());
            let runs = std::slice::from_ref(&run.report);
            orch_store::write(&mut self.conn, |tx| {
                super::baseline::save(tx, &repo, &input.tree, key, runs, now)
            })?;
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
        super::claim::release(&mut self.conn, cards, now)?;
        let mut checked = false;
        // A card that its judge sends back is ready before the counterexamples have run (§8.3).
        // The next worker of its lineage starts with what they show.
        let review = self.review.as_ref().map(|(lineage, _)| lineage.clone());
        for card in cards.iter().filter(|c| c.state == CardState::Ready) {
            if review.as_ref() == Some(&card.lineage_id)
                || self.delays.later.contains_key(&card.id)
                || !self.eligible(card)?
                || !rules::deps_ready(card, cards)
            {
                continue;
            }
            let mut config = applied::routes(&self.conn, kind_str(card.spec.kind))?;
            super::premise::add_reviewers(&self.conn, card, &mut config)?;
            // The policy's memory mode and number of workers reach the shed controller even
            // while this card waits: the next step's measurement uses them.
            self.places.follow(&config);
            if !config.mac_enabled {
                // Only the reason is wanted, not the checks of a card that may start.
                self.places.check(&mut self.conn, now, &card.id, 0, 0)?;
                continue;
            }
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
                    self.free_disk()?;
                }
                return Ok(false);
            }
            let workers = config.workers.clone();
            config
                .workers
                .retain(|o| !self.binding_retry.contains_key(&o.id));
            if config.workers.is_empty() {
                self.note_card_block(&card.id, Some("worker_unavailable"))?;
                continue;
            }
            // Something runs on an account that takes no more, so its end lets the card go on.
            if config.quota.aimd_enabled {
                config.workers.retain(|o| {
                    let running = self.running_on(&o.limit_owner);
                    !self.pace.full(&o.limit_owner, running, now)
                });
            }
            super::claim::choose_workers(&self.conn, card, &mut config, now)?;
            if config.workers.is_empty() {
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
                let unchanged = self.unchanged(card, &config);
                if !self.note_failed_check(unchanged)? {
                    return Ok(true);
                }
                let readiness = self.ready();
                let readiness = self.note_failed_check(readiness)?;
                if readiness == Readiness::Waits {
                    // The environment is sound now, whatever was noted before.
                    self.note_dispatch_block(None)?;
                    return Ok(false);
                }
                // Applied while the preflight or the baseline ran: nothing starts with the
                // policy read before, and the next step checks again with the new one.
                let current = runtime::policy_current(&self.conn, &config.snapshot);
                // A baseline that just ran was the repository's own code, which may have
                // changed the repository since the check above. Check it again whether or not
                // a card may start, so that the queue stops before more work runs on it. Under
                // a policy applied meanwhile the next step's preflight checks instead.
                if readiness != Readiness::Known && current && !self.unchanged(card, &config)? {
                    return Ok(true);
                }
                // Neither a reason nor a delay: the run is tried again once the stop is lifted.
                if readiness == Readiness::Stopped {
                    return Ok(false);
                }
                if readiness == Readiness::Unusable {
                    self.baseline_retry = Some(self.clock.now() + 30.0);
                    self.note_dispatch_block(Some(stall::BASELINE_UNUSABLE))?;
                    return Ok(false);
                }
                self.baseline_retry = None;
                self.note_dispatch_block(None)?;
                checked = true;
                if !current {
                    return Ok(false);
                }
                // The full test may have taken so long that every card would be refused for
                // the age of the step's measurement.
                let now = self.clock.now();
                if self.places.aged(now) {
                    self.sample(now)?;
                }
            }
            // Only a card that its claim would start by the last measurement pays for the
            // integrity check and a new one, which otherwise took most of a step whose Ready
            // cards wait on a busy lineage or for memory. The claim asks the same questions
            // again after them, so a card that starts is checked after the decision that it
            // may, and as close to its launch as before.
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
            let may_start = engine.may_claim(&self.git, &card.id);
            let Some(Some(admitted)) = self.isolate(card, may_start, failed)? else {
                continue;
            };
            if !admitted {
                self.note_card_block(&card.id, Some("admission"))?;
                if self.places.low_disk() {
                    self.free_disk()?;
                }
                continue;
            }
            let unchanged = self.unchanged(card, &config);
            if !self.note_failed_check(unchanged)? {
                return Ok(true);
            }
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
            self.places.clear_blocked();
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
                    WorkerFailure::LoginRequired => {
                        self.logins.doubt(&route.harness);
                        (LOGIN_REASON, 60.0)
                    }
                    WorkerFailure::Drift => ("worker binding unavailable", 60.0),
                    _ => ("temporary worker binding failure", 30.0),
                };
                // A missing local adapter must not keep winning the ladder
                // or permanently disable routes used by another installation.
                self.binding_retry.insert(route.id.clone(), now + delay);
                orch_store::write(&mut self.conn, |tx| {
                    if matches!(
                        failure,
                        WorkerFailure::LimitReached
                            | WorkerFailure::LimitUntil(_)
                            | WorkerFailure::ModelLimit(..)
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
                    if self.places.low_disk() {
                        self.free_disk()?;
                    }
                }
                continue;
            };
            self.note_card_block(&card.id, None)?;
            let claim = Arc::new(claim);
            let job = claim.work();
            let id = job.attempt_id.to_owned();
            let peak = peaks::expected(&self.conn, &job.offering.harness, card.spec.kind)?;
            // The end of the attempt asks which routes there are, not which could start it.
            config.workers = workers;
            let cli = crate::hold_actions::pinned_version(&self.paths.root, &job.offering.harness);
            let running = Running {
                claim,
                config,
                peak,
                seen: 0,
                pressure: Pressure::default(),
                refused: false,
                cli,
            };
            self.places.started(&id, self.clock.now());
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
                        let stage = crate::uxview::reviewing(&self.conn, &id)?;
                        self.live.start(&card.id, &id, stage, self.clock.now());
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

/// The cards in the order they get their turn: the first milestone first (§25.4) and cards
/// without one last, then by creation and id. They are read in insertion order, which often is
/// this one, so only a read out of this order is copied.
fn in_turn(cards: Arc<[Card]>) -> Arc<[Card]> {
    let stage = |c: &Card| match c.spec.milestone.as_deref() {
        Some("M1") => 1,
        Some("M2") => 2,
        Some("M3") => 3,
        _ => 4,
    };
    let order = |a: &Card, b: &Card| {
        stage(a)
            .cmp(&stage(b))
            .then(a.created_at.total_cmp(&b.created_at))
            .then(a.id.cmp(&b.id))
    };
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
    use std::cell::{Cell, RefCell};
    use std::convert::Infallible;
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    use orch_store::write::kv_set;

    use super::*;
    use crate::admission::MacPoint;
    use crate::gitops::{Git, GitOptions, Run};
    use crate::manager::engine::CARD_READS;
    use crate::manager::ports::{Judge, Review, Verdict};
    use crate::manager::previews::tests::{blueprint, shows};
    use crate::manager::runtime::ENVIRONMENT_CHECKS;
    use crate::manager::{apply, local};
    use crate::mergeq::MAIN_REF;
    use crate::phase0::blueprint::save_blueprint;
    use crate::phase0::proof::{CliProofRunRequest, none_ran, store_bundle};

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
    fn roomy() -> Option<Point> {
        Some(Point::Mac(roomy_mac()))
    }

    fn roomy_mac() -> MacPoint {
        MacPoint {
            ts: At.now(),
            h: 64 << 30,
            pressure: "normal".into(),
            disk_free: Some(120 << 30),
            ..MacPoint::default()
        }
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
    pub(in crate::manager) fn commit_main(git: &Canonical, path: &str, text: &str) -> Test {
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

    pub(in crate::manager) fn card(
        conn: &mut Connection,
        id: &str,
        state: &str,
        created_at: f64,
    ) -> Test {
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
    fn the_mac_stays_awake_only_while_something_goes_on_without_a_person() -> Test {
        #[derive(Clone, Default)]
        struct Seen(Rc<RefCell<Vec<bool>>>);
        impl KeepAwake for Seen {
            fn keep(&mut self, awake: bool, _: f64) {
                self.0.borrow_mut().push(awake);
            }
        }
        struct Later(Cell<f64>);
        impl Clock for Later {
            fn now(&self) -> f64 {
                self.0.set(self.0.get() + LOOK_S);
                self.0.get()
            }
        }
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let python = paths.root.join("python");
        let clock = Later(Cell::new(At.now()));
        let mut measure = || None;
        let seen = Seen::default();
        let mut resident = Resident::open(
            &paths,
            "R1",
            &python,
            Nothing::default(),
            &mut measure,
            &clock,
        )?
        .with_awake(Box::new(seen.clone()));
        let mut kept = |db: &mut Connection, change: &str| -> Test<Option<bool>> {
            orch_store::write(db, |tx| Ok(tx.execute_batch(change)?))?;
            seen.0.borrow_mut().clear();
            resident.keep_awake()?;
            Ok(seen.0.borrow().last().copied())
        };
        // A ready card starts by itself, and so does one that waits out a delay or a limit.
        assert_eq!(kept(&mut db, "")?, Some(true));
        let delay =
            "INSERT INTO card_retry (card_id, not_before, updated_at) VALUES ('C00002', 9e12, 1)";
        assert_eq!(kept(&mut db, delay)?, Some(true));
        // One that a person holds, stopped or paused does not.
        let held =
            "UPDATE cards SET state = 'held', hold_kind = 'card_problem' WHERE id = 'C00002'";
        assert_eq!(kept(&mut db, held)?, Some(false));
        let ready = "UPDATE cards SET state = 'ready', hold_kind = NULL WHERE id = 'C00002';
            INSERT INTO kv (key, value, updated_at)
                VALUES ('paused', '{\"since\":1,\"reason\":\"human\"}', 1)";
        assert_eq!(kept(&mut db, ready)?, Some(false));
        let resumed = "DELETE FROM kv WHERE key = 'paused'; DELETE FROM card_retry";
        assert_eq!(kept(&mut db, resumed)?, Some(true));
        // Nor does a card of a repository that this manager does not serve.
        let elsewhere = "INSERT INTO repos (id, source_path, canonical_path, default_branch,
                created_at) VALUES ('R2', 'src2', 'path2', 'main', 1);
            UPDATE cards SET repo_id = 'R2' WHERE id = 'C00002'";
        assert_eq!(kept(&mut db, elsewhere)?, Some(false));
        Ok(())
    }

    #[test]
    fn a_disk_below_its_floor_gives_up_what_git_keeps_for_finished_cards() -> Test {
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let git = runtime::registered(&paths, &db, "R1")?;
        // C00001 is merged; C00002 is ready and has work of an earlier attempt.
        let blob = |text: &str| -> Test<String> {
            let run = Run {
                input: Some(text.as_bytes()),
                ..Run::default()
            };
            let out = git.run(&["hash-object", "-w", "--stdin"], run)?;
            Ok(String::from_utf8(out.stdout)?.trim().to_owned())
        };
        let tree = |text: &str| -> Test<String> {
            let entry = format!("100644 blob {}\ta.txt\n", blob(text)?);
            let run = Run {
                input: Some(entry.as_bytes()),
                ..Run::default()
            };
            let out = git.run(&["mktree"], run)?;
            Ok(String::from_utf8(out.stdout)?.trim().to_owned())
        };
        let (old, open, start) = (tree("old")?, tree("open")?, tree("start")?);
        for (id, tree) in [("A00001", &old), ("A00002", &open)] {
            let commit = git.commit_for_tree(tree, None)?;
            git.set_ref(&format!("refs/orch/wip/{id}"), &commit)?;
        }
        orch_store::write(&mut db, |tx| {
            for (id, card) in [("A00001", "C00001"), ("A00002", "C00002")] {
                tx.execute(
                    "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id,
                        base_sha, start_tree, started_at, ended_at, outcome)
                     VALUES (?1, ?2, 'L1', 'worker', 'o', 'mac', 'b', ?3, 1, 2, 'failed')",
                    [id, card, start.as_str()],
                )?;
            }
            Ok(())
        })?;
        // Objects a minute old may belong to work that is not recorded yet.
        let objects = git.path.join("objects");
        for dir in fs::read_dir(&objects)?.flatten() {
            if dir.file_name().len() == 2 {
                for file in fs::read_dir(dir.path())?.flatten() {
                    let file = fs::File::options().read(true).open(file.path())?;
                    file.set_modified(std::time::SystemTime::now() - Duration::from_secs(7200))?;
                }
            }
        }
        let recent = tree("recent")?;
        let mut measure = || {
            Some(Point::Mac(MacPoint {
                disk_free: Some(1 << 30),
                ..roomy_mac()
            }))
        };
        let python = paths.root.join("python");
        let mut resident =
            Resident::open(&paths, "R1", &python, Nothing::default(), &mut measure, &At)?;
        resident.sample(At.now())?;
        assert!(resident.places.low_disk());
        resident.free_disk()?;
        let left = git.list_refs("refs/orch/wip")?;
        let left: Vec<_> = left.keys().map(String::as_str).collect();
        assert_eq!(left, ["refs/orch/wip/A00002"]);
        for (tree, there) in [
            (&old, false),
            (&open, true),
            (&start, true),
            (&recent, true),
        ] {
            assert_eq!(git.has_object(tree)?, there, "{tree}");
        }
        // Once in a while is enough.
        git.set_ref("refs/orch/wip/A00001", &git.rev_parse(MAIN_REF)?)?;
        resident.free_disk()?;
        assert_eq!(git.list_refs("refs/orch/wip")?.len(), 2);
        Ok(())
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
        assert!(Arc::ptr_eq(&second, &in_turn(Arc::clone(&second))));

        // Committed by another program, and created before the others.
        card(&mut orch_store::open(paths.db())?, "C00003", "merged", 0.5)?;
        assert_eq!(resident.step(&mut judge)?, Step::Idle);
        let third = shared(&resident);
        assert_eq!(ids(&third), ["C00001", "C00002", "C00003"]);
        assert_eq!(
            ids(&in_turn(Arc::clone(&third))),
            ["C00003", "C00001", "C00002"]
        );

        // The first milestone goes first, whenever its cards were made.
        let mut staged = third.to_vec();
        for (card, stage) in staged.iter_mut().zip(["M2", "M1", "M3"]) {
            card.spec.milestone = Some(stage.to_owned());
        }
        staged.push(third[2].clone());
        staged[3].id = "C00004".to_owned();
        let order = in_turn(staged.into());
        assert_eq!(ids(&order), ["C00002", "C00001", "C00003", "C00004"]);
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

    #[test]
    fn cards_that_wait_for_memory_are_not_checked_either() -> Test {
        let Some(python) = local::test_python::python() else {
            return Ok(());
        };
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        for id in ["C00003", "C00004"] {
            card(&mut db, id, "ready", 3.0)?;
        }
        let mut measure = || {
            Some(Point::Mac(MacPoint {
                h: 0,
                ..roomy_mac()
            }))
        };
        let mut resident =
            Resident::open(&paths, "R1", &python, Seats::default(), &mut measure, &At)?;
        let mut judge = Nothing::default();
        for _ in 0..2 {
            checks();
            resident.pool.sampled.set(0);
            assert_eq!(resident.step(&mut judge)?, Step::Idle);
            // The preflight's check and the step's measurement, and none for a card.
            assert_eq!((checks(), resident.pool.sampled.get()), (1, 1));
        }
        assert_eq!(resident.pool.binds, 0);
        for id in ["C00002", "C00003", "C00004"] {
            let why = read::kv_get(&db, &stall::card_block_key(id))?;
            assert_eq!(why, Some(serde_json::json!("admission")), "{id}");
        }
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
        assert_eq!(resident.step(&mut judge)?, Step::Progress);
        assert!(crate::control::repository_changed(&db)?);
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

    /// The step goes on to the cards, where the look at the repository raises its row.
    #[test]
    fn a_package_change_that_git_fails_does_not_keep_the_cards_from_their_turn() -> Test {
        let Some(python) = local::test_python::python() else {
            return Ok(());
        };
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        card(&mut db, "C00003", "running", 3.0)?;
        let asks = read::get_card(&db, "C00003")?.ok_or("card")?;
        let asks = crate::manager::codec::card_from_row(&asks)?;
        let asked = crate::manager::worker_status::MissingDependency {
            ecosystem: orch_contract::Ecosystem::Pypi,
            name: "pandas".to_owned(),
            version_spec: None,
            change: orch_contract::PackageChange::Add,
            reason: "read_csv".to_owned(),
        };
        orch_store::write(&mut db, |tx| {
            tx.execute_batch(
                "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id,
                         base_sha, start_tree, started_at, ended_at, outcome)
                     VALUES ('A00001', 'C00003', 'L1', 'R1', 'o', 'local', 'b', 's', 1, 2,
                         'blocked');",
            )?;
            packages::request(tx, &asks, "A00001", &asked, 2.0)
        })?;
        let mut measure = roomy;
        let mut resident =
            Resident::open(&paths, "R1", &python, Seats::default(), &mut measure, &At)?;
        packages::decide(&mut db, "D1", true, 2.0)?;
        let canonical = paths.root.join("repos/R1.git");
        fs::rename(canonical.join("objects"), canonical.join("away"))?;
        let step = resident.step(&mut Nothing::default());
        assert!(matches!(step, Err(Error::Git(_))), "{step:?}");
        assert!(crate::control::repository_changed(&db)?);
        assert!(resident.pool.started.is_empty() && !resident.stopping());
        Ok(())
    }

    /// Such a stop can last for hours, and what already runs goes on meanwhile.
    #[test]
    fn a_worker_is_still_shed_while_a_changed_repository_stops_the_queue() -> Test {
        let Some(python) = local::test_python::python() else {
            return Ok(());
        };
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let clock = StepClock(Cell::new(2.0));
        let pressure = Cell::new("normal");
        let mut measure = || {
            Some(Point::Mac(MacPoint {
                ts: clock.now(),
                pressure: pressure.get().into(),
                ..roomy_mac()
            }))
        };
        let mut resident = Resident::open(
            &paths,
            "R1",
            &python,
            Seats::default(),
            &mut measure,
            &clock,
        )?;
        let mut judge = Nothing::default();
        resident.step(&mut judge)?;
        assert_eq!(resident.pool.started, ["C00002"]);
        changed_repository(&mut db, 3.0)?;
        pressure.set("critical");
        clock.0.set(10.0);
        resident.step(&mut judge)?;
        assert!(crate::control::repository_changed(&db)?);
        let shed: i64 =
            db.query_row("SELECT count(*) FROM events WHERE kind = 'shed'", [], |r| {
                r.get(0)
            })?;
        assert_eq!(shed, 1);
        Ok(())
    }

    fn changed_repository(db: &mut Connection, now: f64) -> Test {
        orch_store::write(db, |tx| {
            let changes = ["hooks: added post-checkout".to_owned()];
            crate::control::stop_for_repository(tx, "R1", &changes, None, now)
                .map_err(|_| orch_store::StoreError::Invalid("pause"))
        })?;
        Ok(())
    }

    #[test]
    fn a_main_tree_that_was_measured_once_is_not_measured_again() -> Test {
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
        let runs = tmp.path().join("runs");
        let git = runtime::registered(&paths, &db, "R1")?;
        let test = format!(
            "def test_ok():\n    open({:?}, 'a').write('x')\n",
            runs.to_str().ok_or("non-UTF-8 path")?
        );
        commit_main(&git, "test_ok.py", &test)?;
        for _ in 0..2 {
            // A new manager reads what the one before it stored.
            let mut measure = roomy;
            let mut resident =
                Resident::open(&paths, "R1", &python, Seats::default(), &mut measure, &At)?;
            assert_eq!(resident.step(&mut Nothing::default())?, Step::Idle);
            assert!(resident.baseline.is_some());
            assert_eq!(fs::read_to_string(&runs)?, "x");
        }
        Ok(())
    }

    #[test]
    fn a_baseline_run_that_changes_the_repository_stops_the_queue_even_when_no_card_may_start()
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
        // A failed check stops the dispatch, so this step comes before that one.
        assert_eq!(checks(), 1);
        // Main moves to a full test that adds a hook, which the next preflight runs.
        let (test, hook) = hooking_test(&paths, true)?;
        commit_main(&git, "test_hook.py", &test)?;
        assert_eq!(resident.step(&mut judge)?, Step::Progress);
        assert!(crate::control::repository_changed(&db)?);
        assert!(hook.is_file());
        assert_eq!(checks(), 2);
        // The manager stays up, and a step later still checks nothing against the changed
        // repository: a person decides.
        assert!(!resident.stopping());
        assert_eq!(resident.step(&mut judge)?, Step::Idle);
        assert_eq!(checks(), 0);
        assert_eq!(resident.pool.binds, 0);
        assert!(read::list_attempts_for_card(&db, "C00002")?.is_empty());
        Ok(())
    }

    #[test]
    fn the_full_test_of_a_new_main_waits_for_the_running_workers() -> Test {
        let Some(python) = local::test_python::python() else {
            return Ok(());
        };
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let mut measure = roomy;
        let mut resident =
            Resident::open(&paths, "R1", &python, Seats::default(), &mut measure, &At)?;
        let mut judge = Nothing::default();
        assert_eq!(resident.step(&mut judge)?, Step::Progress);
        assert_eq!(resident.pool.started, ["C00002"]);
        // The next card need not wait for that worker to settle.
        resident.places.gate = Default::default();
        // The full test would leave a hook behind.
        let (test, hook) = hooking_test(&paths, true)?;
        let git = runtime::registered(&paths, &db, "R1")?;
        commit_main(&git, "test_hook.py", &test)?;
        with_full_test(&mut db)?;
        card(&mut db, "C00003", "ready", 3.0)?;
        // An earlier step noted a cause that is gone.
        resident.note_dispatch_block(Some("environment_check_failed"))?;
        checks();
        for _ in 0..2 {
            assert_eq!(resident.step(&mut judge)?, Step::Idle);
            // The preflight got as far as the full test.
            assert_eq!(checks(), 1);
            let noted = read::kv_get(&db, &stall::dispatch_block_key("R1"))?;
            assert!(noted.is_none_or(|why| why.is_null()));
        }
        assert!(!hook.exists());
        assert_eq!(resident.active(), 1);
        Ok(())
    }

    #[test]
    fn a_card_starts_in_the_step_whose_full_test_outlasts_the_measurement() -> Test {
        /// A minute later once the full test left its mark.
        struct After(PathBuf);
        impl Clock for After {
            fn now(&self) -> f64 {
                if self.0.exists() { 62.0 } else { 2.0 }
            }
        }
        let Some(python) = local::test_python::python() else {
            return Ok(());
        };
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let mark = paths.root.join("ran");
        let test = format!(
            "import pathlib\n\ndef test_mark():\n    pathlib.Path({:?}).touch()\n",
            mark.to_str().ok_or("non-UTF-8 path")?
        );
        let git = runtime::registered(&paths, &db, "R1")?;
        commit_main(&git, "test_mark.py", &test)?;
        with_full_test(&mut db)?;
        let clock = After(mark);
        // Measured when it is asked for.
        let mut measure = || {
            Some(Point::Mac(MacPoint {
                ts: f64::INFINITY,
                ..roomy_mac()
            }))
        };
        let mut resident = Resident::open(
            &paths,
            "R1",
            &python,
            Seats::default(),
            &mut measure,
            &clock,
        )?;
        assert_eq!(resident.step(&mut Nothing::default())?, Step::Progress);
        assert!(clock.0.exists());
        assert_eq!(resident.pool.started, ["C00002"]);
        let refused = "SELECT count(*) FROM events WHERE kind = 'admission_blocked'";
        assert_eq!(db.query_row(refused, [], |r| r.get::<_, i64>(0))?, 0);
        Ok(())
    }

    #[test]
    fn an_unusable_baseline_run_that_changes_the_repository_stops_the_queue_too() -> Test {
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
        assert_eq!(resident.step(&mut judge)?, Step::Progress);
        assert!(crate::control::repository_changed(&db)?);
        assert!(hook.is_file());
        assert_eq!(checks(), 2);
        assert_eq!(resident.pool.binds, 0);
        Ok(())
    }

    /// A resume accepts no `main` that is gone. Nothing uses the repository then: whether an
    /// interrupted merge is on `main` can only be told once that is back.
    #[test]
    fn a_resume_while_main_is_gone_stops_again_before_a_merge_is_settled() -> Test {
        for stepped in [false, true] {
            let tmp = tempfile::tempdir()?;
            let (paths, mut db) = startable(tmp.path())?;
            let git = runtime::registered(&paths, &db, "R1")?;
            let old = git.rev_parse(MAIN_REF)?;
            commit_main(&git, "a.txt", "merged\n")?;
            let new = git.rev_parse(MAIN_REF)?;
            orch_store::write(&mut db, |tx| {
                crate::phase0::seed::remember_main(tx, "R1", &[Some(old.clone())], 1.0)?;
                tx.execute(
                    "INSERT INTO merges (id, card_id, repo_id, candidate_sha, expected_old_sha,
                             status, enqueued_at, updated_at)
                         VALUES ('M1', 'C00002', 'R1', ?1, ?2, 'committing', 1, 1)",
                    (&new, &old),
                )?;
                tx.execute("UPDATE cards SET state = 'merging' WHERE id = 'C00002'", [])?;
                Ok(())
            })?;
            let status = |db: &Connection| -> Test<String> {
                Ok(db.query_row("SELECT status FROM merges", [], |r| r.get(0))?)
            };
            let resume = |db: &mut Connection| {
                orch_store::write(db, |tx| {
                    crate::control::resume(tx, "repo", Some("R1"), 2.0).expect("resume");
                    Ok(())
                })
            };
            git.delete_ref(MAIN_REF, Some(&new))?;

            let python = PathBuf::from("/usr/bin/python3");
            let mut measure = roomy;
            let mut resident =
                Resident::open(&paths, "R1", &python, Seats::default(), &mut measure, &At)?;
            let mut judge = Nothing::default();
            if stepped {
                resident.step(&mut judge)?;
            }
            for _ in 0..2 {
                assert!(crate::control::repository_changed(&db)?);
                resume(&mut db)?;
                let step = resident.step(&mut judge);
                assert_eq!(status(&db)?, "committing", "stepped: {stepped}");
                step?;
            }
            assert!(crate::control::repository_changed(&db)?);

            git.set_ref(MAIN_REF, &new)?;
            resume(&mut db)?;
            resident.step(&mut judge)?;
            assert!(!crate::control::repository_changed(&db)?);
            assert_eq!(status(&db)?, "merged");
        }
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

    /// M1 (merged) and M2, its revert (`committing`), both on canonical main already.
    fn left_undo(paths: &StatePaths, db: &mut Connection) -> Test {
        let git = runtime::registered(paths, db, "R1")?;
        let base_sha = git.rev_parse("refs/heads/main")?;
        commit_main(&git, "undo_target.txt", "before revert\n")?;
        let c1_sha = git.rev_parse("refs/heads/main")?;
        commit_main(&git, "undo_target.txt", "")?;
        let revert_sha = git.rev_parse("refs/heads/main")?;

        orch_store::write(db, |tx| {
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
        Ok(())
    }

    #[test]
    fn open_recovers_pending_undo_revert_before_ordinary_merge_recovery() -> Test {
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        left_undo(&paths, &mut db)?;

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

    /// Nobody knows then whether main has it, and as a merge of its card it would count as one.
    #[test]
    fn an_undo_git_did_not_answer_for_stays_open_and_is_no_merge_of_its_card() -> Test {
        use crate::phase0::git::testing::leave_unanswered;
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        left_undo(&paths, &mut db)?;
        // No worker of another card starts; an undo is settled all the same.
        orch_store::write(&mut db, |tx| {
            kv_set(tx, "paused", &serde_json::json!({"since": 95.0}), 95.0)
        })?;
        let state = |db: &Connection| -> Test<(String, String)> {
            let sql = "SELECT m.status, c.state FROM merges m JOIN cards c ON c.id = m.card_id \
                       WHERE m.id = 'M2'";
            Ok(db.query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?)))?)
        };
        let open = ("committing".to_owned(), "merged".to_owned());

        let mut measure = roomy;
        leave_unanswered(Some("merge-base --is-ancestor"));
        let resident = Resident::open(
            &paths,
            "R1",
            Path::new("/usr/bin/python3"),
            Seats::default(),
            &mut measure,
            &At,
        );
        let at_start = state(&db)?;
        let mut resident = resident?;
        let mut judge = Nothing::default();
        let waited = resident.step(&mut judge);
        leave_unanswered(None);
        assert_eq!(at_start, open);
        assert_eq!(waited?, Step::Idle);
        assert_eq!(state(&db)?, open);

        resident.step(&mut judge)?;
        assert_eq!(state(&db)?, ("merged".to_owned(), "held".to_owned()));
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
        // Once the person resumes, the restart is old news. The screens also get the Mac as
        // it was measured.
        resident.places.sample(100.0, &[]);
        resident.publish();
        let facts = &resident.humans.as_ref().ok_or("no screens")?.facts;
        assert!(facts.restarted_goals.is_empty());
        let snap = crate::uxview::snapshot(&db, facts, 100.0, &mut Default::default())?;
        let free: Vec<_> = snap.places.iter().map(|p| p.free_gib).collect();
        assert_eq!(free, [Some(64.0)]);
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

        // Its last proofs run after its last merge. One that failed waits for a person, and the
        // repair they ask for is the manager's again, as is a briefing it could not write.
        orch_store::write(&mut db, |tx| {
            tx.execute_batch(
                "UPDATE goals SET phase = 'running';
                 UPDATE cards SET state = 'merged', milestone = 'M1';
                 INSERT INTO phase0_sessions (goal_id, folder_json, updated_at)
                     VALUES ('G1', '{}', 1);
                 INSERT INTO merges (id, repo_id, card_id, status, enqueued_at, updated_at,
                         merged_at)
                     SELECT 'M' || id, repo_id, id, 'merged', 91, 91, 91 FROM cards;",
            )?;
            Ok(())
        })?;
        let steps = vec![shows()];
        save_blueprint(&mut db, &blueprint(steps.clone())?).map_err(|e| format!("{e:?}"))?;
        assert!(!ends(&mut resident, Released)?);
        let failed = none_ran(&CliProofRunRequest {
            bundle_id: "G1-M1-1",
            goal_id: "G1",
            card_id: None,
            milestone: orch_contract::Milestone::M1,
            sha: "abc",
            playbook: orch_contract::PlaybookKind::Feature,
            state_root: &paths.root,
            work_dir: &paths.root,
            steps: &steps,
            setup: &[],
            mocks: &[],
            scores: &[],
            now: 92.0,
        });
        store_bundle(&mut db, &failed)?;
        assert!(ends(&mut resident, Released)?);
        orch_store::write(&mut db, |tx| gate::request_fix(tx, &failed, 93.0))?;
        assert!(!ends(&mut resident, Released)?);
        orch_store::write(&mut db, |tx| {
            crate::phase0::drive::clear(tx, "G1")?;
            gate::note_unwritten(tx, "G1", 1, 93.0)
        })?;
        assert!(!ends(&mut resident, Released)?);
        orch_store::write(&mut db, |tx| {
            orch_store::v4::set_goal_phase(tx, "G1", "briefing", 94.0)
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
        let mut answering = humans.answering(&clock, 0, humans.facts.lease);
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

    /// In review mode no plan starts unseen (DESIGN.md §24.3): its countdown stops with the
    /// screen, although the queue is paused then, and before a new manager's first step.
    #[test]
    fn the_countdown_of_a_launch_stops_when_its_screen_is_gone() -> Test {
        use orch_contract::LeaseState::{Held, Lost};
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let count_down = |db: &mut Connection, mode: &str| -> Test {
            Ok(orch_store::write(db, |tx| {
                orch_store::v4::set_goal_phase(tx, "G1", "launching", 90.0)?;
                tx.execute("UPDATE goals SET approval_mode = ?1", [mode])?;
                let row = orch_store::v4::Phase0SessionRow {
                    goal_id: "G1".into(),
                    questions: Vec::new(),
                    attachments: Vec::new(),
                    folder: serde_json::json!({"path_display": "~/notes", "kind": "empty"}),
                    prepare: None,
                    plan: None,
                    pins: BTreeMap::new(),
                    failure: None,
                    countdown_purpose: Some("launch".into()),
                    countdown_deadline: Some(120.0),
                    updated_at: 90.0,
                };
                orch_store::v4::upsert_phase0_session(tx, &row)
            })?)
        };
        let deadline = |db: &Connection| -> Test<Option<f64>> {
            let row = orch_store::v4::get_phase0_session(db, "G1")?.ok_or("no session")?;
            assert_eq!(row.countdown_purpose.as_deref(), Some("launch"));
            Ok(row.countdown_deadline)
        };
        count_down(&mut db, "review_important")?;
        let clock = StepClock(Cell::new(100.0));
        let mut measure = roomy;
        let mut resident = Resident::open(
            &paths,
            "R1",
            Path::new("/usr/bin/python3"),
            Seats::default(),
            &mut measure,
            &clock,
        )?;
        assert_eq!(deadline(&db)?, None, "nobody saw it before this manager");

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
        for (mode, left) in [("review_important", None), ("auto", Some(120.0))] {
            resident.sync_lease_state(Held)?;
            count_down(&mut db, mode)?;
            resident.plan(false)?;
            assert_eq!(deadline(&db)?, Some(120.0), "{mode}: a screen shows it");
            resident.sync_lease_state(Lost)?;
            assert!(crate::control::paused(&db)?);
            resident.plan(false)?;
            assert_eq!(deadline(&db)?, left, "{mode}");
        }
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

    /// §2.1: what the socket refused is an event, the same refusal once, without who asked
    /// beyond the program's name.
    #[test]
    fn a_refused_request_is_written_down() -> Test {
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::os::unix::net::UnixStream;

        for (level, reason, op, stored) in [
            (PeerLevel::Deny, "agent_cli_ancestor", "ux_query", "warn"),
            (PeerLevel::ReadOnly, "no_controlling_tty", "ux_act", "info"),
        ] {
            let tmp = tempfile::tempdir()?;
            let (paths, db) = startable(tmp.path())?;
            let mut measure = roomy;
            let mut resident = Resident::open(
                &paths,
                "R1",
                Path::new("/usr/bin/python3"),
                Seats::default(),
                &mut measure,
                &At,
            )?;
            resident.serve_humans(ServerOptions::new(Arc::new(move |_| {
                crate::human::server::PeerContext::new(
                    None,
                    crate::peercheck::PeerVerdict {
                        level,
                        reasons: vec![reason.into()],
                        agent: Some("codex".into()),
                    },
                )
            })))?;
            let line = match op {
                "ux_act" => {
                    r#"{"v":1,"id":"a","op":"ux_act","args":{"request_id":"r-1","action":"stop","item_id":null,"target":null,"params":{"kind":"stop","scope":"all"},"expect":{}}}"#
                }
                _ => r#"{"v":1,"id":"a","op":"ux_query","args":{"name":"snapshot"}}"#,
            };
            for _ in 0..2 {
                let mut peer = UnixStream::connect(paths.human_socket())?;
                writeln!(peer, "{line}")?;
                let mut answer = String::new();
                BufReader::new(peer).read_line(&mut answer)?;
                assert!(answer.contains("\"ok\":false"), "{answer}");
            }
            resident.publish();
            let kept: Vec<(String, String)> = db
                .prepare("SELECT level, payload FROM events WHERE kind = 'peer_refused'")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<std::result::Result<_, _>>()?;
            let [(told, payload)] = kept.as_slice() else {
                return Err(format!("{kept:?}").into());
            };
            assert_eq!(told, stored);
            let payload: serde_json::Value = serde_json::from_str(payload)?;
            assert_eq!(
                payload,
                serde_json::json!({
                    "about": "peer_refused",
                    "reason": reason,
                    "level": level.as_str(),
                    "op": op,
                    "name": "codex",
                })
            );
        }
        Ok(())
    }

    /// Finished goals past what a snapshot holds do not keep the manager from starting. When
    /// the screens cannot be told anything new, the event log says so, once.
    #[test]
    fn many_goals_let_the_manager_start_and_a_feed_that_fails_is_noted_once() -> Test {
        let tmp = tempfile::tempdir()?;
        let (paths, db) = startable(tmp.path())?;
        let add = |ids: std::ops::Range<u32>, state: &str| -> Test {
            for n in ids {
                db.execute(
                    "INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, \
                     updated_at) VALUES ('G' || ?1, 'R1', 'goal', ?2, '[]', 1.0, 1.0)",
                    (n, state),
                )?;
            }
            Ok(())
        };
        let noted = || -> Test<Vec<String>> {
            Ok(db
                .prepare(
                    "SELECT payload ->> 'error' FROM events \
                     WHERE kind = 'integrity' AND level = 'high' ORDER BY n",
                )?
                .query_map([], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?)
        };
        let open = |measure| {
            Resident::open(
                &paths,
                "R1",
                Path::new("/usr/bin/python3"),
                Seats::default(),
                measure,
                &At,
            )
        };
        add(1000..1650, "done")?;
        let (mut measure, mut again) = (roomy, roomy);
        let mut resident = open(&mut measure)?;
        resident.serve_humans(operating())?;
        resident.publish();
        assert!(noted()?.is_empty());

        add(2000..2650, "active")?;
        resident.publish();
        resident.publish();
        let first = noted()?;
        assert_eq!(first.len(), 1);
        assert!(first[0].contains("exceeds wire size limit"), "{first:?}");
        db.execute("UPDATE goals SET state = 'done' WHERE id >= 'G2000'", [])?;
        resident.publish();
        assert!(!resident.humans.as_ref().ok_or("no screens")?.stale);
        drop(resident);

        // A manager that cannot start for it leaves the reason too.
        db.execute("UPDATE goals SET state = 'active' WHERE id >= 'G2000'", [])?;
        assert!(open(&mut again)?.serve_humans(operating()).is_err());
        assert_eq!(noted()?.len(), 2);
        Ok(())
    }

    /// What was refused is written down once the database takes it again.
    #[test]
    fn a_refusal_that_could_not_be_written_is_kept_for_later() -> Test {
        let tmp = tempfile::tempdir()?;
        let (paths, db) = startable(tmp.path())?;
        let mut measure = roomy;
        let mut resident = Resident::open(
            &paths,
            "R1",
            Path::new("/usr/bin/python3"),
            Seats::default(),
            &mut measure,
            &At,
        )?;
        resident.serve_humans(operating())?;
        let (send, refusals) = mpsc::channel();
        resident.humans.as_mut().ok_or("no screens")?.refusals = refusals;
        let refuse = |name: String| {
            send.send(Refusal {
                reason: "agent_cli_ancestor".to_owned(),
                level: PeerLevel::Deny,
                op: None,
                name: Some(name),
            })
        };
        let names = |db: &Connection| -> Test<Vec<String>> {
            Ok(db
                .prepare(
                    "SELECT payload ->> 'name' FROM events WHERE kind = 'peer_refused' ORDER BY n",
                )?
                .query_map([], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?)
        };
        db.execute_batch(
            "CREATE TRIGGER full BEFORE INSERT ON events WHEN NEW.kind = 'peer_refused' \
             BEGIN SELECT RAISE(ABORT, 'full'); END",
        )?;
        refuse("first".to_owned())?;
        resident.publish();
        refuse("second".to_owned())?;
        resident.publish();
        assert!(names(&db)?.is_empty());
        db.execute_batch("DROP TRIGGER full")?;
        resident.publish();
        resident.publish();
        assert_eq!(names(&db)?, ["first", "second"]);

        for n in 0..=REFUSALS_KEPT {
            refuse(n.to_string())?;
        }
        resident.publish();
        let kept = names(&db)?.split_off(2);
        assert_eq!(kept.len(), REFUSALS_KEPT);
        assert_eq!(kept[0], "1", "the oldest goes first");
        Ok(())
    }

    /// A changed row makes every screen read everything anew, which drops the confirmation a
    /// person may be reading.
    #[test]
    fn the_row_of_the_machine_waits_for_an_open_confirmation() -> Test {
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let clock = StepClock(Cell::new(100.0));
        let disk = Cell::new(120i64 << 30);
        let mut measure = || {
            Some(Point::Mac(MacPoint {
                ts: clock.now(),
                disk_free: Some(disk.get()),
                ..roomy_mac()
            }))
        };
        let mut resident = resident_at(&paths, &clock, &mut measure)?;
        resident.serve_humans(operating())?;
        let blocked = |resident: &mut Resident<'_, Seats>, now: f64| {
            clock.0.set(now);
            resident.places.sample(now, &[]);
            resident.publish();
            let facts = &resident.humans.as_ref().unwrap().facts;
            facts.places[0].blocked_reason.is_some()
        };
        assert!(!blocked(&mut resident, 100.0));
        changed_repository(&mut db, 100.0)?;
        resident.publish();
        let row = "resume_scope:R1";
        let board = resident.humans.as_ref().ok_or("no screens")?.desk.board();
        let version = board.shown_version(row);
        let req = orch_contract::ActionRequest {
            request_id: "r-1".into(),
            action: orch_contract::ActionKind::Resume,
            item_id: Some(row.into()),
            target: None,
            params: orch_contract::ActionParams::Resume {
                scope: "repo".into(),
                target: Some("R1".into()),
            },
            expect: orch_contract::Expect {
                snapshot_seq: None,
                item_version: version,
                blueprint: None,
                merge_id: None,
            },
        };
        let humans = resident.humans.as_ref().ok_or("no screens")?;
        let board = humans.desk.board();
        let asked = board
            .answer(&mut resident.conn, &humans.facts, &req, 0, 100.0)
            .map_err(|_| "no answer")?;
        assert!(asked.challenge.is_some());
        disk.set(1 << 30);
        assert!(!blocked(&mut resident, 110.0));
        // It is answered, or too old to be.
        assert!(blocked(&mut resident, 100.0 + crate::human::confirm::TTL_S));
        Ok(())
    }

    fn operating() -> ServerOptions {
        ServerOptions::new(Arc::new(|_| {
            crate::human::server::PeerContext::new(
                None,
                crate::peercheck::PeerVerdict {
                    level: PeerLevel::Operate,
                    reasons: Vec::new(),
                    agent: None,
                },
            )
        }))
    }

    /// Nothing to start, so that a step needs no Python with pytest.
    fn without_work(root: &Path) -> Test<(StatePaths, Connection)> {
        let (paths, db) = startable(root)?;
        db.execute("UPDATE cards SET state = 'cancelled'", [])?;
        Ok((paths, db))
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
        resident.serve_humans_with_board(operating(), board)?;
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
        resident.serve_humans_with_board(operating(), board)?;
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
        resident.serve_humans_with_board(operating(), board)?;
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
        resident.serve_humans_with_board(operating(), board)?;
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
            resident.serve_humans(operating())?;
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
        resident.serve_humans(operating())?;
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
        measure: &'a mut dyn FnMut() -> Option<Point>,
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
    fn a_finished_goal_in_auto_lands_in_a_step_that_is_not_paused() -> Test {
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let outside = tempfile::tempdir()?;
        let src = outside.path().canonicalize()?;
        let git = crate::manager::landing::lures::git;
        git(&src, &["init", "-q", "-b", "main"]);
        git(&src, &["commit", "-q", "--allow-empty", "-m", "mine"]);
        db.execute("UPDATE repos SET source_path = ?1", [src.to_str()])?;
        db.execute(
            "UPDATE goals SET state = 'done', phase = 'briefing', approval_mode = 'auto', \
             landing_target = 'branch'",
            [],
        )?;
        orch_store::write(&mut db, |tx| {
            crate::manager::finish::lands_alone(tx, "G1", 90.0)?;
            crate::control::pause(tx, 100.0).unwrap();
            Ok(())
        })?;
        let clock = StepClock(std::cell::Cell::new(120.0));
        let mut measure = roomy;
        let mut resident = resident_at(&paths, &clock, &mut measure)?;
        let mut judge = Nothing::default();
        resident.step(&mut judge)?;
        let landed = |c: &Connection| -> Test<i64> {
            Ok(c.query_row("SELECT COUNT(*) FROM landings", [], |r| r.get(0))?)
        };
        assert_eq!(landed(&resident.conn)?, 0);
        orch_store::write(&mut resident.conn, |tx| {
            crate::control::resume(tx, "all", None, 121.0).unwrap();
            Ok(())
        })?;
        resident.step(&mut judge)?;
        assert_eq!(landed(&resident.conn)?, 1);
        git(&src, &["rev-parse", "--verify", "orch/G1"]);
        Ok(())
    }

    /// The state of `goal` and `card`, and how many undos wait in `kv`.
    fn undone(db: &Connection, goal: &str, card: &str) -> Test<(String, String, i64)> {
        let sql = "SELECT g.state, c.state, \
                   (SELECT COUNT(*) FROM kv WHERE key LIKE 'undo_goal_pending:%') \
                   FROM goals g, cards c WHERE g.id = ?1 AND c.id = ?2";
        Ok(db.query_row(sql, [goal, card], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?)
    }

    fn is_undone(db: &Connection, goal: &str, card: &str, want: (&str, &str, i64)) -> Test {
        let (goal, card, keys) = undone(db, goal, card)?;
        assert_eq!((goal.as_str(), card.as_str(), keys), want);
        Ok(())
    }

    /// With all its cards merged a goal is done. One whose undo is still open is not.
    #[test]
    fn a_goal_is_not_finished_again_while_git_cannot_say_whether_it_was_undone() -> Test {
        use crate::phase0::git::testing::{end_one_with, leave_unanswered};
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let (git, _) = merged_goal(&paths, &mut db)?;
        db.execute("UPDATE cards SET state = 'held' WHERE id = 'C00002'", [])?;
        // The manager dies after canonical main moved, before it wrote that down.
        db.execute_batch(
            "CREATE TRIGGER died BEFORE UPDATE ON cards WHEN NEW.state = 'held' \
             BEGIN SELECT RAISE(ABORT, 'injected'); END",
        )?;
        let guard = source_guard(&paths);
        let yes = |_: &Path, _| Ok(true);
        let died = crate::manager::undo::execute_undo_goal_with_check(
            &mut db, &git.path, None, &guard, "G3", 110.0, yes,
        );
        assert!(died.is_err(), "{died:?}");
        db.execute_batch("DROP TRIGGER died")?;

        let clock = StepClock(std::cell::Cell::new(120.0));
        let mut measure = roomy;
        end_one_with("merge-base --is-ancestor", 0, 128);
        let resident = resident_at(&paths, &clock, &mut measure);
        leave_unanswered(None);
        let mut resident = resident?;
        is_undone(&db, "G3", "C00003", ("done", "merged", 1))?;

        let mut judge = Nothing::default();
        for at in [121.0, 140.0] {
            clock.0.set(at);
            resident.step(&mut judge)?;
            is_undone(&db, "G3", "C00003", ("active", "held", 0))?;
        }
        Ok(())
    }

    #[test]
    fn a_goal_with_an_open_undo_is_not_finished_by_its_other_cards() -> Test {
        use crate::phase0::git::testing::{end_with, leave_unanswered};
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        left_undo(&paths, &mut db)?;
        // The person skipped the only other card.
        db.execute(
            "UPDATE cards SET state = 'cancelled' WHERE id = 'C00002'",
            [],
        )?;
        let clock = StepClock(std::cell::Cell::new(120.0));
        let mut measure = roomy;
        end_with("merge-base --is-ancestor", 128);
        let resident = resident_at(&paths, &clock, &mut measure);
        leave_unanswered(None);
        let mut resident = resident?;
        is_undone(&db, "G1", "C00001", ("active", "merged", 0))?;
        resident.step(&mut Nothing::default())?;
        is_undone(&db, "G1", "C00001", ("active", "held", 0))?;
        Ok(())
    }

    /// Merges stand still meanwhile, so the event log says why, once for each reason.
    #[test]
    fn an_undo_that_waits_says_why_in_the_event_log() -> Test {
        use crate::phase0::git::testing::{end_with, leave_unanswered};
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        left_undo(&paths, &mut db)?;
        let said = || -> Test<Vec<String>> {
            let sql = "SELECT payload FROM events WHERE kind = 'goal_state' AND level = 'warn' \
                       AND payload LIKE '%undo%' ORDER BY id";
            let mut stmt = db.prepare(sql)?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        };
        let clock = StepClock(std::cell::Cell::new(120.0));
        let mut measure = roomy;
        let mut judge = Nothing::default();
        end_with("merge-base --is-ancestor", 128);
        let resident = resident_at(&paths, &clock, &mut measure);
        let run = || -> Test<Vec<usize>> {
            let mut resident = resident?;
            let mut counts = vec![said()?.len()];
            for at in [121.0, 122.0] {
                clock.0.set(at);
                assert_eq!(resident.step(&mut judge)?, Step::Idle);
                counts.push(said()?.len());
            }
            leave_unanswered(Some("merge-base --is-ancestor"));
            clock.0.set(123.0);
            resident.step(&mut judge)?;
            counts.push(said()?.len());
            Ok(counts)
        };
        let counts = run();
        leave_unanswered(None);
        assert_eq!(counts?, [1, 1, 1, 2]);
        let said = said()?;
        assert!(said[0].contains("git ended with an error"), "{said:?}");
        assert!(said[1].contains("git ran past its time"), "{said:?}");
        Ok(())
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
