//! The engine behind the human socket (DESIGN.md §27.12; PORTING.md R3, decision 29 of the
//! S5b plan): what the [`super::server::HumanServer`] threads answer, and the inbox through
//! which actions reach the manager thread.
//!
//! The socket threads never write the database. They answer:
//!
//! - the `snapshot` query and `ux_subscribe` from the [`Board`], the event feed the manager
//!   thread publishes after each step (§27.6), with one screen lease at a time;
//! - `se4_decide` with `refused`: there is no approval broker before P1b;
//! - every other action by handing it to the manager thread ([`Inbox::Human`]) and waiting for
//!   its answer, at most [`HUMAN_WAIT`] ([`STOP_WAIT`] for a stop). The manager thread answers
//!   between steps and, while a check or a verifier runs on a helper thread, from inside that
//!   wait. An action not started in time is withdrawn and answered `busy`, so a retry cannot
//!   run it twice.
//!
//! A full stop does not wait for the manager thread to take effect: the socket thread first
//! leaves the stop-request file, which running workers and verifiers watch, then hands the
//! stop over so that the manager thread records it (§31 I3; the reference's
//! `_stop_off_main`). When the manager does not answer in time the stop is answered
//! `accepted`: requested and durable, not yet recorded.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use orch_contract::{
    ActionParams, ActionRequest, ActionResponse, ActionStatus, LeaseState, UxEvent,
};
use orch_store::Connection;
use serde_json::{Map, Value};

use super::server::{EventSource, Handler, PeerContext};
use super::wire::{ErrorCode, WireError};
use crate::uxview::{Catchup, EngineFacts, Feed, SnapshotError};

/// How long an action waits for the manager thread (the reference's `HUMAN_TIMEOUT_S`).
pub const HUMAN_WAIT: Duration = Duration::from_secs(4);
/// How long a stop waits for the manager thread to record it (`STOP_ANSWER_S`).
pub const STOP_WAIT: Duration = Duration::from_secs(2);
/// A screen lease ends this long after its last renewal (DESIGN.md §27.6).
pub const LEASE_TTL: Duration = Duration::from_secs(15);

/// What the manager thread receives besides worker completions.
pub enum Inbox {
    /// One action from the human socket, to answer on the manager thread.
    Human(Ticket),
}

const PENDING: u8 = 0;
const STARTED: u8 = 1;
const WITHDRAWN: u8 = 2;

/// One action waiting for the manager thread, with the way back to its asker.
pub struct Ticket {
    request: ActionRequest,
    state: Arc<AtomicU8>,
    reply: SyncSender<Result<ActionResponse, WireError>>,
}

impl Ticket {
    /// The action as sent.
    #[must_use]
    pub fn request(&self) -> &ActionRequest {
        &self.request
    }

    /// Runs `answer` unless the asker already gave up on it, and sends the result back.
    /// Returns whether it ran.
    pub fn answer(
        self,
        answer: impl FnOnce(&ActionRequest) -> Result<ActionResponse, WireError>,
    ) -> bool {
        if self
            .state
            .compare_exchange(PENDING, STARTED, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return false;
        }
        let _ = self.reply.send(answer(&self.request));
        true
    }
}

/// The manager's answer to one action, on the manager thread: stop and pause as
/// [`crate::control::act`] records them; anything else is refused until its port lands.
///
/// # Errors
/// A database failure, answered `internal`.
pub fn answer(
    conn: &mut Connection,
    req: &ActionRequest,
    running: i64,
    now: f64,
) -> Result<ActionResponse, WireError> {
    match crate::control::act(conn, req, running, now) {
        Some(Ok(response)) => Ok(response),
        Some(Err(_)) => Err(WireError::new(ErrorCode::Internal)),
        None => Ok(refused(req)),
    }
}

fn refused(req: &ActionRequest) -> ActionResponse {
    crate::control::rejected(
        req.request_id.clone(),
        ErrorCode::Refused.as_str(),
        orch_contract::MessageKey::ErrorRefused,
    )
}

#[derive(Default)]
struct Lease {
    holder: Option<(u64, Instant)>,
    next: u64,
    state: Option<LeaseState>,
}

