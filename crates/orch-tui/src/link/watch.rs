//! Home subscription with an independent emergency stop. Only the transport can renew a lease.
//! No terminal input or draw call is required to drive this loop (DESIGN.md §27.6).
use super::{
    Completions, Diagnosis, EngineLink, ExitChoice, FeedbackUpdate, InputFrame, LinkAccess,
    LinkError, LivePeek, ProofOpen, Sync, feedback::FeedbackLog,
};
use crate::state::StreamId;
use orch_client::{ClientError, EngineClient, LEASE_LASTS, RENEW_EVERY};
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionResponse, ActionStatus, ConfirmChallenge,
    EngineState, ProofBundle, RawLogPage, RunMode, Snapshot, TodoItem,
};
use serde_json::Value;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

/// A lease not renewed for this long is lost, by the clock of the wall too ([`Tick::since`]).
const LOST: Duration = LEASE_LASTS;
const POLL: Duration = Duration::from_millis(200);

type View = Result<ForegroundFrame, LinkError>;
type Answer = Result<ActionResponse, LinkError>;
type Reply<T> = mpsc::Sender<Result<T, LinkError>>;
type Clock = Arc<dyn Fn() -> Tick + Send + std::marker::Sync>;

/// Each request names one typed EngineLink operation. There is no general access to the link.
enum Command {
    StopAll(String, Reply<ActionResponse>),
    Exit(StreamId, String, ExitChoice, Reply<ActionResponse>),
    Act(StreamId, Box<ActionRequest>, Reply<ActionResponse>),
    ActOnDiagnosis {
        displayed: Arc<Diagnosis>,
        request_id: String,
        params: Box<ActionParams>,
        reply: Reply<ActionResponse>,
    },
    Confirm {
        displayed: Option<Arc<ConfirmChallenge>>,
        request_id: String,
        now: f64,
        /// When the request was accepted. Time spent in the queue counts toward expiry.
        queued: Tick,
        reply: Reply<ActionResponse>,
    },
    Cancel,
    Query(String, Value, Reply<Value>),
    Autocomplete(String, Reply<Completions>),
    Peek {
        card: String,
        attempt: String,
        now: Instant,
        reply: Reply<LivePeek>,
    },
    PollPeek(Box<LivePeek>, Instant, Reply<LivePeek>),
    RawLog(Box<LivePeek>, i64, Reply<RawLogPage>),
    Diagnosis(Box<TodoItem>, Reply<Diagnosis>),
    ProofOpen {
        request_id: String,
        state_dir: PathBuf,
        bundle: Box<ProofBundle>,
        artifact_id: String,
        reply: Reply<ProofOpen>,
    },
}

impl Command {
    /// Answer without contacting the engine. The request was never sent.
    fn refuse(self, error: LinkError) {
        match self {
            Self::StopAll(_, reply)
            | Self::Exit(_, _, _, reply)
            | Self::Act(_, _, reply)
            | Self::ActOnDiagnosis { reply, .. }
            | Self::Confirm { reply, .. } => drop(reply.send(Err(error))),
            Self::Query(_, _, reply) => drop(reply.send(Err(error))),
            Self::Autocomplete(_, reply) => drop(reply.send(Err(error))),
            Self::Peek { reply, .. } | Self::PollPeek(_, _, reply) => {
                drop(reply.send(Err(error)));
            }
            Self::RawLog(_, _, reply) => drop(reply.send(Err(error))),
            Self::Diagnosis(_, reply) => drop(reply.send(Err(error))),
            Self::ProofOpen { reply, .. } => drop(reply.send(Err(error))),
            Self::Cancel => {}
        }
    }

    /// A write that must not reach the engine once a later emergency stop is accepted.
    fn is_write(&self) -> bool {
        matches!(
            self,
            Self::Act(..)
                | Self::ActOnDiagnosis { .. }
                | Self::Exit(..)
                | Self::Confirm { .. }
                | Self::ProofOpen { .. }
        )
    }

    // Confirmations are already bound to the exact displayed challenge.
    fn denied(&self, access: LinkAccess) -> bool {
        match self {
            Self::Act(_, request, _) => !access.permits(request.action),
            Self::ActOnDiagnosis { params, .. } => !access.permits(params.action()),
            Self::ProofOpen { .. } => !access.permits(ActionKind::ProofOpen),
            Self::Exit(..) => !access.permits(ActionKind::ExitChoice),
            Self::StopAll(..) => !access.permits(ActionKind::Stop),
            _ => false,
        }
    }

    /// Withdraw a write unsent so it cannot act on the state after the stop. The stop
    /// retires any open challenge, so a queued confirmation has nothing left to confirm.
    fn withdraw(self) {
        let error = match self {
            Self::Confirm { .. } => LinkError::NoConfirmation,
            _ => LinkError::InvalidAction,
        };
        self.refuse(error);
    }
}

/// Requests waiting for the subscription task. Stops wait apart so they always go next.
#[derive(Default)]
struct Inbox {
    stops: VecDeque<Command>,
    queue: VecDeque<Command>,
    /// The handle is being dropped: send the stops already accepted, refuse the rest.
    closing: bool,
    /// The task takes no more requests. Everything accepted before this was answered.
    shut: bool,
}

/// A queue shared with the subscription task. The lock is never held across engine I/O
/// or an answer to a caller; a condition variable wakes the task without polling.
#[derive(Default)]
struct Mailbox {
    inbox: Mutex<Inbox>,
    wake: Condvar,
}

enum Turn {
    Poll,
    Execute(Command),
    Failed(LinkError),
}

impl Mailbox {
    fn lock(&self) -> MutexGuard<'_, Inbox> {
        // An Inbox is consistent after every statement, so a poisoned lock is still usable.
        self.inbox.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Accept a request, or refuse it with `Offline` once the task has shut the inbox.
    fn submit(&self, command: Command) -> Result<(), LinkError> {
        let withdrawn = {
            let mut inbox = self.lock();
            if inbox.shut || inbox.closing {
                return Err(LinkError::Offline);
            }
            if matches!(
                command,
                Command::StopAll(..) | Command::Exit(_, _, ExitChoice::StopAll, _)
            ) {
                let (writes, rest) = inbox.queue.drain(..).partition(Command::is_write);
                inbox.queue = rest;
                inbox.stops.push_back(command);
                writes
            } else if matches!(command, Command::Cancel) {
                // Esc can still retract an Enter waiting behind a slow query.
                let (confirms, rest) = inbox
                    .queue
                    .drain(..)
                    .partition(|queued| matches!(queued, Command::Confirm { .. }));
                inbox.queue = rest;
                inbox.queue.push_back(command);
                confirms
            } else {
                inbox.queue.push_back(command);
                VecDeque::new()
            }
        };
        self.wake.notify_one();
        withdrawn.into_iter().for_each(Command::withdraw);
        Ok(())
    }