/// The feed the manager publishes and the socket threads read, and the screen lease.
pub struct Board {
    feed: Mutex<Option<Feed>>,
    changed: Condvar,
    lease: Mutex<Lease>,
    ttl: Duration,
}

impl Default for Board {
    fn default() -> Self {
        Self {
            feed: Mutex::default(),
            changed: Condvar::new(),
            lease: Mutex::default(),
            ttl: LEASE_TTL,
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A reader that panicked cannot leave a feed or a lease half written.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Board {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts the feed, or brings it up to date and wakes the streams when it moved.
    /// Returns the events sent.
    ///
    /// # Errors
    /// The database could not be read.
    pub fn publish(
        &self,
        conn: &Connection,
        facts: &EngineFacts,
        now: f64,
    ) -> Result<usize, SnapshotError> {
        let mut feed = lock(&self.feed);
        let sent = match feed.as_mut() {
            Some(feed) => feed.refresh(conn, facts, now)?,
            None => {
                *feed = Some(Feed::start(conn, facts, now)?);
                0
            }
        };
        drop(feed);
        if sent > 0 {
            self.changed.notify_all();
        }
        Ok(sent)
    }

    /// The lease as the snapshot reports it.
    #[must_use]
    pub fn lease_state(&self) -> LeaseState {
        let mut lease = lock(&self.lease);
        if lease
            .holder
            .is_some_and(|(_, until)| until <= Instant::now())
        {
            lease.holder = None;
            lease.state = Some(LeaseState::Lost);
        }
        lease.state.unwrap_or(LeaseState::NotUsed)
    }

    fn take_lease(&self) -> Result<u64, WireError> {
        let mut lease = lock(&self.lease);
        let now = Instant::now();
        if lease.holder.is_some_and(|(_, until)| until > now) {
            return Err(WireError::new(ErrorCode::Conflict));
        }
        lease.next += 1;
        let id = lease.next;
        lease.holder = Some((id, now + self.ttl));
        lease.state = Some(LeaseState::Held);
        Ok(id)
    }

    fn renew_lease(&self, id: u64) -> bool {
        let mut lease = lock(&self.lease);
        let now = Instant::now();
        match lease.holder {
            Some((held, until)) if held == id && until > now => {
                lease.holder = Some((id, now + self.ttl));
                true
            }
            Some((held, _)) if held == id => {
                lease.holder = None;
                lease.state = Some(LeaseState::Lost);
                false
            }
            _ => false,
        }
    }

    fn release_lease(&self, id: u64) {
        let mut lease = lock(&self.lease);
        if lease.holder.is_some_and(|(held, _)| held == id) {
            lease.holder = None;
            lease.state = Some(LeaseState::Released);
        }
    }
}

/// The [`Handler`] of the manager's human socket.
pub struct EngineHandler {
    board: Arc<Board>,
    inbox: Sender<Inbox>,
    stop_file: PathBuf,
    now: fn() -> f64,
    human_wait: Duration,
    stop_wait: Duration,
}

impl EngineHandler {
    /// `stop_file` is the installation's stop-request file; `now` the wall clock it records.
    #[must_use]
    pub fn new(
        board: Arc<Board>,
        inbox: Sender<Inbox>,
        stop_file: PathBuf,
        now: fn() -> f64,
    ) -> Self {
        Self {
            board,
            inbox,
            stop_file,
            now,
            human_wait: HUMAN_WAIT,
            stop_wait: STOP_WAIT,
        }
    }

    fn forward(
        &self,
        req: ActionRequest,
        wait: Duration,
    ) -> Option<Result<ActionResponse, WireError>> {
        let (reply, answer) = mpsc::sync_channel(1);
        let state = Arc::new(AtomicU8::new(PENDING));
        let ticket = Ticket {
            request: req,
            state: Arc::clone(&state),
            reply,
        };
        if self.inbox.send(Inbox::Human(ticket)).is_err() {
            return None;
        }
        match answer.recv_timeout(wait) {
            Ok(result) => Some(result),
            Err(RecvTimeoutError::Timeout) => {
                if state
                    .compare_exchange(PENDING, WITHDRAWN, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    return None;
                }
                // Started: it will finish, and a retry would run it twice. Its answer is
                // still the one to give, so wait for it.
                answer.recv().ok()
            }
            Err(RecvTimeoutError::Disconnected) => None,
        }
    }
}

/// A stop of everything, as the screen sends it: no target anywhere.
fn full_stop(req: &ActionRequest) -> bool {
    req.target.is_none()
        && matches!(&req.params, ActionParams::Stop { scope, target: None } if scope == "all")
}

impl Handler for EngineHandler {
    fn query(
        &self,
        name: &str,
        _args: &Map<String, Value>,
        _peer: &PeerContext,
    ) -> Result<Value, WireError> {
        if name != "snapshot" {
            return Err(WireError::new(ErrorCode::NotFound));
        }
        let feed = lock(&self.board.feed);
        let snapshot = feed
            .as_ref()
            .ok_or_else(|| WireError::new(ErrorCode::Busy))?
            .snapshot();
        serde_json::to_value(snapshot).map_err(|_| WireError::new(ErrorCode::Internal))
    }

    fn act(&self, req: ActionRequest, _peer: &PeerContext) -> Result<ActionResponse, WireError> {
        if matches!(req.params, ActionParams::Se4Decide { .. }) {
            return Ok(refused(&req));
        }
        if full_stop(&req) {
            let id = req.request_id.clone();
            // Running workers and verifiers see the file at once (§31 I3). One already
            // there is the same request.
            let left = crate::control::write_stop_file(&self.stop_file, (self.now)()).is_ok();
            return match self.forward(req, self.stop_wait) {
                Some(result) => result,
                None if left => Ok(ActionResponse {
                    request_id: id,
                    status: ActionStatus::Accepted,
                    receipt: None,
                    error: None,
                    challenge: None,
                    effects: Vec::new(),
                    result: None,
                }),
                None => Err(WireError::new(ErrorCode::Busy)),
            };
        }
        self.forward(req, self.human_wait)
            .unwrap_or_else(|| Err(WireError::new(ErrorCode::Busy)))
    }

    fn subscribe(
        &self,
        since_seq: Option<i64>,
        lease: bool,
        _peer: &PeerContext,
    ) -> Result<Box<dyn EventSource>, WireError> {
        let last = {
            let feed = lock(&self.board.feed);
            let feed = feed
                .as_ref()
                .ok_or_else(|| WireError::new(ErrorCode::Busy))?;
            since_seq.unwrap_or_else(|| feed.seq())
        };
        let lease = lease.then(|| self.board.take_lease()).transpose()?;
        Ok(Box::new(Stream {
            board: Arc::clone(&self.board),
            last,
            pending: VecDeque::new(),
            lease,
        }))
    }
}

/// One screen's events after the `seq` it has seen.
struct Stream {
    board: Arc<Board>,
    last: i64,
    pending: VecDeque<UxEvent>,
    lease: Option<u64>,
}

impl EventSource for Stream {
    fn next(&mut self, wait: Duration) -> Option<UxEvent> {
        if let Some(event) = self.pending.pop_front() {
            return Some(event);
        }
        let deadline = Instant::now() + wait;
        let mut feed = lock(&self.board.feed);
        loop {
            if let Some(f) = feed.as_ref() {
                match f.since(self.last) {
                    Catchup::Events(events) if !events.is_empty() => {
                        self.last = events.last().map_or(self.last, |e| e.seq);
                        self.pending.extend(events);
                        return self.pending.pop_front();
                    }
                    Catchup::Resync(event) => {
                        // The screen fetches a new snapshot; the stream goes on from here.
                        self.last = f.seq();
                        return Some(*event);
                    }
                    Catchup::Events(_) => {}
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            feed = self
                .board
                .changed
                .wait_timeout(feed, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn renew_lease(&mut self) -> bool {
        self.lease.is_some_and(|id| self.board.renew_lease(id))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(id) = self.lease {
            self.board.release_lease(id);
        }
    }
}

/// The manager thread's end of the inbox.
pub struct Desk {
    inbox: Receiver<Inbox>,
    board: Arc<Board>,
}

impl Desk {
    /// A connected handler and desk around one board.
    #[must_use]
    pub fn pair(stop_file: PathBuf, now: fn() -> f64) -> (EngineHandler, Self) {
        let (send, inbox) = mpsc::channel();
        let board = Arc::new(Board::new());
        (
            EngineHandler::new(Arc::clone(&board), send, stop_file, now),
            Self { inbox, board },
        )
    }

    #[must_use]
    pub fn board(&self) -> &Board {
        &self.board
    }

    /// The next waiting action, waiting at most `wait` for one.
    #[must_use]
    pub fn next(&self, wait: Duration) -> Option<Ticket> {
        let message = if wait.is_zero() {
            self.inbox.try_recv().ok()
        } else {
            self.inbox.recv_timeout(wait).ok()
        };
        message.map(|Inbox::Human(ticket)| ticket)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use orch_contract::{ActionKind, Expect, UxEventBody};
    use orch_store::read;

    use super::*;
    use crate::peercheck::{PeerLevel, PeerVerdict};

    const SHORT: Duration = Duration::from_millis(60);

    struct Fixture {
        _dir: tempfile::TempDir,
        db: PathBuf,
        stop_file: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("orch.db");
            orch_store::migrate(&mut orch_store::open(&db).unwrap()).unwrap();
            let stop_file = dir.path().join("stop-request");
            Self {
                _dir: dir,
                db,
                stop_file,
            }
        }

        fn conn(&self) -> Connection {
            orch_store::open(&self.db).unwrap()
        }

        /// A handler that gives up after [`SHORT`], and its desk.
        fn pair(&self) -> (EngineHandler, Desk) {
            let (mut handler, desk) = Desk::pair(self.stop_file.clone(), || 1_765_400_000.0);
            handler.human_wait = SHORT;
            handler.stop_wait = SHORT;
            (handler, desk)
        }
    }

    fn peer() -> PeerContext {
        PeerContext::new(
            None,
            PeerVerdict {
                level: PeerLevel::Operate,
                reasons: Vec::new(),
                agent: None,
            },
        )
    }

    fn request(action: ActionKind, params: ActionParams) -> ActionRequest {
        ActionRequest {
            request_id: "r-1".into(),
            action,
            item_id: None,
            target: None,
            params,
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        }
    }

    fn stop(scope: &str, target: Option<&str>) -> ActionRequest {
        request(
            ActionKind::Stop,
            ActionParams::Stop {
                scope: scope.into(),
                target: target.map(Into::into),
            },
        )
    }

    fn pause() -> ActionRequest {
        request(
            ActionKind::Pause,
            ActionParams::Pause {
                scope: "all".into(),
                target: None,
            },
        )
    }

    /// Answers every action on `conn` as the manager thread does, until `done`.
    fn manager(desk: &Desk, conn: &mut Connection, done: &AtomicBool) {
        while !done.load(Ordering::SeqCst) {
            if let Some(ticket) = desk.next(Duration::from_millis(10)) {
                ticket.answer(|req| answer(conn, req, 0, 2_000.0));
            }
        }
    }

    #[test]
    fn an_action_nobody_takes_is_busy_and_never_runs() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let started = Instant::now();
        let err = handler.act(pause(), &peer()).unwrap_err();
        assert_eq!(err.code, ErrorCode::Busy);
        assert!(started.elapsed() >= SHORT);
        let ticket = desk.next(Duration::ZERO).expect("the withdrawn ticket");
        assert!(!ticket.answer(|_| unreachable!("a withdrawn action ran")));
        assert!(!crate::control::paused(&f.conn()).unwrap());
    }

    #[test]
    fn an_action_the_manager_started_is_waited_for() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let mut conn = f.conn();
        let response = std::thread::scope(|s| {
            s.spawn(move || {
                let ticket = desk.next(Duration::from_secs(5)).unwrap();
                assert!(ticket.answer(|req| {
                    std::thread::sleep(SHORT * 3);
                    answer(&mut conn, req, 0, 2_000.0)
                }));
            });
            handler.act(pause(), &peer())
        });
        assert_eq!(response.unwrap().status, ActionStatus::Done);
        assert!(crate::control::paused(&f.conn()).unwrap());
    }

    #[test]
    fn a_full_stop_leaves_the_file_and_is_accepted_without_the_manager() {
        let f = Fixture::new();
        let (mut handler, desk) = f.pair();
        handler.human_wait = Duration::from_secs(5);
        let started = Instant::now();
        let response = handler.act(stop("all", None), &peer()).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the stop's own wait"
        );
        assert_eq!(response.status, ActionStatus::Accepted);
        assert_eq!(response.request_id, "r-1");
        assert!(f.stop_file.is_file());
        // Withdrawn: the manager records the stop from the file instead.
        assert!(
            !desk
                .next(Duration::ZERO)
                .unwrap()
                .answer(|_| unreachable!())
        );
        // A second stop finds the file there and is the same request.
        assert_eq!(
            handler.act(stop("all", None), &peer()).unwrap().status,
            ActionStatus::Accepted
        );
    }

    #[test]
    fn a_full_stop_the_manager_records_is_done() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let mut conn = f.conn();
        let done = &AtomicBool::new(false);
        let response = std::thread::scope(|s| {
            s.spawn(move || manager(&desk, &mut conn, done));
            let response = handler.act(stop("all", None), &peer());
            done.store(true, Ordering::SeqCst);
            response
        });
        assert_eq!(response.unwrap().status, ActionStatus::Done);
        assert!(f.stop_file.is_file());
        let stops = read::active_stops(&f.conn()).unwrap();
        assert_eq!(
            stops.iter().map(|s| s.scope.as_str()).collect::<Vec<_>>(),
            ["all"]
        );
    }

    #[test]
    fn a_stop_that_cannot_leave_its_file_waits_for_the_manager() {
        let f = Fixture::new();
        let (mut handler, _desk) = f.pair();
        handler.stop_file = f.stop_file.join("no-such-dir").join("stop-request");
        let err = handler.act(stop("all", None), &peer()).unwrap_err();
        assert_eq!(err.code, ErrorCode::Busy);
    }

    #[test]
    fn a_narrower_stop_leaves_no_file() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let mut conn = f.conn();
        let done = &AtomicBool::new(false);
        let card = orch_contract::TargetRef::new(orch_contract::ids::Kind::Card, "C00001").unwrap();
        let mut narrow = stop("card", Some("C00001"));
        narrow.target = Some(card.clone());
        std::thread::scope(|s| {
            s.spawn(move || manager(&desk, &mut conn, done));
            let _ = handler.act(narrow, &peer());
            done.store(true, Ordering::SeqCst);
        });
        assert!(!f.stop_file.exists());
        let mut targeted = stop("all", None);
        targeted.target = Some(card);
        assert!(!full_stop(&targeted));
        assert!(!full_stop(&stop("all", Some("x"))));
        assert!(!full_stop(&stop("card", None)));
        assert!(full_stop(&stop("all", None)));
    }

    #[test]
    fn se4_decide_is_refused_without_the_manager() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let req = request(
            ActionKind::Se4Decide,
            ActionParams::Se4Decide {
                item_id: "i-1".into(),
                decision: "approve".into(),
            },
        );
        let response = handler.act(req, &peer()).unwrap();
        assert_eq!(response.status, ActionStatus::Rejected);
        assert_eq!(response.error.unwrap().code, "refused");
        assert!(desk.next(Duration::ZERO).is_none());
    }

    #[test]
    fn anything_else_the_manager_does_not_handle_yet_is_refused() {
        let mut conn = Fixture::new().conn();
        let req = request(
            ActionKind::Se4Decide,
            ActionParams::Se4Decide {
                item_id: "i-1".into(),
                decision: "approve".into(),
            },
        );
        let response = answer(&mut conn, &req, 0, 2_000.0).unwrap();
        assert_eq!(response.status, ActionStatus::Rejected);
        assert_eq!(response.error.unwrap().code, "refused");
        assert_eq!(
            answer(&mut conn, &pause(), 0, 2_000.0).unwrap().status,
            ActionStatus::Done
        );
    }

    #[test]
    fn the_snapshot_waits_for_the_first_publish() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let args = Map::new();
        assert_eq!(
            handler.query("snapshot", &args, &peer()).unwrap_err().code,
            ErrorCode::Busy
        );
        assert_eq!(
            handler.subscribe(None, false, &peer()).err().unwrap().code,
            ErrorCode::Busy
        );
        let facts = EngineFacts::new("run-1", 1_000.0);
        assert_eq!(desk.board().publish(&f.conn(), &facts, 1_000.0).unwrap(), 0);
        let snapshot = handler.query("snapshot", &args, &peer()).unwrap();
        assert_eq!(snapshot["run_id"], "run-1");
        assert_eq!(snapshot["seq"], 0);
        assert_eq!(
            handler.query("peek", &args, &peer()).unwrap_err().code,
            ErrorCode::NotFound
        );
    }

    #[test]
    fn a_stream_sends_what_the_manager_publishes() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let mut conn = f.conn();
        let facts = EngineFacts::new("run-1", 1_000.0);
        desk.board().publish(&conn, &facts, 1_000.0).unwrap();
        let mut stream = handler.subscribe(None, false, &peer()).unwrap();
        assert!(stream.next(SHORT).is_none());
        answer(&mut conn, &pause(), 0, 1_001.0).unwrap();
        let started = Instant::now();
        let sent = std::thread::scope(|s| {
            let waiting = s.spawn(move || stream.next(Duration::from_secs(5)));
            std::thread::sleep(SHORT);
            let sent = desk.board().publish(&conn, &facts, 1_001.0).unwrap();
            (sent, waiting.join().unwrap())
        });
        // Woken by the publish, not by its own wait running out.
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(sent.0 > 0);
        let first = sent.1.expect("an event once published");
        assert_eq!(first.seq, 1);
        // A screen ahead of the feed resyncs.
        let mut ahead = handler.subscribe(Some(99), false, &peer()).unwrap();
        let resync = ahead.next(SHORT).unwrap();
        assert!(
            matches!(resync.body, UxEventBody::ResyncRequired { .. }),
            "{resync:?}"
        );
        assert!(ahead.next(SHORT).is_none());
    }