    /// At most one command per turn, so every turn also reaches the poll and the lease.
    /// Waits up to `wait` only when nothing is queued. `None` ends the task.
    fn take(
        &self,
        wait: Duration,
        before_write: impl FnOnce() -> Result<Sync, LinkError>,
    ) -> Option<Turn> {
        let mut inbox = self.lock();
        if inbox.stops.is_empty() && inbox.queue.is_empty() && !inbox.closing {
            inbox = self
                .wake
                .wait_timeout(inbox, wait)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        if !inbox.closing
            && inbox.stops.is_empty()
            && inbox.queue.front().is_some_and(Command::is_write)
        {
            // Keep the write in the queue until fresh events have been drained.
            // Esc or a stop can still withdraw it during the read or a renewal.
            drop(inbox);
            if let Err(error) = before_write() {
                return Some(Turn::Failed(error));
            }
            inbox = self.lock();
        }
        if let Some(stop) = inbox.stops.pop_front() {
            return Some(Turn::Execute(stop));
        }
        (!inbox.closing).then(|| inbox.queue.pop_front().map_or(Turn::Poll, Turn::Execute))
    }

    fn close(&self) {
        self.lock().closing = true;
        self.wake.notify_one();
    }

    /// Do not replay writes if a later read restores access on the same stream.
    fn revoke(&self, access: LinkAccess) -> VecDeque<Command> {
        let mut inbox = self.lock();
        // Keep accepted full and scoped stops until dispatch. A temporary
        // downgrade must not discard them. The link rechecks before sending.
        let (refused, rest) = inbox.queue.drain(..).partition(|command| {
            command.denied(access)
                && !matches!(command, Command::Act(_, request, _) if request.action == ActionKind::Stop)
        });
        inbox.queue = rest;
        refused
    }

    /// Serialize revocation with admission under the same view lock as `request`.
    fn publish(&self, shared: &Mutex<View>, shown: &mut ForegroundFrame, next: View) {
        let mut view = shared.lock().unwrap_or_else(PoisonError::into_inner);
        let mut revoked = VecDeque::new();
        if let Ok(frame) = &next {
            if shown.access != frame.access && !frame.writable() {
                revoked = self.revoke(frame.access);
            }
            *shown = frame.clone();
        }
        *view = next;
        drop(view);
        for command in revoked {
            command.refuse(LinkError::ReadOnly);
        }
    }

    /// Take out the writes that were queued before the consent to them was void.
    fn drop_writes(&self) -> VecDeque<Command> {
        let mut inbox = self.lock();
        let (writes, rest) = inbox.queue.drain(..).partition(Command::is_write);
        inbox.queue = rest;
        writes
    }

    /// Refuse every later request and return the ones still waiting, to answer `Offline`.
    fn shut(&self) -> Vec<Command> {
        let mut inbox = self.lock();
        inbox.shut = true;
        let Inbox { stops, queue, .. } = &mut *inbox;
        stops.drain(..).chain(queue.drain(..)).collect()
    }
}

/// The loop publishes any frame change first and delivers the typed answer last.
struct Handled {
    error: Option<LinkError>,
    closes: bool,
    deliver: Box<dyn FnOnce()>,
}

fn answer<T: 'static>(reply: Reply<T>, result: Result<T, LinkError>) -> Handled {
    Handled {
        error: result.as_ref().err().copied(),
        closes: false,
        deliver: Box::new(move || drop(reply.send(result))),
    }
}

/// Only the dedicated entries may send these: an exit closes the watch once it completes,
/// and a full stop runs before the backlog. The test matches `EngineLink::act`'s full-stop
/// branch exactly, so a scoped stop stays an ordinary action.
fn dedicated(r: &ActionRequest) -> bool {
    r.action == ActionKind::ExitChoice
        || matches!(r.params, ActionParams::ExitChoice { .. })
        || matches!(&r.params, ActionParams::Stop { scope, .. } if scope == "all")
}

/// The snapshot, live confirmation and feedback observed at the same event cursor.
#[derive(Clone)]
pub struct ForegroundFrame {
    pub snapshot: Arc<Snapshot>,
    stream: StreamId,
    access: LinkAccess,
    input: InputFrame,
    challenge: Option<Arc<ConfirmChallenge>>,
    feedback: FeedbackLog,
}

impl ForegroundFrame {
    /// Use with `Context::from_frame` for input on this drawing. Holding the
    /// frame does not keep a previous subscription or permission alive.
    pub fn input(&self) -> &InputFrame {
        &self.input
    }

    /// A read-only handshake can still supply a visible snapshot.
    pub fn writable(&self) -> bool {
        self.input.writable()
    }

    /// The emergency stop can be available even when other controls are disabled.
    pub fn can_stop(&self) -> bool {
        self.input.can_stop()
    }

    /// Draw the dialog from this value. A row event can already have invalidated
    /// the challenge carried by an earlier action reply.
    pub fn challenge(&self) -> Option<&ConfirmChallenge> {
        self.challenge.as_deref()
    }

    pub fn feedback(&self) -> &[FeedbackUpdate] {
        &self.feedback.0
    }
}

/// The render thread reads just the newest snapshot. A suspended UI cannot build up a
/// backlog of stale frames. Dropping the handle ends the subscription and joins its task.
///
/// Requests run in order on the subscription task, one per turn and each followed by a
/// poll, so input cannot starve the lease or delay an emergency stop. Each receiver gets
/// the link's typed answer after any frame change it caused has been published. Every
/// accepted request is answered: one still queued when the watch goes offline, completes
/// its exit or is dropped gets `Offline` (an accepted stop is still sent on drop).
///
/// Except for an exit, `Offline` means that the request was not sent, and `NoAnswer` that it
/// was and may have been carried out. After `NoAnswer` the subscription goes on if it still
/// answers, writes queued behind the request get `Offline`, and a stop behind it is sent.
pub struct ForegroundWatch {
    latest: Arc<Mutex<View>>,
    mailbox: Arc<Mailbox>,
    clock: Clock,
    task: Option<JoinHandle<()>>,
}

impl ForegroundWatch {
    /// Open an existing human socket on the connection task before entering
    /// the terminal. Only the acknowledged lease on this socket is renewed.
    #[cfg(unix)]
    pub fn connect_socket(path: impl Into<std::path::PathBuf>) -> Result<Self, LinkError> {
        Self::over(orch_client::SocketClient::foreground(path))
    }

    /// Operate beside the terminal that already holds the foreground lease. This
    /// connection asks for none, so it neither renews one nor ends one when dropped.
    #[cfg(unix)]
    pub fn connect_beside(path: impl Into<std::path::PathBuf>) -> Result<Self, LinkError> {
        Self::over(orch_client::SocketClient::new(path))
    }

    #[cfg(unix)]
    fn over(client: orch_client::SocketClient) -> Result<Self, LinkError> {
        use orch_client::{SocketAccess, SocketClient};
        let mut link = EngineLink::new(client).with_access(|client| match client.access() {
            Some(SocketAccess::Operate) => LinkAccess::Operate {
                leased: client.has_lease(),
            },
            Some(SocketAccess::StopOnly) => LinkAccess::StopOnly,
            _ => LinkAccess::ReadOnly,
        });
        link.connect()?;
        link.watch_foreground(SocketClient::renew_lease)
    }

    /// Wake the subscription task without waiting for a redraw or the next poll.
    /// The receiver reports the engine's answer, not just that the request was queued.
    /// The stop runs next, before every queued request, and is still sent if the handle is
    /// dropped first. Writes queued before it are withdrawn unsent: `act` and
    /// `exit_choice` with `InvalidAction`, `confirm` with `NoConfirmation`.
    pub fn stop_all(&self, request_id: String) -> Result<mpsc::Receiver<Answer>, LinkError> {
        self.request(|reply| Command::StopAll(request_id, reply))
    }

    /// Release the subscription only once the engine has completed the explicit exit.
    /// StopAll takes the emergency queue but remains an explicit exit on the wire.
    /// Requests queued behind a completed exit get `Offline`.
    pub fn exit_choice(
        &self,
        request_id: String,
        choice: ExitChoice,
    ) -> Result<mpsc::Receiver<Answer>, LinkError> {
        let stream = self.latest_frame().map_err(|_| LinkError::Offline)?.stream;
        self.request(|reply| Command::Exit(stream, request_id, choice, reply))
    }

    /// `EngineLink::act` on the subscription task, with the same validation. An exit
    /// choice or a full stop is refused here with `InvalidAction` and never queued: use
    /// `exit_choice` and `stop_all`. A scoped stop is an ordinary action.
    pub fn act(&self, request: ActionRequest) -> Result<mpsc::Receiver<Answer>, LinkError> {
        if dedicated(&request) {
            return Err(LinkError::InvalidAction);
        }
        let stream = self.latest_frame().map_err(|_| LinkError::Offline)?.stream;
        self.request(|reply| Command::Act(stream, Box::new(request), reply))
    }

    /// Admit terminal input only against the exact frame used to draw it.
    /// Row versions and snapshot expectations still belong to the request.
    pub fn act_from_frame(
        &self,
        displayed: &ForegroundFrame,
        request: ActionRequest,
    ) -> Result<mpsc::Receiver<Answer>, LinkError> {
        if dedicated(&request) {
            return Err(LinkError::InvalidAction);
        }
        if !displayed.access.permits(request.action) {
            return Err(LinkError::ReadOnly);
        }
        self.request_from(Some(displayed), |reply| {
            Command::Act(displayed.stream.clone(), Box::new(request), reply)
        })
    }

    /// `EngineLink::act_on_diagnosis`, admitted like [`Self::act_from_frame`]. The link then
    /// checks the diagnosis against its own subscription, row version and hold.
    pub fn act_on_diagnosis(
        &self,
        frame: &ForegroundFrame,
        request_id: String,
        displayed: Arc<Diagnosis>,
        params: ActionParams,
    ) -> Result<mpsc::Receiver<Answer>, LinkError> {
        if !frame.access.permits(params.action()) {
            return Err(LinkError::ReadOnly);
        }
        self.request_from(Some(frame), |reply| Command::ActOnDiagnosis {
            displayed,
            request_id,
            params: Box::new(params),
            reply,
        })
    }

    /// `EngineLink::proof_open`, admitted like [`Self::act_from_frame`]. It opens nothing here.
    pub fn proof_open(
        &self,
        frame: &ForegroundFrame,
        request_id: String,
        state_dir: PathBuf,
        bundle: Box<ProofBundle>,
        artifact_id: String,
    ) -> Result<mpsc::Receiver<Result<ProofOpen, LinkError>>, LinkError> {
        if !frame.access.permits(ActionKind::ProofOpen) {
            return Err(LinkError::ReadOnly);
        }
        self.request_from(Some(frame), |reply| Command::ProofOpen {
            request_id,
            state_dir,
            bundle,
            artifact_id,
            reply,
        })
    }

    /// `EngineLink::confirm`: the displayed challenge, once, before `now` reaches its expiry.
    /// `now` is the session clock at this call. The time the request then waits in the queue
    /// is added before the check, so waiting never makes an expired challenge valid.
    pub fn confirm(
        &self,
        displayed_id: &str,
        request_id: String,
        now: f64,
    ) -> Result<mpsc::Receiver<Answer>, LinkError> {
        let displayed = self
            .latest_frame()
            .map_err(|_| LinkError::Offline)?
            .challenge
            .filter(|c| c.challenge_id == displayed_id);
        let queued = (self.clock)();
        self.request(|reply| Command::Confirm {
            displayed,
            request_id,
            now,
            queued,
            reply,
        })
    }

    /// Cancel the pending dialog and retract confirmations still in the queue.
    /// A confirmation already sent to the engine cannot be recalled.
    pub fn cancel(&self) -> Result<(), LinkError> {
        self.mailbox.submit(Command::Cancel)
    }

    /// `EngineLink::query`: one of the contract's read-only queries.
    pub fn query(
        &self,
        name: &str,
        args: Value,
    ) -> Result<mpsc::Receiver<Result<Value, LinkError>>, LinkError> {
        let name = name.to_owned();
        self.request(|reply| Command::Query(name, args, reply))
    }

    /// `EngineLink::autocomplete` for the text on the line.
    pub fn autocomplete(
        &self,
        prefix: &str,
    ) -> Result<mpsc::Receiver<Result<Completions, LinkError>>, LinkError> {
        let prefix = prefix.to_owned();
        self.request(|reply| Command::Autocomplete(prefix, reply))
    }

    /// `EngineLink::peek` with the caller's monotonic clock.
    pub fn peek(
        &self,
        card: &str,
        attempt: &str,
        now: Instant,
    ) -> Result<mpsc::Receiver<Result<LivePeek, LinkError>>, LinkError> {
        let (card, attempt) = (card.to_owned(), attempt.to_owned());
        self.request(|reply| Command::Peek {
            card,
            attempt,
            now,
            reply,
        })
    }

    /// `EngineLink::poll_peek`. The answer replaces `peek`.
    pub fn poll_peek(
        &self,
        peek: &LivePeek,
        now: Instant,
    ) -> Result<mpsc::Receiver<Result<LivePeek, LinkError>>, LinkError> {
        let peek = Box::new(peek.clone());
        self.request(|reply| Command::PollPeek(peek, now, reply))
    }

    /// `EngineLink::raw_log` for the attempt of `peek`.
    pub fn raw_log(
        &self,
        peek: &LivePeek,
        page: i64,
    ) -> Result<mpsc::Receiver<Result<RawLogPage, LinkError>>, LinkError> {
        let peek = Box::new(peek.clone());
        self.request(|reply| Command::RawLog(peek, page, reply))
    }

    /// `EngineLink::diagnosis` for the displayed row.
    pub fn diagnosis(
        &self,
        displayed: &TodoItem,
    ) -> Result<mpsc::Receiver<Result<Diagnosis, LinkError>>, LinkError> {
        let item = Box::new(displayed.clone());
        self.request(|reply| Command::Diagnosis(item, reply))
    }

    fn request<T>(
        &self,
        command: impl FnOnce(Reply<T>) -> Command,
    ) -> Result<mpsc::Receiver<Result<T, LinkError>>, LinkError> {
        self.request_from(None, command)
    }

    fn request_from<T>(
        &self,
        displayed: Option<&ForegroundFrame>,
        command: impl FnOnce(Reply<T>) -> Command,
    ) -> Result<mpsc::Receiver<Result<T, LinkError>>, LinkError> {
        let (reply, answer) = mpsc::channel();
        let command = command(reply);
        // Serialize admission with publication of a restricted frame and revocation
        // of older queued writes. No engine I/O takes place under either lock.
        let latest = self.latest.lock().map_err(|_| LinkError::Protocol)?;
        if let Some(shown) = displayed {
            let current = latest.as_ref().map_err(|_| LinkError::Offline)?;
            // Publication replaces the Arc even when a reconnect reuses the
            // sequence number. Accepted stops keep their normal queue policy.
            if !shown.can_stop() || !Arc::ptr_eq(&shown.snapshot, &current.snapshot) {
                return Err(LinkError::InvalidAction);
            }
        }
        if latest
            .as_ref()
            .is_ok_and(|frame| command.denied(frame.access))
        {
            drop(latest);
            command.refuse(LinkError::ReadOnly);
        } else {
            self.mailbox.submit(command)?;
        }
        Ok(answer)
    }

    pub fn latest(&self) -> Result<Arc<Snapshot>, LinkError> {
        self.latest_frame().map(|frame| frame.snapshot)
    }

    pub fn latest_frame(&self) -> View {
        let view = self.latest.lock().map_err(|_| LinkError::Protocol)?.clone();
        if view.is_ok() && self.task.as_ref().is_some_and(JoinHandle::is_finished) {
            return Err(LinkError::Offline);
        }
        view
    }
}