    #[test]
    fn one_screen_holds_the_lease_until_it_lets_go_or_lapses() {
        let f = Fixture::new();
        let (send, _inbox) = mpsc::channel();
        let board = Arc::new(Board {
            ttl: SHORT,
            ..Board::default()
        });
        let handler = EngineHandler::new(Arc::clone(&board), send, f.stop_file.clone(), || 1.0);
        board
            .publish(&f.conn(), &EngineFacts::new("run-1", 1.0), 1.0)
            .unwrap();
        assert_eq!(board.lease_state(), LeaseState::NotUsed);
        let mut held = handler.subscribe(None, true, &peer()).unwrap();
        assert_eq!(board.lease_state(), LeaseState::Held);
        assert_eq!(
            handler.subscribe(None, true, &peer()).err().unwrap().code,
            ErrorCode::Conflict
        );
        let mut watching = handler.subscribe(None, false, &peer()).unwrap();
        assert!(!watching.renew_lease());
        assert!(held.renew_lease());
        drop(held);
        assert_eq!(board.lease_state(), LeaseState::Released);
        let mut lapsing = handler.subscribe(None, true, &peer()).unwrap();
        std::thread::sleep(SHORT * 2);
        assert_eq!(board.lease_state(), LeaseState::Lost);
        assert!(!lapsing.renew_lease());
        let mut next = handler.subscribe(None, true, &peer()).unwrap();
        assert!(next.renew_lease());
        // The lapsed holder's end does not release the new one.
        drop(lapsing);
        assert_eq!(board.lease_state(), LeaseState::Held);
        std::thread::sleep(SHORT * 2);
        assert!(!next.renew_lease());
        assert_eq!(board.lease_state(), LeaseState::Lost);
    }
}