#[cfg(test)]
impl ForegroundWatch {
    /// A link that has published its loss, and answers the request that met it only once the
    /// owner drops the link: the latest moment at which that answer can come.
    pub(crate) fn lost_before(answer: impl FnOnce() + Send + 'static) -> Self {
        let mailbox = Arc::new(Mailbox::default());
        let inbox = Arc::clone(&mailbox);
        let task = thread::spawn(move || {
            let mut state = inbox.lock();
            while !state.closing {
                state = inbox.wake.wait(state).unwrap();
            }
            drop(state);
            answer();
        });
        Self {
            latest: Arc::new(Mutex::new(Err(LinkError::Offline))),
            mailbox,
            clock: Arc::new(Tick::now),
            task: Some(task),
        }
    }
}

impl Drop for ForegroundWatch {
    fn drop(&mut self) {
        self.mailbox.close();
        if let Some(task) = self.task.take() {
            let _ = task.join();
        }
    }
}

impl<C: EngineClient + Send + 'static> EngineLink<C> {
    fn frame(&self) -> View {
        let (access, grant) = self.access_grant();
        Ok(ForegroundFrame {
            snapshot: Arc::new(self.snapshot().ok_or(LinkError::Offline)?.clone()),
            stream: self.state.as_ref().ok_or(LinkError::Offline)?.stream_id(),
            access,
            challenge: self.pending_for(&grant).map(|p| Arc::clone(&p.challenge)),
            input: self.input_for(access, grant, None),
            feedback: self.feedback.clone(),
        })
    }

    fn on_stream(&self, stream: &StreamId) -> bool {
        self.state.as_ref().is_some_and(|s| s.on_stream(stream))
    }

    /// A reconnect, a dialog change or an acknowledged receipt needs a new frame
    /// even when the cursor stays the same.
    fn unchanged(&self, shown: &ForegroundFrame) -> bool {
        let (access, grant) = self.access_grant();
        let same_challenge = match (self.pending_for(&grant), &shown.challenge) {
            (Some(pending), Some(displayed)) => Arc::ptr_eq(&pending.challenge, displayed),
            (None, None) => true,
            _ => false,
        };
        same_challenge
            && access == shown.access
            && shown.input.same_grant(&grant)
            && self.on_stream(&shown.stream)
            && self.snapshot().is_some_and(|s| s.seq == shown.snapshot.seq)
            && Arc::ptr_eq(&self.feedback.0, &shown.feedback.0)
    }

    fn handle(&mut self, command: Command, clock: &dyn Fn() -> Tick) -> Handled {
        match command {
            Command::StopAll(id, reply) => answer(reply, self.stop_all(id)),
            Command::Exit(stream, id, choice, reply) => {
                // Like the emergency stop, StopAll has no row target. The session
                // action checks current access and takes the new snapshot sequence.
                if choice != ExitChoice::StopAll && !self.on_stream(&stream) {
                    return answer(reply, Err(LinkError::InvalidAction));
                }
                let result = self.exit_choice(id, choice);
                let closes = matches!(&result, Ok(r) if r.status == ActionStatus::Done);
                Handled {
                    closes,
                    ..answer(reply, result)
                }
            }
            Command::Act(stream, request, reply) => {
                if !self.on_stream(&stream) {
                    return answer(reply, Err(LinkError::InvalidAction));
                }
                answer(reply, self.act(&request))
            }
            Command::ActOnDiagnosis {
                displayed,
                request_id,
                params,
                reply,
            } => answer(
                reply,
                self.act_on_diagnosis(request_id, &displayed, *params),
            ),
            Command::ProofOpen {
                request_id,
                state_dir,
                bundle,
                artifact_id,
                reply,
            } => answer(
                reply,
                self.proof_open(request_id, &state_dir, &bundle, &artifact_id),
            ),
            Command::Confirm {
                displayed,
                request_id,
                now,
                queued,
                reply,
            } => {
                // A reused challenge ID after cancel or reconnect is a new decision.
                let Some(challenge) = displayed.filter(|c| {
                    self.pending
                        .as_ref()
                        .is_some_and(|(_, p)| Arc::ptr_eq(c, &p.challenge))
                }) else {
                    return answer(reply, Err(LinkError::NoConfirmation));
                };
                // `since` never runs backwards, so the queue can only bring expiry closer.
                let now = now + clock().since(queued).as_secs_f64();
                answer(
                    reply,
                    self.confirm(&challenge.challenge_id, request_id, now),
                )
            }
            Command::Cancel => {
                self.cancel();
                Handled {
                    error: None,
                    closes: false,
                    deliver: Box::new(|| ()),
                }
            }
            Command::Query(name, args, reply) => answer(reply, self.query(&name, &args)),
            Command::Autocomplete(prefix, reply) => answer(reply, self.autocomplete(&prefix)),
            Command::Peek {
                card,
                attempt,
                now,
                reply,
            } => answer(reply, self.peek(&card, &attempt, now)),
            Command::PollPeek(mut peek, now, reply) => {
                let polled = self.poll_peek(&mut peek, now);
                answer(reply, polled.map(|_| *peek))
            }
            Command::RawLog(peek, page, reply) => answer(reply, self.raw_log(&peek, page)),
            Command::Diagnosis(item, reply) => answer(reply, self.diagnosis(&item)),
        }
    }

    /// Start immediately after connecting. Pass the transport's bounded lease renewal
    /// operation. Use `with_access` to distinguish an observer from a lease holder.
    pub fn watch_foreground(
        self,
        renew: impl FnMut(&mut C) -> Result<(), ClientError> + Send + 'static,
    ) -> Result<ForegroundWatch, LinkError> {
        self.watch_with_clock(renew, Tick::now)
    }

    fn watch_with_clock(
        mut self,
        mut renew: impl FnMut(&mut C) -> Result<(), ClientError> + Send + 'static,
        clock: impl Fn() -> Tick + Send + std::marker::Sync + 'static,
    ) -> Result<ForegroundWatch, LinkError> {
        if self.challenge().is_some() {
            return Err(LinkError::InvalidAction);
        }
        let mut shown = self.frame()?;
        let latest = Arc::new(Mutex::new(Ok(shown.clone())));
        let shared = Arc::clone(&latest);
        let mailbox = Arc::new(Mailbox::default());
        let inbox = Arc::clone(&mailbox);
        let clock: Clock = Arc::new(clock);
        let tick = Arc::clone(&clock);
        let mut lease = Lease::new(&self, clock());
        let task = thread::Builder::new()
            .name("orch-home".into())
            .spawn(move || {
                let clock = &*tick;
                // The next poll can restore access on the same stream and cursor.
                // Retire queued writes as soon as a preflight or command loses it.
                let restrict = |link: &Self, shown: &mut ForegroundFrame| {
                    let access = link.access();
                    if access != shown.access
                        && !matches!(access, LinkAccess::Operate { .. })
                        && link.snapshot().is_some()
                    {
                        inbox.publish(&shared, shown, link.frame());
                    }
                };
                while let Some(turn) = inbox.take(lease.wait(clock()), || {
                    let update = lease.step(&mut self, &mut renew, clock)?;
                    restrict(&self, &mut shown);
                    Ok(update)
                }) {
                    let mut acts = false;
                    let (error, closes, deliver) = match turn {
                        Turn::Execute(command) => {
                            acts = command.is_write() || matches!(command, Command::StopAll(..));
                            let h = self.handle(command, clock);
                            if !h.closes {
                                restrict(&self, &mut shown);
                            }
                            (h.error, h.closes, Some(h.deliver))
                        }
                        Turn::Failed(error) => {
                            self.disconnect();
                            (Some(error), false, None)
                        }
                        Turn::Poll => (None, false, None),
                    };
                    // No final poll or heartbeat on a relinquished subscription. Otherwise
                    // poll even after a command so repeated input cannot starve the lease.
                    let unanswered = error == Some(LinkError::NoAnswer)
                        || acts && error == Some(LinkError::Late);
                    let next = if closes {
                        Some(Err(LinkError::Offline))
                    } else if let Some(e) = error
                        && self.snapshot().is_none()
                    {
                        Some(Err(e))
                    } else {
                        match lease.step(&mut self, &mut renew, clock) {
                            Ok(_) if self.unchanged(&shown) => None,
                            Ok(_) => Some(self.frame()),
                            Err(e) => Some(Err(e)),
                        }
                    };
                    let last = matches!(next, Some(Err(_)));
                    // Refuse later requests before this answer arrives. Answer the ones
                    // already accepted behind it explicitly, never by a dropped channel.
                    let behind = if last { inbox.shut() } else { Vec::new() };
                    if let Some(next) = next {
                        inbox.publish(&shared, &mut shown, next);
                    }
                    for command in behind {
                        command.refuse(LinkError::Offline);
                    }
                    if unanswered {
                        // As after a loss, but a stop that waits goes out on the next turn.
                        for command in inbox.drop_writes() {
                            command.refuse(LinkError::Offline);
                        }
                    }
                    if let Some(deliver) = deliver {
                        deliver();
                    }
                    if last {
                        break;
                    }
                }
                for command in inbox.shut() {
                    command.refuse(LinkError::Offline);
                }
            })
            .map_err(|_| LinkError::Offline)?;
        Ok(ForegroundWatch {
            latest,
            mailbox,
            clock,
            task: Some(task),
        })
    }
}

#[derive(Clone, Copy)]
struct Tick(Instant, SystemTime);

impl Tick {
    fn now() -> Self {
        Self(Instant::now(), SystemTime::now())
    }

    fn since(self, last: Self) -> Duration {
        // Monotonic time can stop during suspend. A forward wall-clock jump may
        // force a new handshake, but a rollback must never extend the lease.
        self.0
            .saturating_duration_since(last.0)
            .max(self.1.duration_since(last.1).unwrap_or_default())
    }

    #[cfg(test)]
    fn after(self, elapsed: Duration) -> Self {
        Self(self.0 + elapsed, self.1 + elapsed)
    }
}

struct Lease {
    last: Tick,
    held: bool,
}

impl Lease {
    fn new<C: EngineClient>(link: &EngineLink<C>, now: Tick) -> Self {
        Self {
            last: now,
            held: Self::held(link),
        }
    }

    // Renew the lease this connection acknowledged (§22.3, §27.6), never the
    // snapshot's: that one describes any terminal and predates the acknowledgement
    // until the feed reports it. The engine answers a renewal it does not owe with
    // an error, which ends this connection.
    fn held<C: EngineClient>(link: &EngineLink<C>) -> bool {
        matches!(link.access(), LinkAccess::Operate { leased: true })
            && link.snapshot().is_some_and(|s| {
                s.modes.run_mode == RunMode::Foreground
                    // A full stop suspends work, not the connection awaiting
                    // human approval to resume it (§19.4, §27.6).
                    && s.engine.state != EngineState::Offline
            })
    }

    fn wait(&self, now: Tick) -> Duration {
        if self.held {
            RENEW_EVERY.saturating_sub(now.since(self.last)).min(POLL)
        } else {
            POLL
        }
    }

    fn step<C: EngineClient>(
        &mut self,
        link: &mut EngineLink<C>,
        renew: &mut impl FnMut(&mut C) -> Result<(), ClientError>,
        clock: impl Fn() -> Tick,
    ) -> Result<Sync, LinkError> {
        let update = link.poll()?;
        let now = clock();
        // Refreshing a snapshot or toggling the mode is not a lease acknowledgement.
        self.held = Self::held(link);
        if self.held {
            let elapsed = now.since(self.last);
            if elapsed >= LOST {
                link.disconnect();
                return Err(LinkError::Offline);
            }
            if elapsed >= RENEW_EVERY {
                let response = renew(&mut link.client);
                link.receive(response)?;
                self.last = now;
            }
        }
        Ok(update)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ScreenState;
    use orch_contract::LeaseState;
    use orch_mock::MockEngine;
    use std::cell::Cell;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

    fn connected() -> EngineLink<MockEngine> {
        let mut link = EngineLink::new(MockEngine::load("home_quota_levels").unwrap());
        link.connect().unwrap();
        link
    }

    #[test]
    fn only_a_completed_exit_closes_the_watch_before_answering() {
        use serde_json::json;
        let snapshot = MockEngine::load("exit_foreground_busy")
            .unwrap()
            .scenario_start();
        for status in [
            ActionStatus::Rejected,
            ActionStatus::Stale,
            ActionStatus::Accepted,
        ] {
            let data = json!({
                "about":"Only the second exit completes", "snapshot":snapshot,
                "responses":[
                    {"match":{"action":"exit_choice","params":{"choice":"pause"}},
                     "response":{"request_id":"","status":status}},
                    {"match":{"action":"exit_choice","params":{"choice":"background"}},
                     "response":{"request_id":"","status":"done"}}
                ]
            });
            let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
            link.connect().unwrap();
            let now = Tick::now();
            let watch = link
                .watch_with_clock(|_| panic!("unexpected renewal"), move || now)
                .unwrap();
            let exit = |id: &str, choice| {
                watch
                    .exit_choice(id.into(), choice)
                    .unwrap()
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap()
                    .unwrap()
                    .status
            };
            assert_eq!(exit("first", ExitChoice::Pause), status);
            assert!(watch.latest().is_ok());
            assert_eq!(exit("second", ExitChoice::Background), ActionStatus::Done);
            assert_eq!(watch.latest().unwrap_err(), LinkError::Offline);
            assert_eq!(
                watch.stop_all("late".into()).unwrap_err(),
                LinkError::Offline
            );
        }
    }

    // A bound on a missing answer, not a delay: every answer awaited here is already due.
    const LIMIT: Duration = Duration::from_secs(3);

    // Records action request ids, `?query` names and renewals in order. Holds the n-th
    // recorded call until the test releases it.
    struct Gated {
        mock: MockEngine,
        sent: Arc<Mutex<Vec<String>>>,
        hold: Option<(usize, mpsc::Sender<()>, mpsc::Receiver<()>)>,
    }

    impl Gated {
        fn record(&mut self, entry: String) {
            let n = {
                let mut sent = self.sent.lock().unwrap();
                sent.push(entry);
                sent.len()
            };
            if self.hold.as_ref().is_some_and(|(at, ..)| *at == n)
                && let Some((_, entered, release)) = self.hold.take()
            {
                entered.send(()).unwrap();
                release.recv_timeout(LIMIT).unwrap();
            }
        }
    }

    struct Rig {
        link: EngineLink<Gated>,
        sent: Arc<Mutex<Vec<String>>>,
        entered: mpsc::Receiver<()>,
        release: mpsc::Sender<()>,
    }

    impl Rig {
        fn new(mock: MockEngine, hold_at: usize) -> Self {
            let (entered_tx, entered) = mpsc::channel();
            let (release, gate) = mpsc::channel();
            let sent = Arc::new(Mutex::new(Vec::new()));
            let mut link = EngineLink::new(Gated {
                mock,
                sent: Arc::clone(&sent),
                hold: Some((hold_at, entered_tx, gate)),
            });
            link.connect().unwrap();
            Self {
                link,
                sent,
                entered,
                release,
            }
        }
    }

    impl EngineClient for Gated {
        fn hello(&mut self) -> Result<String, ClientError> {
            self.mock.hello()
        }
        fn snapshot(&mut self) -> Result<Snapshot, ClientError> {
            self.mock.snapshot()
        }
        fn events(&mut self, seq: i64) -> Result<Vec<orch_contract::UxEvent>, ClientError> {
            self.mock.events(seq)
        }
        fn act(&mut self, r: &ActionRequest) -> Result<ActionResponse, ClientError> {
            self.record(r.request_id.clone());
            self.mock.act(r)
        }
        fn query(&mut self, name: &str, args: &Value) -> Result<Value, ClientError> {
            self.record(format!("?{name}"));
            self.mock.query(name, args)
        }
    }

    /// A test clock that moves only when the test says so.
    fn manual_clock() -> (
        Arc<AtomicU64>,
        impl Fn() -> Tick + Send + std::marker::Sync + 'static,
    ) {
        let start = Tick::now();
        let millis = Arc::new(AtomicU64::new(0));
        let read = Arc::clone(&millis);
        (millis, move || {
            start.after(Duration::from_millis(read.load(Ordering::SeqCst)))
        })
    }

    #[test]
    fn closing_sends_an_accepted_stop_and_refuses_the_rest() {
        let rig = Rig::new(MockEngine::load("home_quota_levels").unwrap(), 1);
        let now = Tick::now();
        let watch = rig
            .link
            .watch_with_clock(|_| panic!("unexpected renewal"), move || now)
            .unwrap();
        let held = watch.stop_all("held".into()).unwrap();
        rig.entered.recv_timeout(LIMIT).unwrap();
        let reads: Vec<_> = (0..8)
            .map(|_| watch.query("settings", Value::Null).unwrap())
            .collect();
        let exit = watch
            .exit_choice("exit".into(), ExitChoice::Background)
            .unwrap();
        let stop = watch.stop_all("last".into()).unwrap();
        // The handle closes before the call in flight returns, as when it drops then.
        watch.mailbox.close();
        rig.release.send(()).unwrap();
        drop(watch);
        for reply in [held, stop] {
            let reply = reply.recv_timeout(LIMIT).unwrap().unwrap();
            assert_eq!(reply.status, ActionStatus::Rejected);
        }
        assert_eq!(
            exit.recv_timeout(LIMIT).unwrap().unwrap_err(),
            LinkError::InvalidAction
        );
        for read in reads {
            assert_eq!(read.recv_timeout(LIMIT).unwrap(), Err(LinkError::Offline));
        }
        assert_eq!(*rig.sent.lock().unwrap(), ["held", "last"]);
    }

    #[test]
    fn a_backlog_delays_neither_a_stop_nor_the_lease_renewal() {
        let rig = Rig::new(MockEngine::load("home_quota_levels").unwrap(), 1);
        let (millis, clock) = manual_clock();
        let log = Arc::clone(&rig.sent);
        let watch = rig
            .link
            .watch_with_clock(
                move |_| {
                    log.lock().unwrap().push("renew".into());
                    Ok(())
                },
                clock,
            )
            .unwrap();
        let first = watch.query("settings", Value::Null).unwrap();
        rig.entered.recv_timeout(LIMIT).unwrap();
        millis.store(RENEW_EVERY.as_millis() as u64, Ordering::SeqCst);
        let reads: Vec<_> = (0..32)
            .map(|_| watch.query("settings", Value::Null).unwrap())
            .collect();
        let stop = watch.stop_all("stop".into()).unwrap();
        rig.release.send(()).unwrap();
        assert!(stop.recv_timeout(LIMIT).unwrap().is_ok());
        // The scenario has no such query; each read is still answered, not dropped.
        for read in std::iter::once(first).chain(reads) {
            assert_eq!(
                read.recv_timeout(LIMIT).unwrap(),
                Err(LinkError::UnknownQuery)
            );
        }
        let sent = rig.sent.lock().unwrap().clone();
        assert_eq!(sent[..3], ["?settings", "renew", "stop"]);
        assert_eq!(sent[3..], vec!["?settings".to_owned(); 32]);
        assert!(watch.latest().is_ok());
    }

    fn resume_request(s: &Snapshot) -> ActionRequest {
        let row = &s.todo.decide_now[0];
        ActionRequest {
            request_id: "req-1".into(),
            action: ActionKind::Resume,
            item_id: Some(row.item_id.clone()),
            target: row.target.clone(),
            params: ActionParams::Resume {
                scope: "all".into(),
                target: None,
            },
            expect: orch_contract::Expect {
                snapshot_seq: Some(s.seq),
                item_version: Some(row.version),
                blueprint: None,
                merge_id: None,
            },
        }
    }

    fn request_resume(watch: &ForegroundWatch) -> ConfirmChallenge {
        let resume = resume_request(&watch.latest().unwrap());
        let reply = watch.act(resume).unwrap().recv_timeout(LIMIT).unwrap();
        reply.unwrap().challenge.unwrap()
    }

    #[test]
    fn a_queued_enter_requires_both_a_fresh_poll_and_the_exact_dialog() {
        for changed in [true, false] {
            let path = orch_mock::scenario_dir().join("confirm_modal_human_only.json");
            let mut data: Value =
                serde_json::from_reader(std::fs::File::open(path).unwrap()).unwrap();
            if changed {
                data["responses"][0]["events"] = serde_json::json!([
                    {"kind":"todo_removed", "item_id":"resume_all:all"}
                ]);
            }
            let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
            link.connect().unwrap();
            let request = resume_request(link.snapshot().unwrap());
            link.act(&request).unwrap();
            let mut shown = link.frame().unwrap().challenge.unwrap();
            if !changed {
                // An older dialog can share every field, including its id.
                shown = Arc::new((*shown).clone());
            }
            let inbox = Mailbox::default();
            let (reply, answer) = mpsc::channel();
            let tick = Tick::now();
            inbox
                .submit(Command::Confirm {
                    displayed: Some(shown),
                    request_id: "old-enter".into(),
                    now: link.client_mut().now(),
                    queued: tick,
                    reply,
                })
                .unwrap();
            let Some(Turn::Execute(command)) = inbox.take(Duration::ZERO, || link.poll()) else {
                panic!("expected a queued confirmation");
            };
            (link.handle(command, &|| tick).deliver)();
            assert_eq!(answer.try_recv().unwrap(), Err(LinkError::NoConfirmation));
            assert_eq!(link.challenge().is_none(), changed);
            assert_eq!(link.client_mut().requests(), &[request]);
        }
    }

    #[test]
    fn a_stop_runs_before_even_the_next_writes_preflight() {
        let inbox = Mailbox::default();
        let stream = connected().frame().unwrap().stream;
        let (reply, _answer) = mpsc::channel();
        inbox
            .submit(Command::StopAll("stop".into(), reply.clone()))
            .unwrap();
        inbox
            .submit(Command::Exit(
                stream,
                "exit".into(),
                ExitChoice::Background,
                reply,
            ))
            .unwrap();
        assert!(matches!(
            inbox.take(Duration::ZERO, || panic!("stop must precede preflight")),
            Some(Turn::Execute(Command::StopAll(..)))
        ));
    }

    #[test]
    fn a_lease_change_at_dispatch_retires_the_confirmation() {
        thread_local! {
            static LEASED: Cell<bool> = const { Cell::new(true) };
            static RELEASE_AFTER_READ: Cell<bool> = const { Cell::new(false) };
        }
        let mock = MockEngine::load("confirm_modal_human_only").unwrap();
        let mut link = EngineLink::new(mock).with_access(|_| {
            let leased = LEASED.get();
            if RELEASE_AFTER_READ.take() {
                LEASED.set(false);
            }
            LinkAccess::Operate { leased }
        });
        link.connect().unwrap();
        let request = resume_request(link.snapshot().unwrap());
        let id = link.act(&request).unwrap().challenge.unwrap().challenge_id;
        let now = link.client_mut().now();

        // Both observations allow writes, but the second belongs to a new grant.
        RELEASE_AFTER_READ.set(true);
        let result = link.confirm(&id, "old".into(), now);
        assert_eq!(link.client_mut().requests(), std::slice::from_ref(&request));
        assert_eq!(result, Err(LinkError::NoConfirmation));
        assert!(link.challenge().is_none());
    }

    #[test]
    fn observing_a_downgrade_retires_the_dialog_even_when_access_returns_before_poll() {
        const WRITE: LinkAccess = LinkAccess::Operate { leased: true };
        thread_local! {
            static ACCESS: std::cell::Cell<LinkAccess> = const { std::cell::Cell::new(WRITE) };
        }
        let path = orch_mock::scenario_dir().join("confirm_modal_human_only.json");
        let mut data: Value = serde_json::from_reader(std::fs::File::open(path).unwrap()).unwrap();
        let mut fresh = data["responses"][0].clone();
        fresh["response"]["challenge"]["challenge_id"] = "fresh-challenge".into();
        data["responses"].as_array_mut().unwrap().push(fresh);
        for restricted in [LinkAccess::ReadOnly, LinkAccess::StopOnly] {
            let mock = MockEngine::from_json(&data.to_string()).unwrap();
            let mut link = EngineLink::new(mock).with_access(|_| ACCESS.get());
            link.connect().unwrap();
            let mut request = resume_request(link.snapshot().unwrap());
            let id = link.act(&request).unwrap().challenge.unwrap().challenge_id;
            let shown = link.frame().unwrap();
            let now = link.client_mut().now();
            assert!(shown.challenge().is_some() && link.unchanged(&shown));

            // Only the screen reads the new permission. No event or reconnect intervenes.
            ACCESS.set(restricted);
            let limited = link.frame().unwrap();
            ACCESS.set(WRITE);
            assert_eq!(
                link.confirm(&id, "old".into(), now),
                Err(LinkError::NoConfirmation)
            );
            assert_eq!(link.client_mut().requests(), std::slice::from_ref(&request));
            assert!(limited.challenge().is_none() && link.challenge().is_none());
            assert!(!link.unchanged(&shown));
            assert!(link.frame().unwrap().challenge().is_none());

            request.request_id = "fresh".into();
            let fresh = link.act(&request).unwrap().challenge.unwrap();
            let reply = link
                .confirm(&fresh.challenge_id, "new".into(), now)
                .unwrap();
            assert_eq!(reply.status, ActionStatus::Done);
        }
    }

    #[test]
    fn a_permission_change_alone_requires_a_new_frame() {
        let link = connected();
        let frame = link.frame().unwrap();
        assert!(link.unchanged(&frame));
        let restricted = link.with_access(|_| LinkAccess::StopOnly);
        assert!(!restricted.unchanged(&frame));
        assert!(!restricted.writable() && restricted.can_stop());
    }

    #[test]
    fn stopped_foreground_renews_while_resume_waits_for_human_confirmation() {
        for state in [EngineState::Paused, EngineState::Stopped] {
            check_stopped_renewal(state);
        }
    }

    fn check_stopped_renewal(state: EngineState) {
        let mock = MockEngine::load("confirm_modal_human_only").unwrap();
        let now = mock.now();
        let mut link = EngineLink::new(mock);
        link.connect().unwrap();
        assert_eq!(link.snapshot().unwrap().engine.state, EngineState::Paused);
        if state == EngineState::Stopped {
            let mut stopped = link.snapshot().unwrap().clone();
            stopped.engine.state = state;
            link.state = Some(ScreenState::new(stopped));
        }
        let (millis, clock) = manual_clock();
        let elapsed = Arc::clone(&millis);
        let (tx, renewals) = mpsc::channel();
        let watch = link
            .watch_with_clock(
                move |_| {
                    tx.send(elapsed.load(Ordering::SeqCst)).unwrap();
                    Ok(())
                },
                clock,
            )
            .unwrap();
        let challenge = request_resume(&watch);
        assert!(challenge.human_only);
        // No input or confirmation. A read-only barrier drives an iteration
        // at each clock boundary without waiting for the wall clock.
        for ms in [4_999, 5_000, 10_000, 15_000, 17_000] {
            millis.store(ms, Ordering::SeqCst);
            let _ = watch
                .query("settings", Value::Null)
                .unwrap()
                .recv_timeout(LIMIT)
                .unwrap();
            let frame = watch.latest_frame().unwrap();
            assert_eq!(frame.snapshot.engine.state, state);
            assert_eq!(frame.snapshot.engine.lease, LeaseState::Held);
            assert_eq!(frame.challenge(), Some(&challenge));
        }
        assert_eq!(
            renewals.try_iter().collect::<Vec<_>>(),
            [5_000, 10_000, 15_000]
        );
        let reply = watch
            .confirm(&challenge.challenge_id, "after-idle".into(), now + 17.0)
            .unwrap()
            .recv_timeout(LIMIT)
            .unwrap()
            .unwrap();
        assert_eq!(reply.status, ActionStatus::Done);
        assert!(watch.latest_frame().unwrap().challenge().is_none());
    }

    #[test]
    fn waiting_in_the_queue_never_extends_a_confirmation() {
        for waited in [false, true] {
            let mut rig = Rig::new(MockEngine::load("confirm_modal_human_only").unwrap(), 2);
            let (millis, clock) = manual_clock();
            let now = rig.link.client_mut().mock.now();
            let watch = rig.link.watch_with_clock(|_| Ok(()), clock).unwrap();
            let challenge = request_resume(&watch);
            assert!(now + 1.0 < challenge.expires_at);
            let in_flight = watch.query("settings", Value::Null).unwrap();
            rig.entered.recv_timeout(LIMIT).unwrap();
            // Valid by one second when it was requested.
            let confirm = watch
                .confirm(
                    &challenge.challenge_id,
                    "c1".into(),
                    challenge.expires_at - 1.0,
                )
                .unwrap();
            if waited {
                millis.store(1_000, Ordering::SeqCst);
            }
            rig.release.send(()).unwrap();
            assert!(in_flight.recv_timeout(LIMIT).unwrap().is_err());
            let confirm = confirm.recv_timeout(LIMIT).unwrap();
            let sent = rig.sent.lock().unwrap().clone();
            if waited {
                assert_eq!(confirm.unwrap_err(), LinkError::Expired);
                assert_eq!(sent, ["req-1", "?settings"]);
            } else {
                assert_eq!(confirm.unwrap().status, ActionStatus::Done);
                assert_eq!(sent, ["req-1", "?settings", "c1"]);
            }
        }
    }

    #[test]
    fn renewal_deadlines_do_not_drift_with_polling_or_replay_after_sleep() {
        let mut link = connected();
        let start = Tick::now();
        let mut lease = Lease::new(&link, start);
        assert_eq!(
            lease.wait(start.after(Duration::from_millis(4_975))),
            Duration::from_millis(25)
        );
        let calls = Cell::new(0u32);
        for (millis, expected) in [
            (0, 0),
            (4999, 0),
            (5000, 1),
            (9999, 1),
            (10000, 2),
            (24999, 3),
            (39999, 3),
        ] {
            let result = lease.step(
                &mut link,
                &mut |_| {
                    calls.set(calls.get() + 1);
                    Ok(())
                },
                || start.after(Duration::from_millis(millis)),
            );
            assert_eq!(calls.get(), expected);
            if millis == 39_999 {
                assert_eq!(result, Err(LinkError::Offline));
                assert!(link.snapshot().is_none());
            } else {
                assert_eq!(result, Ok(Sync::Events(0)));
            }
        }
    }

    #[test]
    fn a_held_lease_in_the_snapshot_does_not_belong_to_an_observer() {
        let start = Tick::now();
        for mut link in [
            connected().with_access(|_| LinkAccess::ReadOnly),
            connected().with_access(|_| LinkAccess::StopOnly),
            connected().with_access(|_| LinkAccess::Operate { leased: false }),
        ] {
            assert_eq!(link.snapshot().unwrap().engine.lease, LeaseState::Held);
            let mut lease = Lease::new(&link, start);
            assert!(!lease.held);
            assert_eq!(
                lease.step(
                    &mut link,
                    &mut |_| panic!("observer renewed a lease"),
                    || start.after(LOST)
                ),
                Ok(Sync::Events(0))
            );
            assert!(link.snapshot().is_some());
        }
    }

    #[test]
    fn the_lease_this_connection_holds_is_renewed_before_the_feed_shows_it() {
        // The first snapshot is read before the subscription takes the lease, and a long
        // engine step can delay the event that reports it.
        for shown in [LeaseState::NotUsed, LeaseState::Released, LeaseState::Lost] {
            let mut link = connected();
            let mut s = link.snapshot().unwrap().clone();
            s.engine.lease = shown;
            link.state = Some(ScreenState::new(s));
            let start = Tick::now();
            let mut lease = Lease::new(&link, start);
            assert!(lease.held);
            let calls = Cell::new(0u32);
            assert_eq!(
                lease.step(
                    &mut link,
                    &mut |_| {
                        calls.set(calls.get() + 1);
                        Ok(())
                    },
                    || start.after(RENEW_EVERY)
                ),
                Ok(Sync::Events(0))
            );
            assert_eq!(calls.get(), 1);
            // A renewal the engine does not owe ends the connection instead of keeping it.
            assert_eq!(
                lease.step(
                    &mut link,
                    &mut |_| Err(ClientError::Protocol("conflict".into())),
                    || start.after(RENEW_EVERY * 2)
                ),
                Err(LinkError::Protocol)
            );
            assert!(link.snapshot().is_none());
        }
    }

    #[test]
    fn no_renewal_in_unattended_mode_offline_or_incompatible_version() {
        for condition in ["unattended", "wrong-version", "offline"] {
            let mut link = connected();
            let start = Tick::now();
            let mut lease = Lease::new(&link, start);
            let mut s = link.snapshot().unwrap().clone();
            match condition {
                "unattended" => s.modes.run_mode = RunMode::Unattended,
                "wrong-version" => link.compatible = false,
                _ => s.engine.state = EngineState::Offline,
            }
            link.state = Some(ScreenState::new(s));
            lease
                .step(&mut link, &mut |_| panic!("unexpected renewal"), || {
                    start.after(RENEW_EVERY)
                })
                .unwrap();
            assert!(!lease.held);
        }
    }

    #[test]
    fn a_stopped_snapshot_cannot_revive_an_expired_or_disconnected_lease() {
        for disconnected in [false, true] {
            let mut link = connected();
            let mut stopped = link.snapshot().unwrap().clone();
            stopped.engine.state = EngineState::Stopped;
            link.state = Some(ScreenState::new(stopped));
            let start = Tick::now();
            let mut lease = Lease::new(&link, start);
            assert!(lease.held);
            if disconnected {
                link.disconnect();
            }
            assert_eq!(
                lease.step(&mut link, &mut |_| panic!("late renewal"), || {
                    start.after(if disconnected { RENEW_EVERY } else { LOST })
                }),
                Err(LinkError::Offline)
            );
            assert!(link.snapshot().is_none());
        }
    }

    #[test]
    fn clock_changes_cannot_keep_an_expired_subscription_alive() {
        let start = Tick::now();
        for now in [
            Tick(start.0, start.1 + LOST),
            Tick(start.0 + LOST, start.1 - RENEW_EVERY),
        ] {
            let mut link = connected();
            let mut lease = Lease::new(&link, start);
            assert_eq!(
                lease.step(&mut link, &mut |_| panic!("late renewal"), || now),
                Err(LinkError::Offline)
            );
            assert!(link.snapshot().is_none());
        }
    }

    #[test]
    fn returning_to_held_does_not_reset_the_last_renewal() {
        let mut link = connected();
        let start = Tick::now();
        let mut lease = Lease::new(&link, start);
        let held = link.snapshot().unwrap().clone();
        let mut unattended = held.clone();
        unattended.modes.run_mode = RunMode::Unattended;
        link.state = Some(ScreenState::new(unattended));
        lease
            .step(&mut link, &mut |_| panic!("unattended"), || {
                start.after(RENEW_EVERY)
            })
            .unwrap();
        link.state = Some(ScreenState::new(held));
        assert_eq!(
            lease.step(&mut link, &mut |_| panic!("late renewal"), || start
                .after(LOST)),
            Err(LinkError::Offline)
        );
    }

    #[test]
    fn each_frame_keeps_feedback_at_its_own_cursor() {
        let mut snapshot = MockEngine::load("s3_arena").unwrap().scenario_start();
        snapshot.phase0.clear();
        snapshot.goals[0].phase = orch_contract::GoalPhase::Running;
        let data = serde_json::json!({
            "about":"A receipt between frames", "snapshot":snapshot,
            "script":[{"after_s":1.0, "event":{"kind":"receipt", "goal_id":"G1",
                "receipt_id":"F1", "state":"applied", "affected_cards":["C00001"],
                "message":{"key":"action.feedback_submit.label"}}}]
        });
        let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
        link.connect().unwrap();
        let before = link.frame().unwrap();
        link.client_mut().play_to_end().unwrap();
        assert_eq!(link.poll(), Ok(Sync::Events(1)));
        let watch = link.watch_foreground(|_| Ok(())).unwrap();
        let after = watch.latest_frame().unwrap();
        assert_eq!(after.snapshot.seq, before.snapshot.seq + 1);
        assert_eq!(after.feedback()[0].receipt_id, "F1");
        assert!(before.feedback().is_empty());
        assert!(Arc::ptr_eq(&after.snapshot, &watch.latest().unwrap()));
    }

    #[test]
    fn suspended_renderer_sees_the_latest_event_then_a_failed_renewal() {
        // Drive two ticks without a real timer or an input from the terminal.
        let mut link = connected();
        link.client_mut().advance(1501.0).unwrap();
        let expected = link.client_mut().state().seq;
        let start = Tick::now();
        let calls = AtomicU32::new(0);
        let clock = move || {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            start.after(RENEW_EVERY * n.div_ceil(2))
        };
        let (ready, events) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        let mut sent = 0;
        let mut watch = link
            .watch_with_clock(
                move |client| {
                    assert!(client.requests().is_empty());
                    sent += 1;
                    if sent == 1 {
                        return Ok(());
                    }
                    ready.send(()).unwrap();
                    wait.recv_timeout(Duration::from_secs(3)).unwrap();
                    Err(ClientError::Offline("test disconnect".into()))
                },
                clock,
            )
            .unwrap();
        events.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(watch.latest().unwrap().seq, expected);
        resume.send(()).unwrap();
        // Only the task holds the renewal and its sender, so the channel disconnects
        // once the task has ended by itself. Wait for that, never for an unbounded join.
        let ended = events.recv_timeout(LIMIT);
        if ended != Err(mpsc::RecvTimeoutError::Disconnected) {
            // Dropping the handle closes the mailbox and joins: no thread outlives the test.
            drop(watch);
            panic!("the watch must end itself after a failed renewal: {ended:?}");
        }
        watch.task.take().unwrap().join().unwrap();
        assert_eq!(watch.latest().unwrap_err(), LinkError::Offline);
    }
}
