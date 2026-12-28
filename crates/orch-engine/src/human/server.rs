//! The human socket server (DESIGN.md §27.12; port of the v4 reference
//! `src/orch/human/server.py`, speaking the v5 ops of [`super::wire`]).
//!
//! The socket file and its directory are the first lock. The directory must be ours and
//! `0700` (a loose one is refused, never tightened); the socket is bound under umask `077`,
//! set to `0600` and checked. Every connection then gets a peer check (`crate::peercheck`)
//! that decides what it may do:
//!
//! - `deny`: one refusal with id `"-"`, then the connection is closed (its code is `busy` when
//!   the check ran out of time);
//! - `readonly`: `ux_hello` and the `snapshot` query;
//! - `stop_only` (a terminal inside an agent host app): `ux_hello`, the `snapshot` query,
//!   `ux_subscribe`/`ux_lease` and the `stop` action;
//! - `operate`: everything.
//!
//! A refusal is answered with the level's code and recorded through `on_refusal`, at most once
//! a minute per (reason, op, agent). A handler that panics is answered `internal`, without the
//! panic's text (it may quote paths or worker output).
//!
//! What was added to the contract after it was fixed (DESIGN.md §27.1) goes only to a connection
//! whose `ux_hello` gave this contract version (`contract_match: true`). A peer of another
//! version, or one that has not said hello, refuses a word it does not know, so every query
//! answer, action answer and event it is sent goes through [`trim_for_older`] first. An event that
//! cannot be made readable is sent as `resync_required` under the same `seq`, a query whose answer
//! cannot be is `not_found`, on which the client keeps its session, and a refusal of an action keeps
//! its code and is worded `error.refused`.
//!
//! Difference from the reference: a refusal sends its `error.*` key alone, since §27.12 gives
//! those keys no arguments. A `readonly` or `stop_only` peer still learns the reason and the
//! agent from `ux_hello`, but a denied peer, closed after its one refusal, no longer hears which
//! agent CLI it was found inside (the reference named it). Naming it again needs a contract
//! change that gives `error.denied` a text argument.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use orch_contract::{
    ActionKind, ActionRequest, ActionResponse, CONTRACT_VERSION, DisplayText, QUERIES,
    SCREENS_SHOW_FOLDERS, TextOrigin, UxEvent, UxEventBody, hide_folders, trim_for_older,
};
use regex::Regex;
use serde_json::{Map, Value, json};

use super::late;
use super::wire::{
    ErrorCode, MAX_MESSAGE_BYTES, PROTOCOL_VERSION, Request, UNKNOWN_ID, UxOp, WireError,
    decode_request, error_line, ok_line, stream_line,
};
use crate::peercheck::{
    HumanCheck, PEER_PS_LIMIT, PeerIdentity, PeerLevel, PeerVerdict, ProcTable, ProcessTableError,
    check_human_peer, identity_unavailable, peer_identity, primary_reason, process_table_within,
};

/// The reason of a peer nobody could look at in time. It may do nothing, and is told that the
/// manager is busy rather than that it is refused ([`refuse`]).
const NOT_LOOKED_AT: &str = "process_table_unavailable:timed_out";

/// How long the next request line may take to arrive whole, waiting for it included.
pub const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// A refused peer gets one answer; it does not hold a slot for the full read timeout.
pub const DENY_READ_TIMEOUT: Duration = Duration::from_secs(1);
/// How long one answer may take to write.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Connections served at once; the next one is answered `busy` and closed.
pub const MAX_CONNECTIONS: usize = 16;
/// How long a stopping server waits for its connection threads (the reference's
/// `close(timeout=5.0)`).
pub const STOP_WAIT: Duration = Duration::from_secs(5);
/// The same refusal is recorded at most this often.
pub const REFUSAL_EVENT_INTERVAL: Duration = Duration::from_secs(60);
const REFUSAL_KEYS_MAX: usize = 256;
const NAME_MAX: usize = 40;
const POLL: Duration = Duration::from_millis(200);
/// Lines a streaming peer may have waiting for their answers. Only `ux_lease` belongs on a
/// stream, one every 5 s (DESIGN.md §27.6); a peer this far ahead is not reading and is
/// dropped.
const STREAM_BACKLOG: usize = 64;

/// `sun_path`'s size: a socket path must be shorter.
#[cfg(target_os = "macos")]
pub const SUN_PATH_MAX: usize = 104;
#[cfg(not(target_os = "macos"))]
pub const SUN_PATH_MAX: usize = 108;

/// Who is on the other end of a connection and what they may do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerContext {
    pub pid: Option<i64>,
    pub uid: Option<i64>,
    pub level: PeerLevel,
    pub reasons: Vec<String>,
    /// The agent CLI or host app behind the level, printable and at most 40 characters.
    pub agent: Option<String>,
    /// Its `ux_hello` gave this contract version, whose screens show the folders of a design.
    /// Any other is not sent a design in folders and may not agree to one (DESIGN.md §27.1).
    pub shows_folders: bool,
}

impl PeerContext {
    #[must_use]
    pub fn new(ident: Option<&PeerIdentity>, verdict: PeerVerdict) -> Self {
        Self {
            pid: ident.map(|i| i.pid),
            uid: ident.map(|i| i.uid),
            level: verdict.level,
            reasons: verdict.reasons,
            agent: verdict.agent.as_deref().and_then(safe_name),
            shows_folders: false,
        }
    }

    /// The short code of the reason behind the level, or the level itself.
    #[must_use]
    pub fn reason(&self) -> &str {
        match primary_reason(self.level, &self.reasons) {
            "" => self.level.as_str(),
            r => r,
        }
    }
}

/// Printable characters only, at most [`NAME_MAX`], trimmed; `None` when nothing is left.
/// Python's non-printable set: every `C*` and `Z*` category except the ASCII space.
static NOT_PRINTABLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{C}\p{Z}&&[^ ]]").expect("static pattern"));

fn safe_name(s: &str) -> Option<String> {
    let kept: String = s
        .chars()
        .filter(|c| !NOT_PRINTABLE.is_match(c.encode_utf8(&mut [0; 4])))
        .take(NAME_MAX)
        .collect();
    let kept = kept.trim();
    (!kept.is_empty()).then(|| kept.to_string())
}

/// Decides what the peer on a fresh connection may do. Must not block for long.
pub type PeerCheck = Arc<dyn Fn(&UnixStream) -> PeerContext + Send + Sync>;

/// The manager's peer check: the peer's identity, the process table, then
/// [`check_human_peer`]. Fails closed: a missing identity or table is `deny`.
#[must_use]
pub fn human_peer_check(ck: HumanCheck) -> PeerCheck {
    let spawned = ck.manager_spawned_pgids.clone();
    live_peer_check(ck, move || spawned.clone())
}

/// [`human_peer_check`], asking `spawned` for the manager's spawned process groups on each
/// connection: workers start and end while the socket serves (the reference's
/// `spawned_pgids` callback). Its answer replaces `ck.manager_spawned_pgids`.
#[must_use]
pub fn live_peer_check(
    ck: HumanCheck,
    spawned: impl Fn() -> BTreeSet<i64> + Send + Sync + 'static,
) -> PeerCheck {
    let table = || process_table_within(PEER_PS_LIMIT);
    timed_peer_check(ck, spawned, table, late::write)
}

/// [`live_peer_check`] with the process table from `table`. A slow check is told to `note`.
fn timed_peer_check(
    ck: HumanCheck,
    spawned: impl Fn() -> BTreeSet<i64> + Send + Sync + 'static,
    table: impl Fn() -> Result<ProcTable, ProcessTableError> + Send + Sync + 'static,
    note: impl Fn(&str) + Send + Sync + 'static,
) -> PeerCheck {
    let noted = late::Seldom::default();
    Arc::new(move |conn: &UnixStream| {
        let started = Instant::now();
        let ident = match peer_identity(conn.as_fd()) {
            Ok(i) => i,
            Err(e) => return PeerContext::new(None, identity_unavailable(&e)),
        };
        let asked = Instant::now();
        let table = table();
        let read = asked.elapsed();
        let peer = match table {
            Ok(table) => {
                let ck = HumanCheck {
                    manager_spawned_pgids: spawned(),
                    ..ck.clone()
                };
                PeerContext::new(Some(&ident), check_human_peer(&ident, &table, &ck))
            }
            Err(e) => PeerContext::new(
                Some(&ident),
                PeerVerdict::deny(if e.timed_out() {
                    NOT_LOOKED_AT
                } else {
                    "process_table_unavailable:ProcessTableError"
                }),
            ),
        };
        let took = started.elapsed();
        if let Some(line) = late::slow_check(took, read)
            && let Some(line) = noted.pass(Instant::now(), took, line)
        {
            note(&line);
        }
        peer
    })
}

/// A stream of events for one subscribed connection. The source sends its own heartbeats.
pub trait EventSource: Send {
    /// The next event, waiting at most `wait`; `None` when there is none yet.
    fn next(&mut self, wait: Duration) -> Option<UxEvent>;
    /// Renews the lease this subscription holds. `false` when it holds none, or lost it.
    fn renew_lease(&mut self) -> bool;
    /// What to run the moment the peer is gone, while [`Self::next`] may still wait for a
    /// whole poll: the lease of a closed screen is free from then on (DESIGN.md §22.3).
    fn on_peer_gone(&self) -> Option<Box<dyn FnOnce() + Send>> {
        None
    }
}

/// What the manager answers with. The server has already checked the peer's level.
pub trait Handler: Send + Sync {
    /// A read-only query; `name` is one of [`QUERIES`].
    ///
    /// # Errors
    /// The error to send back.
    fn query(
        &self,
        name: &str,
        args: &Map<String, Value>,
        peer: &PeerContext,
    ) -> Result<Value, WireError>;

    /// One action. The answer's `request_id` is set to the request's by the server.
    ///
    /// # Errors
    /// The error to send back (a refused action is an `ActionResponse`, not an error).
    fn act(&self, req: ActionRequest, peer: &PeerContext) -> Result<ActionResponse, WireError>;

    /// Starts a stream from `since_seq` (the newest events when `None`), holding the lease
    /// when `lease` is true. A `since_seq` outside the ring is the source's first event,
    /// `resync_required`.
    ///
    /// # Errors
    /// The error to send back (`conflict` when someone else holds the lease).
    fn subscribe(
        &self,
        since_seq: Option<i64>,
        lease: bool,
        peer: &PeerContext,
    ) -> Result<Box<dyn EventSource>, WireError>;
}

/// One recorded refusal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub reason: String,
    pub level: PeerLevel,
    pub op: Option<&'static str>,
    pub name: Option<String>,
}

type RefusalKey = (String, Option<&'static str>, Option<String>);

/// Remembers when each refusal was last recorded.
#[derive(Default)]
struct RefusalLog {
    last: Mutex<HashMap<RefusalKey, Instant>>,
}

impl RefusalLog {
    /// True when `rec` should be recorded at `now`.
    fn note(&self, rec: &Refusal, now: Instant) -> bool {
        let key = (rec.reason.clone(), rec.op, rec.name.clone());
        let mut last = self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let fresh = |t: &Instant| now.saturating_duration_since(*t) < REFUSAL_EVENT_INTERVAL;
        if last.get(&key).is_some_and(fresh) {
            return false;
        }
        if last.len() >= REFUSAL_KEYS_MAX {
            last.retain(|_, t| fresh(t));
            if last.len() >= REFUSAL_KEYS_MAX {
                return false; // too many distinct refusals at once: drop, do not grow
            }
        }
        last.insert(key, now);
        true
    }
}

/// Records a refusal (at most once a minute for the same one).
pub type OnRefusal = Box<dyn Fn(&Refusal) + Send + Sync>;

/// Settings of a server; the defaults are the manager's.
pub struct ServerOptions {
    pub peer_check: PeerCheck,
    pub on_refusal: Option<OnRefusal>,
    pub max_connections: usize,
    pub read_timeout: Duration,
    /// Writes a line to the manager's log.
    pub(crate) note: Box<dyn Fn(&str) + Send + Sync>,
}

impl ServerOptions {
    #[must_use]
    pub fn new(peer_check: PeerCheck) -> Self {
        Self {
            peer_check,
            on_refusal: None,
            max_connections: MAX_CONNECTIONS,
            read_timeout: READ_TIMEOUT,
            note: Box::new(late::write),
        }
    }
}

struct Shared {
    handler: Arc<dyn Handler>,
    opts: ServerOptions,
    refusals: RefusalLog,
    /// Connections that got no place or no thread, for the log.
    unserved: late::Seldom,
    /// Connections whose thread ran late, for the log.
    delayed: late::Seldom,
    stop: AtomicBool,
    conns: Mutex<Conns>,
    /// Signalled each time a connection gives its slot back.
    conn_done: Condvar,
}

impl Shared {
    fn conns(&self) -> MutexGuard<'_, Conns> {
        self.conns.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes down a connection that nobody serves.
    fn note_unserved(&self, line: String) {
        if let Some(line) = self.unserved.pass(Instant::now(), Duration::ZERO, line) {
            (self.opts.note)(&line);
        }
    }

    /// Writes down a connection whose thread runs only now, though it was accepted at
    /// `accepted`. How long it waited to be accepted is not known here.
    fn note_delay(&self, accepted: Instant) {
        let took = accepted.elapsed();
        if let Some(line) = late::slow_start(took)
            && let Some(line) = self.delayed.pass(Instant::now(), took, line)
        {
            (self.opts.note)(&line);
        }
    }

    /// Shuts every open connection down, which ends a read under way, and waits at most
    /// `wait` for all of them to give their slots back. A connection answering a line it
    /// read before the stop is shut only once that answer is written, or once `wait` has
    /// passed: an action may have run, and its asker would otherwise take it for unanswered.
    fn end_conns(&self, wait: Duration) {
        let deadline = Instant::now() + wait;
        let mut conns = self.conns();
        for (id, conn) in &conns.open {
            if !conns.answering.contains(id) {
                let _ = conn.shutdown(Shutdown::Both);
            }
        }
        while !conns.answering.is_empty() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            conns = self
                .conn_done
                .wait_timeout(conns, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        for conn in conns.open.values() {
            let _ = conn.shutdown(Shutdown::Both);
        }
        while !conns.open.is_empty() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            conns = self
                .conn_done
                .wait_timeout(conns, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// The open connections, so that a stop can end them.
#[derive(Default)]
struct Conns {
    next_id: u64,
    open: HashMap<u64, Arc<UnixStream>>,
    /// The connections answering a line, from the line read to its answer written.
    answering: HashSet<u64>,
}

/// A connection answering one line it read. Once the server is stopping no answer starts,
/// so a line read then is not acted on; one under way is waited for (`Shared::end_conns`).
struct Answering<'a> {
    shared: &'a Shared,
    id: u64,
}

impl<'a> Answering<'a> {
    /// `None` once the server is stopping. The stop is read under the lock `end_conns`
    /// holds as it picks the connections to shut at once.
    fn begin(shared: &'a Shared, id: u64) -> Option<Self> {
        let mut conns = shared.conns();
        if shared.stop.load(Ordering::SeqCst) {
            return None;
        }
        conns.answering.insert(id);
        Some(Self { shared, id })
    }
}

impl Drop for Answering<'_> {
    fn drop(&mut self) {
        self.shared.conns().answering.remove(&self.id);
        self.shared.conn_done.notify_all();
    }
}

/// One connection's slot, given back when dropped: by its thread as it ends, panicking or not,
/// or with the thread's closure when the thread cannot start.
struct ConnSlot {
    shared: Arc<Shared>,
    id: u64,
}

impl ConnSlot {
    /// `None` when every slot is taken.
    fn take(shared: &Arc<Shared>, conn: &Arc<UnixStream>) -> Option<Self> {
        let mut conns = shared.conns();
        if conns.open.len() >= shared.opts.max_connections {
            return None;
        }
        let id = conns.next_id;
        conns.next_id += 1;
        conns.open.insert(id, Arc::clone(conn));
        Some(Self {
            shared: Arc::clone(shared),
            id,
        })
    }
}

impl Drop for ConnSlot {
    fn drop(&mut self) {
        self.shared.conns().open.remove(&self.id);
        self.shared.conn_done.notify_all();
    }
}

/// Asks a running server to stop. The accept loop sees it within a poll, and `serve` then
/// ends every open connection before it returns; a line read once the stop is asked for is
/// not acted on.
#[derive(Clone)]
pub struct Stopper(Arc<Shared>);

impl Stopper {
    pub fn stop(&self) {
        self.0.stop.store(true, Ordering::SeqCst);
    }
}

/// A bound human socket.
pub struct HumanServer {
    path: PathBuf,
    listener: UnixListener,
    file_id: (u64, u64),
    shared: Arc<Shared>,
}

impl HumanServer {
    /// Prepares the directory, removes a stale socket, binds and checks the new one.
    ///
    /// # Errors
    /// A path too long for `sun_path`; a directory that is not ours or not `0700`; a file in
    /// the way that is not our stale socket (another manager answering is `AddrInUse`); a
    /// socket that does not come out ours and `0600`.
    pub fn bind(path: &Path, handler: Arc<dyn Handler>, opts: ServerOptions) -> io::Result<Self> {
        check_socket_path(path)?;
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| invalid("socket path has no directory"))?;
        prepare_socket_dir(dir)?;
        remove_stale_socket(path)?;
        let listener = bind_private(path)?;
        Self::from_bound(path, listener, handler, opts)
    }

    /// Wraps a freshly bound listener once its socket file passes the check. The server, whose
    /// `Drop` unlinks the file it recorded, exists only after that: a file that fails the
    /// check is not known to be the socket we bound and is never removed on our account.
    fn from_bound(
        path: &Path,
        listener: UnixListener,
        handler: Arc<dyn Handler>,
        opts: ServerOptions,
    ) -> io::Result<Self> {
        let meta = std::fs::symlink_metadata(path)?;
        verify_socket(&meta)?;
        let server = Self {
            path: path.to_path_buf(),
            listener,
            file_id: (meta.dev(), meta.ino()),
            shared: Arc::new(Shared {
                handler,
                opts,
                refusals: RefusalLog::default(),
                unserved: late::Seldom::default(),
                delayed: late::Seldom::default(),
                stop: AtomicBool::new(false),
                conns: Mutex::default(),
                conn_done: Condvar::new(),
            }),
        };
        server.listener.set_nonblocking(true)?;
        Ok(server)
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn stopper(&self) -> Stopper {
        Stopper(Arc::clone(&self.shared))
    }

    /// Accepts connections until stopped; each is served on its own thread.
    ///
    /// Before it returns (stopped, or stopping because the listener failed) it shuts every
    /// open connection down, as the reference's `close` does (`src/orch/human/server.py:401`),
    /// and waits up to [`STOP_WAIT`] for their threads. A connection answering a line it read
    /// before the stop is shut once that answer is written: the action may have run (a full
    /// stop recorded, its file taken), and an asker without its answer would leave the stop
    /// file again. A thread still inside a handler call when [`STOP_WAIT`] has passed is left
    /// to finish that call alone: its connection is shut then, so its answer is lost and it
    /// reads nothing more. Waiting without a limit would let one handler that never returns
    /// hold the stop for good; the reference bounds its joins too.
    ///
    /// # Errors
    /// The listener failing (not a peer going away, nor descriptors or memory running out
    /// for a while).
    pub fn serve(&self) -> io::Result<()> {
        let served = self.accept_until_stopped();
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.end_conns(STOP_WAIT);
        served
    }

    fn accept_until_stopped(&self) -> io::Result<()> {
        while !self.shared.stop.load(Ordering::SeqCst) {
            if !poll_readable(self.listener.as_raw_fd(), POLL)? {
                continue;
            }
            let conn = match self.listener.accept() {
                Ok((c, _)) => c,
                Err(e) => match accept_failure(&e) {
                    AcceptFailure::Retry => continue,
                    AcceptFailure::Pause => {
                        std::thread::sleep(POLL);
                        continue;
                    }
                    AcceptFailure::Fatal => return Err(e),
                },
            };
            // BSD sockets inherit O_NONBLOCK from the listener; Linux ones do not.
            if conn.set_nonblocking(false).is_err() {
                continue;
            }
            let accepted = Instant::now();
            let conn = Arc::new(conn);
            let Some(slot) = ConnSlot::take(&self.shared, &conn) else {
                send_and_close(
                    &conn,
                    &error_line(UNKNOWN_ID, &WireError::new(ErrorCode::Busy)),
                );
                self.shared.note_unserved(format!(
                    "human socket: a connection was turned away, all {} places were taken",
                    self.shared.opts.max_connections
                ));
                continue;
            };
            // A thread that cannot start drops its closure, and the slot with it.
            let thread = std::thread::Builder::new()
                .name("orch-human-conn".into())
                .spawn(move || {
                    slot.shared.note_delay(accepted);
                    serve_conn(&slot.shared, &conn, slot.id);
                    let _ = conn.shutdown(Shutdown::Both);
                    drop(slot);
                });
            if thread.is_err() {
                self.shared.note_unserved(
                    "human socket: a connection was dropped, no thread could start for it".into(),
                );
            }
        }
        Ok(())
    }

    /// Answers one request line as the server would on a connection (no socket needed).
    /// `ux_subscribe` is answered here without starting the stream.
    #[must_use]
    pub fn handle_line(&self, line: &[u8], peer: &PeerContext) -> Vec<u8> {
        match handle_line(&self.shared, line, peer, &mut Greeted::default()) {
            Outcome::Line(l) | Outcome::Close(l) => l,
            Outcome::Stream(l, _) => l,
        }
    }
}

impl Drop for HumanServer {
    fn drop(&mut self) {
        // Unlink only the socket we bound: another manager may have replaced it since.
        if let Ok(meta) = std::fs::symlink_metadata(&self.path)
            && (meta.dev(), meta.ino()) == self.file_id
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.to_string())
}

fn refused(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, msg.to_string())
}

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Refuses a path `bind(2)` would truncate or reject.
///
/// # Errors
/// `InvalidInput` when the path, with its terminating NUL, does not fit `sun_path`.
pub fn check_socket_path(path: &Path) -> io::Result<()> {
    if path.as_os_str().as_bytes().len() >= SUN_PATH_MAX {
        return Err(invalid("socket path too long for sun_path"));
    }
    Ok(())
}

/// Creates the socket's directory `0700` if missing, then requires it to be a real directory,
/// ours, and closed to group and others. A loose one is refused, never tightened: someone may
/// already have placed a file in it.
///
/// # Errors
/// Creation failing, or the directory not meeting the rule.
pub fn prepare_socket_dir(dir: &Path) -> io::Result<()> {
    match std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
    {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(refused("socket directory is not a directory"));
    }
    if meta.uid() != euid() {
        return Err(refused("socket directory belongs to another user"));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(refused("socket directory is open to group or others"));
    }
    Ok(())
}

/// Removes a socket left by a manager that is gone. Anything else in the way is refused.
///
/// The probe never waits, like the reference's (`remove_stale_socket`,
/// `src/orch/human/server.py:289-311`): there `probe.settimeout(1.0)` makes CPython's socket
/// non-blocking, and a Unix-domain connect then completes or fails at once on Linux and macOS,
/// so the 1 s bound is never reached. A blocking connect is not bounded: Linux holds it while
/// the listener's backlog is full, for a hung manager without end. Non-blocking, that is
/// `WouldBlock`, which like every error but `ConnectionRefused` and `NotFound` means the
/// socket may be live. macOS answers a full backlog with `ConnectionRefused` instead, so there
/// such a socket counts as stale, as in the reference; the manager lock is what keeps a second
/// manager from getting this far.
///
/// # Errors
/// `AlreadyExists` for a file that is not a socket, `PermissionDenied` for another user's
/// socket, `AddrInUse` for a socket that still answers or may be live.
pub fn remove_stale_socket(path: &Path) -> io::Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !meta.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "a file that is not a socket is in the way",
        ));
    }
    if meta.uid() != euid() {
        return Err(refused("the socket in the way belongs to another user"));
    }
    match connect_nonblocking(path) {
        Ok(()) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "another manager answers on the socket",
        )),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) =>
        {
            match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        }
        // Any other answer may be a live server under load: leave it alone.
        Err(e) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("the socket in the way may be live: {}", e.kind()),
        )),
    }
}

/// Connects a fresh non-blocking socket to `path` and closes it: `Ok` when a listener took
/// the connection.
fn connect_nonblocking(path: &Path) -> io::Result<()> {
    // SAFETY: all zeroes is a valid sockaddr_un.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return Err(invalid("socket path does not fit sun_path"));
    }
    addr.sun_family = libc::sa_family_t::try_from(libc::AF_UNIX).map_err(|_| invalid("AF_UNIX"))?;
    for (dst, src) in addr.sun_path.iter_mut().zip(bytes) {
        *dst = libc::c_char::from_ne_bytes([*src]);
    }
    let len = libc::socklen_t::try_from(std::mem::size_of::<libc::sockaddr_un>())
        .map_err(|_| invalid("sockaddr_un"))?;
    // Linux sets close-on-exec with the socket; macOS has no SOCK_CLOEXEC and sets it right
    // after, as std does for its own sockets there.
    #[cfg(target_os = "linux")]
    let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let kind = libc::SOCK_STREAM;
    // SAFETY: socket takes no pointers; the descriptor it returns is owned at once below.
    let fd = unsafe { libc::socket(libc::AF_UNIX, kind, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a new descriptor that nothing else owns.
    let sock = UnixStream::from(unsafe { OwnedFd::from_raw_fd(fd) });
    #[cfg(not(target_os = "linux"))]
    {
        // SAFETY: F_SETFD on a descriptor we own.
        if unsafe { libc::fcntl(sock.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    sock.set_nonblocking(true)?;
    let addr_ptr = (&raw const addr).cast::<libc::sockaddr>();
    // SAFETY: `addr_ptr` points to a valid sockaddr_un of `len` bytes, alive for the call.
    let rc = unsafe { libc::connect(sock.as_raw_fd(), addr_ptr, len) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The umask is the process's: two binds on different threads must not interleave their
/// swaps, or the later restore puts the other bind's `077` back for good.
static UMASK: Mutex<()> = Mutex::new(());

/// Binds under umask `077`, so the socket is never open to others, then sets `0600`.
fn bind_private(path: &Path) -> io::Result<UnixListener> {
    let bound = {
        let _umask = UMASK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: umask only swaps the process's file-creation mask; it is restored right
        // after. Files other threads create meanwhile keep at most their owner bits.
        let old = unsafe { libc::umask(0o077) };
        let bound = UnixListener::bind(path);
        // SAFETY: as above.
        unsafe { libc::umask(old) };
        bound
    };
    let listener = bound?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn verify_socket(meta: &std::fs::Metadata) -> io::Result<()> {
    if !meta.file_type().is_socket() || meta.uid() != euid() || meta.mode() & 0o777 != 0o600 {
        return Err(refused("the bound socket is not ours and 0600"));
    }
    Ok(())
}

/// What the accept loop does after `accept` fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AcceptFailure {
    /// The connection went away or a signal came: accept again at once.
    Retry,
    /// Descriptors or kernel memory ran out, which passes as connections and workers end.
    /// Linux leaves the connection waiting, which keeps the listener readable: wait a poll
    /// first, or the loop spins.
    Pause,
    /// The listener itself failed.
    Fatal,
}

fn accept_failure(e: &io::Error) -> AcceptFailure {
    if matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
    ) {
        return AcceptFailure::Retry;
    }
    match e.raw_os_error() {
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM) => AcceptFailure::Pause,
        _ => AcceptFailure::Fatal,
    }
}

fn poll_readable(fd: i32, wait: Duration) -> io::Result<bool> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = i32::try_from(wait.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: one valid pollfd for the length given.
    let n = unsafe { libc::poll(&raw mut pfd, 1, ms) };
    if n < 0 {
        let e = io::Error::last_os_error();
        return if e.kind() == io::ErrorKind::Interrupted {
            Ok(false)
        } else {
            Err(e)
        };
    }
    Ok(n > 0)
}

fn send_and_close(conn: &UnixStream, line: &[u8]) {
    let _ = conn.set_write_timeout(Some(Duration::from_secs(1)));
    let _ = (&*conn).write_all(line);
    let _ = conn.shutdown(Shutdown::Both);
}

/// Splits a byte stream into lines of at most [`MAX_MESSAGE_BYTES`].
#[derive(Default)]
struct LineReader {
    buf: Vec<u8>,
}

enum ReadError {
    TooLarge,
    Io,
}

impl LineReader {
    /// The next line with its newline, `None` at end of stream. With a `deadline` the whole
    /// line must be in by then: each read waits only for the time left, so a stuck client
    /// that sends a byte now and then cannot hold the connection open past it.
    fn next(
        &mut self,
        conn: &UnixStream,
        deadline: Option<Instant>,
    ) -> Result<Option<Vec<u8>>, ReadError> {
        let mut chunk = [0u8; 65536];
        let mut r = conn;
        loop {
            if let Some(i) = self.buf.iter().position(|b| *b == b'\n') {
                if i + 1 > MAX_MESSAGE_BYTES {
                    return Err(ReadError::TooLarge);
                }
                return Ok(Some(self.buf.drain(..=i).collect()));
            }
            if self.buf.len() >= MAX_MESSAGE_BYTES {
                return Err(ReadError::TooLarge);
            }
            if let Some(deadline) = deadline {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() || conn.set_read_timeout(Some(left)).is_err() {
                    return Err(ReadError::Io);
                }
            }
            match r.read(&mut chunk) {
                Ok(0) => return Ok(None),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return Err(ReadError::Io),
            }
        }
    }
}

/// What to do after answering one line.
enum Outcome {
    Line(Vec<u8>),
    Close(Vec<u8>),
    Stream(Vec<u8>, Box<dyn EventSource>),
}

fn context(shared: &Shared, conn: &UnixStream) -> PeerContext {
    catch_unwind(AssertUnwindSafe(|| (shared.opts.peer_check)(conn)))
        .unwrap_or_else(|_| PeerContext::new(None, PeerVerdict::deny("peer_check_failed:panic")))
}

fn serve_conn(shared: &Shared, conn: &UnixStream, id: u64) {
    let peer = context(shared, conn);
    let read_timeout = if peer.level == PeerLevel::Deny {
        shared.opts.read_timeout.min(DENY_READ_TIMEOUT)
    } else {
        shared.opts.read_timeout
    };
    if conn.set_read_timeout(Some(read_timeout)).is_err()
        || conn.set_write_timeout(Some(WRITE_TIMEOUT)).is_err()
    {
        return;
    }
    let mut reader = LineReader::default();
    let mut w = conn;
    let mut greeted = Greeted::default();
    while !shared.stop.load(Ordering::SeqCst) {
        let line = match reader.next(conn, Instant::now().checked_add(read_timeout)) {
            Ok(Some(l)) => l,
            Ok(None) | Err(ReadError::Io) => return,
            Err(ReadError::TooLarge) => {
                let _ = w.write_all(&error_line(
                    UNKNOWN_ID,
                    &WireError::new(ErrorCode::TooLarge),
                ));
                return;
            }
        };
        // The stop may have come while this read waited, and Linux still hands out what
        // was queued before the shutdown: a line read now is not acted on.
        let Some(answering) = Answering::begin(shared, id) else {
            return;
        };
        let source = match handle_line(shared, &line, &peer, &mut greeted) {
            Outcome::Line(l) => {
                if w.write_all(&l).is_err() {
                    return;
                }
                None
            }
            Outcome::Close(l) => {
                let _ = w.write_all(&l);
                return;
            }
            Outcome::Stream(l, source) => {
                if w.write_all(&l).is_err() {
                    return;
                }
                Some(source)
            }
        };
        // A stream answers nothing more of its own: the stop ends it with the rest.
        drop(answering);
        if let Some(source) = source {
            stream(shared, conn, reader, source, greeted);
            return;
        }
    }
}

/// Messages from a streaming connection's reader to its writer.
enum FromPeer {
    Lease(String),
    Reply(Vec<u8>),
    Closed,
}

/// Sends events until the peer leaves or the server stops. A reader thread takes the peer's
/// `ux_lease` lines meanwhile; the writer answers them between events.
fn stream(
    shared: &Shared,
    conn: &UnixStream,
    mut reader: LineReader,
    mut source: Box<dyn EventSource>,
    greeted: Greeted,
) {
    // The lease renewals keep the peer talking; a silent one is noticed by failed writes
    // (the source sends heartbeats), so the reader waits without a timeout.
    let Ok(read_half) = conn.try_clone() else {
        return;
    };
    if read_half.set_read_timeout(None).is_err() {
        return;
    }
    // Bounded, and neither side waits on the other: a peer whose lines pile up faster than
    // the writer answers them (it sends but does not read) is dropped rather than queued
    // without end, and the writer, with the event source behind it, never blocks on it.
    let (tx, rx) = mpsc::sync_channel::<FromPeer>(STREAM_BACKLOG);
    let mut gone = source.on_peer_gone();
    let reader_thread = std::thread::Builder::new()
        .name("orch-human-lease".into())
        .spawn(move || {
            let send = |msg: FromPeer| match tx.try_send(msg) {
                Ok(()) => true,
                Err(mpsc::TrySendError::Full(_)) => {
                    let _ = read_half.shutdown(Shutdown::Both);
                    false
                }
                Err(mpsc::TrySendError::Disconnected(_)) => false,
            };
            loop {
                let msg = match reader.next(&read_half, None) {
                    Ok(Some(line)) => match decode_request(&line) {
                        Ok(Request {
                            id,
                            op: UxOp::Lease,
                            ..
                        }) => FromPeer::Lease(id),
                        Ok(req) => FromPeer::Reply(error_line(
                            &req.id,
                            &WireError::new(ErrorCode::BadRequest),
                        )),
                        Err(e) => FromPeer::Reply(error_line(UNKNOWN_ID, &e)),
                    },
                    Err(ReadError::TooLarge) => {
                        let _ = send(FromPeer::Reply(error_line(
                            UNKNOWN_ID,
                            &WireError::new(ErrorCode::TooLarge),
                        )));
                        FromPeer::Closed
                    }
                    Ok(None) | Err(ReadError::Io) => FromPeer::Closed,
                };
                let closed = matches!(msg, FromPeer::Closed);
                // The writer notices only once its wait for the next event is over.
                if closed && let Some(gone) = gone.take() {
                    let _ = catch_unwind(AssertUnwindSafe(gone));
                }
                if !send(msg) || closed {
                    return;
                }
            }
        });
    let Ok(reader_thread) = reader_thread else {
        return;
    };
    let mut w = conn;
    'outer: while !shared.stop.load(Ordering::SeqCst) {
        loop {
            let out = match rx.try_recv() {
                Ok(FromPeer::Lease(id)) => {
                    match catch_unwind(AssertUnwindSafe(|| source.renew_lease())) {
                        Ok(true) => ok_line(&id, json!({"lease": true}))
                            .unwrap_or_else(|e| error_line(&id, &e)),
                        Ok(false) => error_line(&id, &WireError::new(ErrorCode::Conflict)),
                        Err(_) => error_line(&id, &WireError::new(ErrorCode::Internal)),
                    }
                }
                Ok(FromPeer::Reply(line)) => line,
                Ok(FromPeer::Closed) | Err(mpsc::TryRecvError::Disconnected) => break 'outer,
                Err(mpsc::TryRecvError::Empty) => break,
            };
            if w.write_all(&out).is_err() {
                break 'outer;
            }
        }
        let ev = match catch_unwind(AssertUnwindSafe(|| source.next(POLL))) {
            Ok(ev) => ev,
            Err(_) => {
                let _ = w.write_all(&error_line(
                    UNKNOWN_ID,
                    &WireError::new(ErrorCode::Internal),
                ));
                break;
            }
        };
        // An event too large for one line is the source's bug; the screens resync on the
        // gap in `seq`, so it is skipped rather than ending the stream.
        if let Some(mut ev) = ev
            && let Ok(line) = stream_line(greeted.event(&mut ev))
            && w.write_all(&line).is_err()
        {
            break;
        }
    }
    let _ = conn.shutdown(Shutdown::Both);
    let _ = reader_thread.join();
}

/// What a connection's `ux_hello` said.
#[derive(Clone, Copy, Debug, Default)]
struct Greeted {
    /// The peer named this contract version: it knows the fields added after the contract
    /// was fixed.
    current: bool,
}

impl Greeted {
    fn shows_folders(self) -> bool {
        self.current && SCREENS_SHOW_FOLDERS
    }

    /// Leaves out of `v` what this peer cannot read or does not show. `name` and the answer are
    /// as for [`trim_for_older`].
    fn trim(self, name: &str, v: &mut Value) -> bool {
        if self.current {
            self.shows_folders() || hide_folders(name, v)
        } else {
            trim_for_older(name, v)
        }
    }

    /// The answer to the query `name` as this peer may read it.
    fn answer(self, name: &str, mut v: Value) -> Result<Value, WireError> {
        if self.trim(name, &mut v) {
            Ok(v)
        } else {
            Err(WireError::new(ErrorCode::NotFound))
        }
    }

    /// The answer to an action as this peer may read it.
    fn acted(self, resp: ActionResponse) -> Result<Value, WireError> {
        let resp = if self.current {
            serde_json::to_value(resp)
        } else {
            older_response(resp)
        };
        resp.map_err(|_| internal())
    }

    /// An event as this peer may read it.
    fn event(self, ev: &mut UxEvent) -> &UxEvent {
        let has_design = matches!(ev.body, UxEventBody::Phase0Update { .. });
        if !self.current || (has_design && !self.shows_folders()) {
            ev.body = self
                .body(&ev.body)
                .unwrap_or_else(|| UxEventBody::ResyncRequired {
                    reason: "contract_version".to_owned(),
                });
        }
        ev
    }

    /// `body` for this peer, `None` when nothing it can read is left.
    fn body(self, body: &UxEventBody) -> Option<UxEventBody> {
        let mut v = serde_json::to_value(body).ok()?;
        let kind = v.get("kind")?.as_str()?.to_owned();
        if !self.trim(&kind, &mut v) {
            return None;
        }
        serde_json::from_value(v).ok()
    }
}

/// `resp` for a peer of another contract version. The action has been answered, so the status
/// stays and only what cannot be read goes. The exception is a question the person could not
/// read: nobody may confirm it, so it becomes a refusal.
fn older_response(resp: ActionResponse) -> serde_json::Result<Value> {
    let refused = crate::control::rejected(
        resp.request_id.clone(),
        ErrorCode::Refused.as_str(),
        ErrorCode::Refused.key(),
    );
    let mut v = serde_json::to_value(resp)?;
    let mut unreadable = |part: &str| !trim_for_older("ux_act", &mut v[part]);
    if unreadable("challenge") {
        return serde_json::to_value(refused);
    }
    let [error, receipt, result] = ["error", "receipt", "result"].map(&mut unreadable);
    if error {
        v["error"]["message"] = serde_json::to_value(WireError::new(ErrorCode::Refused).message)?;
    }
    if receipt {
        v["receipt"] = Value::Null;
    }
    if result {
        v["result"] = Value::Null;
    }
    Ok(v)
}

fn handle_line(shared: &Shared, line: &[u8], peer: &PeerContext, greeted: &mut Greeted) -> Outcome {
    let req = match decode_request(line) {
        Ok(r) => r,
        Err(e) => {
            if peer.level == PeerLevel::Deny {
                return Outcome::Close(refuse(shared, UNKNOWN_ID, None, peer));
            }
            return Outcome::Line(error_line(UNKNOWN_ID, &e));
        }
    };
    if peer.level == PeerLevel::Deny {
        return Outcome::Close(refuse(shared, UNKNOWN_ID, Some(req.op), peer));
    }
    if !allowed(peer.level, &req) {
        return Outcome::Line(refuse(shared, &req.id, Some(req.op), peer));
    }
    dispatch(shared, &req, peer, greeted)
}

/// Whether `level` may send `req`.
fn allowed(level: PeerLevel, req: &Request) -> bool {
    let snapshot = || req.args.get("name").and_then(Value::as_str) == Some("snapshot");
    let stop = || req.args.get("action").and_then(Value::as_str) == Some(ActionKind::Stop.as_str());
    match level {
        PeerLevel::Operate => true,
        PeerLevel::Deny => false,
        PeerLevel::ReadOnly => match req.op {
            UxOp::Hello => true,
            UxOp::Query => snapshot(),
            UxOp::Act | UxOp::Subscribe | UxOp::Lease => false,
        },
        PeerLevel::StopOnly => match req.op {
            UxOp::Hello | UxOp::Subscribe | UxOp::Lease => true,
            UxOp::Query => snapshot(),
            UxOp::Act => stop(),
        },
    }
}

const fn refusal_code(level: PeerLevel) -> ErrorCode {
    match level {
        PeerLevel::ReadOnly => ErrorCode::ReadOnly,
        PeerLevel::StopOnly => ErrorCode::StopOnly,
        PeerLevel::Deny | PeerLevel::Operate => ErrorCode::Denied,
    }
}

/// The refusal for a level: its code and key alone, as `error.*` keys take no arguments
/// (DESIGN.md §27.12). The reason and the agent's name reach the peer in the `ux_hello` answer.
fn refuse(shared: &Shared, id: &str, op: Option<UxOp>, peer: &PeerContext) -> Vec<u8> {
    note_refusal(shared, op, peer, Instant::now());
    // Asked again, the manager may well get to look at this peer: a client told `denied` would
    // end its session, and `orch stop` would leave no file.
    let code = if peer.reasons.iter().any(|r| r == NOT_LOOKED_AT) {
        ErrorCode::Busy
    } else {
        refusal_code(peer.level)
    };
    error_line(id, &WireError::new(code))
}

fn note_refusal(shared: &Shared, op: Option<UxOp>, peer: &PeerContext, now: Instant) {
    let Some(on_refusal) = &shared.opts.on_refusal else {
        return;
    };
    let rec = Refusal {
        reason: peer.reason().to_string(),
        level: peer.level,
        op: op.map(UxOp::as_str),
        name: peer.agent.clone(),
    };
    if shared.refusals.note(&rec, now) {
        // Recording must never break the answer to the peer.
        let _ = catch_unwind(AssertUnwindSafe(|| on_refusal(&rec)));
    }
}

fn reply(id: &str, result: Result<Value, WireError>) -> Vec<u8> {
    match result.and_then(|v| ok_line(id, v)) {
        Ok(line) => line,
        Err(e) => error_line(id, &e),
    }
}

fn internal() -> WireError {
    WireError::new(ErrorCode::Internal)
}

fn bad() -> WireError {
    WireError::new(ErrorCode::BadRequest)
}

fn dispatch(shared: &Shared, req: &Request, peer: &PeerContext, greeted: &mut Greeted) -> Outcome {
    let id = req.id.as_str();
    let call = |f: &dyn Fn() -> Result<Value, WireError>| {
        catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| Err(internal()))
    };
    match req.op {
        UxOp::Hello => {
            let result = hello(&req.args, peer);
            if let Ok(v) = &result {
                greeted.current = v["contract_match"] == Value::Bool(true);
            }
            Outcome::Line(reply(id, result))
        }
        UxOp::Query => {
            let name = match req.args.get("name") {
                Some(Value::String(n)) if QUERIES.contains(&n.as_str()) => n.as_str(),
                _ => return Outcome::Line(error_line(id, &bad())),
            };
            let mut args = req.args.clone();
            args.remove("name");
            let result = call(&|| shared.handler.query(name, &args, peer));
            Outcome::Line(reply(id, result.and_then(|v| greeted.answer(name, v))))
        }
        UxOp::Act => {
            let action: ActionRequest =
                match serde_json::from_value(Value::Object(req.args.clone())) {
                    Ok(a) => a,
                    Err(_) => return Outcome::Line(error_line(id, &bad())),
                };
            let request_id = action.request_id.clone();
            let peer = PeerContext {
                shows_folders: greeted.shows_folders(),
                ..peer.clone()
            };
            let result = call(&|| {
                let mut resp = shared.handler.act(action.clone(), &peer)?;
                resp.request_id.clone_from(&request_id);
                greeted.acted(resp)
            });
            Outcome::Line(reply(id, result))
        }
        UxOp::Subscribe => {
            let (since_seq, lease) = match subscribe_args(&req.args) {
                Ok(a) => a,
                Err(e) => return Outcome::Line(error_line(id, &e)),
            };
            let started = catch_unwind(AssertUnwindSafe(|| {
                shared.handler.subscribe(since_seq, lease, peer)
            }))
            .unwrap_or_else(|_| Err(internal()));
            match started {
                Ok(source) => match ok_line(id, json!({"subscribed": true, "lease": lease})) {
                    Ok(line) => Outcome::Stream(line, source),
                    Err(e) => Outcome::Line(error_line(id, &e)),
                },
                Err(e) => Outcome::Line(error_line(id, &e)),
            }
        }
        // A lease is renewed on the connection that subscribed with it.
        UxOp::Lease => Outcome::Line(error_line(id, &WireError::new(ErrorCode::Conflict))),
    }
}

fn hello(args: &Map<String, Value>, peer: &PeerContext) -> Result<Value, WireError> {
    if args.keys().any(|k| k.as_str() != "contract_version") {
        return Err(bad());
    }
    let theirs = match args.get("contract_version") {
        None => None,
        Some(Value::String(v)) => Some(v.as_str()),
        Some(_) => return Err(bad()),
    };
    let mut result = json!({
        "protocol": PROTOCOL_VERSION,
        "contract_version": CONTRACT_VERSION,
        "contract_match": theirs.map(|v| v == CONTRACT_VERSION),
        "level": peer.level.as_str(),
        "reason": peer.reason(),
    });
    if let Some(agent) = &peer.agent {
        result["agent"] =
            serde_json::to_value(DisplayText::new(agent.clone(), TextOrigin::External))
                .map_err(|_| internal())?;
    }
    Ok(result)
}

fn subscribe_args(args: &Map<String, Value>) -> Result<(Option<i64>, bool), WireError> {
    if args
        .keys()
        .any(|k| !matches!(k.as_str(), "since_seq" | "lease"))
    {
        return Err(bad());
    }
    let since_seq = match args.get("since_seq") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_i64() {
            Some(n) if n >= 0 && !v.is_f64() => Some(n),
            _ => return Err(bad()),
        },
    };
    let lease = match args.get("lease") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(bad()),
    };
    Ok((since_seq, lease))
}

/// The socket path as text for messages (lossy).
#[must_use]
pub fn display_path(path: &Path) -> std::borrow::Cow<'_, str> {
    OsStr::to_string_lossy(path.as_os_str())
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::sync::atomic::AtomicI64;

    use orch_contract::{ActionStatus, UxEventBody};

    use super::*;
    use crate::peercheck::run_ps_within;

    fn ctx(level: PeerLevel, reasons: &[&str], agent: Option<&str>) -> PeerContext {
        PeerContext::new(
            Some(&PeerIdentity {
                pid: 42,
                uid: 501,
                pidversion: None,
            }),
            PeerVerdict {
                level,
                reasons: reasons.iter().map(ToString::to_string).collect(),
                agent: agent.map(str::to_string),
            },
        )
    }

    struct Ticks {
        n: i64,
        lease: bool,
    }

    impl EventSource for Ticks {
        fn next(&mut self, wait: Duration) -> Option<UxEvent> {
            std::thread::sleep(wait.min(Duration::from_millis(20)));
            self.n += 1;
            Some(UxEvent {
                run_id: "run-1".into(),
                seq: self.n,
                at: 1_765_400_000.0,
                body: UxEventBody::Heartbeat {},
            })
        }

        fn renew_lease(&mut self) -> bool {
            self.lease
        }
    }

    /// A source with a bug: dropping it panics.
    struct Bomb;

    impl EventSource for Bomb {
        fn next(&mut self, wait: Duration) -> Option<UxEvent> {
            std::thread::sleep(wait.min(Duration::from_millis(20)));
            None
        }

        fn renew_lease(&mut self) -> bool {
            false
        }
    }

    impl Drop for Bomb {
        fn drop(&mut self) {
            panic!("source bug");
        }
    }

    /// The `since_seq` that makes [`Fake`] hand out a [`Bomb`].
    const BOMB_SEQ: i64 = 666;
    /// The `since_seq` that makes [`Fake`] hand out [`Rows`].
    const ROWS_SEQ: i64 = 777;

    /// A to-do row with both fields added after the contract was fixed.
    fn later_row(item_id: &str) -> Value {
        json!({
            "item_id": item_id, "version": 1, "kind": "control_apply", "urgency": "decide_now",
            "level": "high", "target": null,
            "title": {"key": "todo.control_apply.title", "args": {}, "text_args": {}},
            "detail": null, "created_at": 1.0, "actions": [], "premise_report": null,
            "one_way": [], "package": null,
            "proof": {"bundle_id": "b1", "milestone": "M1"},
            "control_apply": {"plan_hash": "a".repeat(64)},
        })
    }

    /// Sends one `todo_upsert` of [`later_row`], one `places`, then heartbeats.
    struct Rows(i64);

    impl EventSource for Rows {
        fn next(&mut self, wait: Duration) -> Option<UxEvent> {
            std::thread::sleep(wait.min(Duration::from_millis(20)));
            self.0 += 1;
            let body = if self.0 == ROWS_SEQ + 1 {
                UxEventBody::TodoUpsert {
                    item: serde_json::from_value(later_row("r")).unwrap(),
                }
            } else if self.0 == ROWS_SEQ + 2 {
                UxEventBody::Places { places: Vec::new() }
            } else {
                UxEventBody::Heartbeat {}
            };
            Some(UxEvent {
                run_id: "run-1".into(),
                seq: self.0,
                at: 1_765_400_000.0,
                body,
            })
        }

        fn renew_lease(&mut self) -> bool {
            false
        }
    }

    #[derive(Default)]
    struct Fake {
        acts: AtomicI64,
        /// Counts the slow query's starts and ends: 1 while one runs, 2 once it is done.
        slow: AtomicI64,
        /// An action with the request id `hold` waits here until it is let go.
        held: Mutex<Option<bool>>,
        moved: Condvar,
        /// The snapshot's to-do board, when a test gives one.
        todo: Mutex<Option<Value>>,
        /// The answer to every action, when a test gives one.
        answer: Mutex<Option<ActionResponse>>,
    }

    impl Fake {
        /// Waits until an action with the request id `hold` is held.
        fn wait_held(&self) {
            let held = self.held.lock().unwrap();
            let (held, waited) = self
                .moved
                .wait_timeout_while(held, Duration::from_secs(10), |h| h.is_none())
                .unwrap();
            assert!(!waited.timed_out(), "no action was held");
            assert_eq!(*held, Some(true));
        }

        fn let_go(&self) {
            *self.held.lock().unwrap() = Some(false);
            self.moved.notify_all();
        }
    }

    impl Handler for Fake {
        fn query(
            &self,
            name: &str,
            args: &Map<String, Value>,
            _: &PeerContext,
        ) -> Result<Value, WireError> {
            match name {
                "snapshot" => Ok(match &*self.todo.lock().unwrap() {
                    Some(todo) => json!({"seq": 7, "todo": todo}),
                    None => json!({"seq": 7}),
                }),
                "peek" if args.contains_key("boom") => panic!("leaks /secret/path"),
                "peek" if args.contains_key("slow") => {
                    self.slow.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(500));
                    self.slow.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({}))
                }
                "raw_log" => Ok(json!({"text": "x".repeat(MAX_MESSAGE_BYTES)})),
                "settings" => {
                    Ok(json!({"rows": [{"key": "ui.mouse"}, {"key": "memory.max_workers"}]}))
                }
                _ => Err(WireError::new(ErrorCode::NotFound)),
            }
        }

        fn act(&self, req: ActionRequest, _: &PeerContext) -> Result<ActionResponse, WireError> {
            self.acts.fetch_add(1, Ordering::SeqCst);
            if req.request_id == "hold" {
                let mut held = self.held.lock().unwrap();
                *held = Some(true);
                self.moved.notify_all();
                let (_held, waited) = self
                    .moved
                    .wait_timeout_while(held, Duration::from_secs(10), |h| *h == Some(true))
                    .unwrap();
                assert!(!waited.timed_out(), "the held action was never let go");
            }
            if let Some(answer) = &*self.answer.lock().unwrap() {
                return Ok(answer.clone());
            }
            Ok(ActionResponse {
                request_id: "whatever".into(),
                status: ActionStatus::Accepted,
                receipt: None,
                error: None,
                challenge: None,
                effects: Vec::new(),
                result: None,
            })
            .map(|mut r| {
                assert!(!req.request_id.is_empty());
                r.status = ActionStatus::Accepted;
                r
            })
        }

        fn subscribe(
            &self,
            since_seq: Option<i64>,
            lease: bool,
            _: &PeerContext,
        ) -> Result<Box<dyn EventSource>, WireError> {
            if since_seq == Some(BOMB_SEQ) {
                return Ok(Box::new(Bomb));
            }
            if since_seq == Some(ROWS_SEQ) {
                return Ok(Box::new(Rows(ROWS_SEQ)));
            }
            Ok(Box::new(Ticks {
                n: since_seq.unwrap_or(0),
                lease,
            }))
        }
    }

    fn act_line(id: &str, action: &str) -> String {
        format!(
            r#"{{"v":1,"id":"{id}","op":"ux_act","args":{{"request_id":"r-1","action":"{action}","item_id":null,"target":null,"params":{{"kind":"{action}","scope":"all"}},"expect":{{}}}}}}"#
        )
    }

    struct Running {
        _dir: tempfile::TempDir,
        path: PathBuf,
        stopper: Stopper,
        thread: Option<std::thread::JoinHandle<HumanServer>>,
        refusals: Arc<Mutex<Vec<Refusal>>>,
        fake: Arc<Fake>,
    }

    impl Running {
        fn start(level: PeerLevel, max_connections: usize) -> Self {
            Self::noting(level, max_connections, |_| ())
        }

        fn noting(
            level: PeerLevel,
            max_connections: usize,
            note: impl Fn(&str) + Send + Sync + 'static,
        ) -> Self {
            let dir = tempfile::Builder::new()
                .prefix("hs")
                .tempdir_in("/tmp")
                .unwrap();
            let path = dir.path().join("sock/human/orch.sock");
            let refusals = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&refusals);
            let mut opts = ServerOptions::new(Arc::new(move |_: &UnixStream| {
                ctx(level, &["agent_host_app:Codex"], Some("Codex\u{1b}[31m"))
            }));
            opts.max_connections = max_connections;
            opts.note = Box::new(note);
            opts.read_timeout = Duration::from_secs(2);
            opts.on_refusal = Some(Box::new(move |r: &Refusal| {
                seen.lock().unwrap().push(r.clone())
            }));
            let fake = Arc::new(Fake::default());
            let server = HumanServer::bind(&path, Arc::clone(&fake) as _, opts).unwrap();
            let stopper = server.stopper();
            let thread = std::thread::spawn(move || {
                server.serve().unwrap();
                server
            });
            Self {
                _dir: dir,
                path,
                stopper,
                thread: Some(thread),
                refusals,
                fake,
            }
        }

        fn connect(&self) -> (UnixStream, BufReader<UnixStream>) {
            let c = UnixStream::connect(&self.path).unwrap();
            // Only bounds a test that hangs. macOS refuses it (EINVAL) once a busy server has
            // answered and closed.
            let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
            let r = BufReader::new(c.try_clone().unwrap());
            (c, r)
        }

        /// Whether a new connection gets a slot: a busy server answers at once, unasked.
        fn has_slot(&self) -> bool {
            let c = UnixStream::connect(&self.path).unwrap();
            // A busy server may have answered and closed already, and macOS then refuses
            // the option (EINVAL): that connection got no slot.
            if c.set_read_timeout(Some(Duration::from_millis(300)))
                .is_err()
            {
                return false;
            }
            let mut s = String::new();
            !matches!(BufReader::new(c).read_line(&mut s), Ok(n) if n > 0)
        }

        /// The stopped server and the directory holding its socket.
        fn stop(mut self) -> (HumanServer, tempfile::TempDir) {
            self.stopper.stop();
            let server = self.thread.take().unwrap().join().unwrap();
            (server, self._dir)
        }
    }

    fn ask(c: &mut UnixStream, r: &mut BufReader<UnixStream>, line: &str) -> Value {
        c.write_all(line.as_bytes()).unwrap();
        c.write_all(b"\n").unwrap();
        read(r)
    }

    fn read(r: &mut BufReader<UnixStream>) -> Value {
        let mut s = String::new();
        r.read_line(&mut s).unwrap();
        serde_json::from_str(&s).unwrap()
    }

    /// The server ended the connection without answering. Linux reports a reset instead of
    /// the end of the stream when the server closed with bytes it had not read, such as an
    /// action line cut short by the stop.
    fn at_eof(r: &mut BufReader<UnixStream>) -> bool {
        let mut s = String::new();
        match r.read_line(&mut s) {
            Ok(0) => true,
            Err(e) => e.kind() == io::ErrorKind::ConnectionReset && s.is_empty(),
            Ok(_) => false,
        }
    }

    #[test]
    fn levels_gate_ops() {
        let req = |line: &str| decode_request(line.as_bytes()).unwrap();
        let hello = req(r#"{"v":1,"id":"a","op":"ux_hello"}"#);
        let snap = req(r#"{"v":1,"id":"a","op":"ux_query","args":{"name":"snapshot"}}"#);
        let peek = req(r#"{"v":1,"id":"a","op":"ux_query","args":{"name":"peek"}}"#);
        let sub = req(r#"{"v":1,"id":"a","op":"ux_subscribe"}"#);
        let stop = req(&act_line("a", "stop"));
        let pause = req(&act_line("a", "pause"));
        let table = [
            (PeerLevel::Deny, [false; 6]),
            (
                PeerLevel::ReadOnly,
                [true, true, false, false, false, false],
            ),
            (PeerLevel::StopOnly, [true, true, false, true, true, false]),
            (PeerLevel::Operate, [true; 6]),
        ];
        for (level, want) in table {
            let got = [&hello, &snap, &peek, &sub, &stop, &pause].map(|r| allowed(level, r));
            assert_eq!(got, want, "{level:?}");
        }
    }

    #[test]
    fn names_are_cleaned() {
        assert_eq!(
            safe_name(" Codex\u{1b}[31m\n").as_deref(),
            Some("Codex[31m")
        );
        assert_eq!(safe_name("\u{7}\t"), None);
        // Format, private-use, unassigned and non-ASCII spaces are not printable.
        assert_eq!(
            safe_name("Co\u{202e}dex\u{200b}\u{e000}\u{378}\u{a0}x").as_deref(),
            Some("Codexx")
        );
        assert_eq!(safe_name(&"a".repeat(50)).unwrap().len(), NAME_MAX);
    }

    #[test]
    fn refusals_are_recorded_once_a_minute() {
        let log = RefusalLog::default();
        let t0 = Instant::now();
        let rec = |op| Refusal {
            reason: "agent_host_app".into(),
            level: PeerLevel::StopOnly,
            op: Some(op),
            name: Some("Codex".into()),
        };
        assert!(log.note(&rec("ux_act"), t0));
        assert!(!log.note(&rec("ux_act"), t0 + Duration::from_secs(59)));
        assert!(log.note(&rec("ux_query"), t0 + Duration::from_secs(1)));
        assert!(log.note(&rec("ux_act"), t0 + Duration::from_secs(60)));
        for i in 0..REFUSAL_KEYS_MAX {
            let mut r = rec("ux_act");
            r.name = Some(format!("n{i}"));
            log.note(&r, t0 + Duration::from_secs(61));
        }
        let mut late = rec("ux_hello");
        late.name = Some("new".into());
        assert!(!log.note(&late, t0 + Duration::from_secs(62)));
        assert!(log.note(&late, t0 + Duration::from_secs(200)));
    }

    #[test]
    fn operate_peer_gets_answers() {
        let s = Running::start(PeerLevel::Operate, 4);
        let (mut c, mut r) = s.connect();
        let v = ask(
            &mut c,
            &mut r,
            r#"{"v":1,"id":"h","op":"ux_hello","args":{"contract_version":"0"}}"#,
        );
        assert_eq!(v["result"]["level"], "operate");
        assert_eq!(v["result"]["contract_version"], CONTRACT_VERSION);
        assert_eq!(v["result"]["contract_match"], false);
        assert_eq!(v["result"]["agent"]["origin"], "external");
        let v = ask(
            &mut c,
            &mut r,
            r#"{"v":1,"id":"q","op":"ux_query","args":{"name":"snapshot"}}"#,
        );
        assert_eq!(v, json!({"v":1,"id":"q","ok":true,"result":{"seq":7}}));
        let v = ask(
            &mut c,
            &mut r,
            r#"{"v":1,"id":"q2","op":"ux_query","args":{"name":"nope"}}"#,
        );
        assert_eq!(v["error"]["code"], "bad_request");
        let v = ask(
            &mut c,
            &mut r,
            r#"{"v":1,"id":"q3","op":"ux_query","args":{"name":"peek","boom":1}}"#,
        );
        assert_eq!(v["error"]["code"], "internal");
        assert!(!v.to_string().contains("secret"));
        let v = ask(
            &mut c,
            &mut r,
            r#"{"v":1,"id":"q4","op":"ux_query","args":{"name":"raw_log"}}"#,
        );
        assert_eq!(v["error"]["code"], "too_large");
        let v = ask(&mut c, &mut r, &act_line("a", "pause"));
        assert_eq!(v["result"]["request_id"], "r-1");
        assert_eq!(v["result"]["status"], "accepted");
        let v = ask(
            &mut c,
            &mut r,
            r#"{"v":1,"id":"b","op":"ux_act","args":{"action":"stop"}}"#,
        );
        assert_eq!(v["error"]["code"], "bad_request");
        let v = ask(
            &mut c,
            &mut r,
            "{\"v\":1,\"id\":\"x\",\"op\":\"ux_hello\",\"id\":\"y\"}",
        );
        assert_eq!(
            (v["id"].as_str(), v["error"]["code"].as_str()),
            (Some("-"), Some("bad_request"))
        );
        let v = ask(&mut c, &mut r, r#"{"v":1,"id":"l","op":"ux_lease"}"#);
        assert_eq!(v["error"]["code"], "conflict");
        // A line over the cap ends the connection. Exactly the cap with no newline is
        // already over it, and the server reads every byte before it closes, so the
        // write cannot race the close (macOS fails a write after it).
        c.write_all(&vec![b'a'; MAX_MESSAGE_BYTES]).unwrap();
        let v = read(&mut r);
        assert_eq!(v["error"]["code"], "too_large");
        assert!(at_eof(&mut r));
        assert!(s.refusals.lock().unwrap().is_empty());
        s.stop();
    }

    /// The to-do rows of a snapshot: which of the fields added later each one carries.
    fn later_keys(snapshot: &Value) -> Vec<(String, bool, bool)> {
        ["decide_now", "fyi"]
            .iter()
            .flat_map(|list| snapshot["result"]["todo"][list].as_array().unwrap().clone())
            .map(|row| {
                let m = row.as_object().unwrap();
                let id = m["item_id"].as_str().unwrap().to_owned();
                (id, m.contains_key("proof"), m.contains_key("control_apply"))
            })
            .collect()
    }

    #[test]
    fn only_a_peer_of_this_contract_version_gets_the_fields_added_later() {
        let s = Running::start(PeerLevel::Operate, 4);
        *s.fake.todo.lock().unwrap() =
            Some(json!({"decide_now": [later_row("a")], "fyi": [later_row("b")]}));
        let snapshot = r#"{"v":1,"id":"q","op":"ux_query","args":{"name":"snapshot"}}"#;
        let current = format!(
            r#"{{"v":1,"id":"h","op":"ux_hello","args":{{"contract_version":"{CONTRACT_VERSION}"}}}}"#
        );
        let older = r#"{"v":1,"id":"h","op":"ux_hello","args":{"contract_version":"2.0"}}"#;
        let both = |id: &str| (id.to_owned(), true, true);
        let none = |id: &str| (id.to_owned(), false, false);
        let (mut c, mut r) = s.connect();
        // Before any hello, then after one of another version, and of none.
        assert_eq!(
            later_keys(&ask(&mut c, &mut r, snapshot)),
            [none("a"), none("b")]
        );
        assert_eq!(
            ask(&mut c, &mut r, older)["result"]["contract_match"],
            false
        );
        assert_eq!(
            later_keys(&ask(&mut c, &mut r, snapshot)),
            [none("a"), none("b")]
        );
        // This version: the rows as the handler gave them. A later hello counts.
        assert_eq!(
            ask(&mut c, &mut r, &current)["result"]["contract_match"],
            true
        );
        let v = ask(&mut c, &mut r, snapshot);
        assert_eq!(later_keys(&v), [both("a"), both("b")]);
        assert_eq!(v["result"]["todo"]["decide_now"][0], later_row("a"));
        assert_eq!(
            ask(&mut c, &mut r, older)["result"]["contract_match"],
            false
        );
        assert_eq!(
            later_keys(&ask(&mut c, &mut r, snapshot)),
            [none("a"), none("b")]
        );
        let no_version = r#"{"v":1,"id":"h","op":"ux_hello"}"#;
        assert_eq!(
            ask(&mut c, &mut r, &current)["result"]["contract_match"],
            true
        );
        assert_eq!(
            ask(&mut c, &mut r, no_version)["result"]["contract_match"],
            Value::Null
        );
        assert_eq!(
            later_keys(&ask(&mut c, &mut r, snapshot)),
            [none("a"), none("b")]
        );
        // Each connection by its own hello.
        assert_eq!(
            ask(&mut c, &mut r, &current)["result"]["contract_match"],
            true
        );
        let (mut c2, mut r2) = s.connect();
        assert_eq!(
            later_keys(&ask(&mut c2, &mut r2, snapshot)),
            [none("a"), none("b")]
        );
        assert_eq!(
            later_keys(&ask(&mut c, &mut r, snapshot)),
            [both("a"), both("b")]
        );
        // Everything else of a row is left as it was.
        let mut stripped = later_row("a");
        stripped.as_object_mut().unwrap().remove("proof");
        stripped.as_object_mut().unwrap().remove("control_apply");
        let v = ask(&mut c2, &mut r2, snapshot);
        assert_eq!(v["result"]["todo"]["decide_now"][0], stripped);
        assert_eq!(v["result"]["seq"], 7);
        // Every query, not the snapshot alone.
        let settings = r#"{"v":1,"id":"q","op":"ux_query","args":{"name":"settings"}}"#;
        assert_eq!(
            ask(&mut c2, &mut r2, settings)["result"]["rows"],
            json!([{"key": "ui.mouse"}])
        );
        let v = ask(&mut c, &mut r, settings);
        assert_eq!(v["result"]["rows"].as_array().unwrap().len(), 2);
        s.stop();
    }

    #[test]
    fn an_older_peer_gets_an_action_answer_it_can_read() {
        let line = |key: &str| json!({"key": key, "args": {}, "text_args": {}});
        let answer = |status: &str, part: &str, value: Value| {
            let mut v = json!({
                "request_id": "r-1", "status": status, "receipt": null, "error": null,
                "challenge": null, "effects": [], "result": null,
            });
            v[part] = value;
            v
        };
        let error = |code: &str, key: &str| {
            answer(
                "rejected",
                "error",
                json!({"code": code, "message": line(key)}),
            )
        };
        let question = |op: &str, key: &str| {
            let challenge = json!({
                "challenge_id": "c-1", "op": op, "op_label": line(key), "human_only": true,
                "expires_at": 1_765_400_060.0,
            });
            answer("needs_confirm", "challenge", challenge)
        };
        let violations = |keys: &[&str]| {
            let list: Vec<Value> = keys
                .iter()
                .map(|k| json!({"field_path": "a", "code": "b", "message": line(k)}))
                .collect();
            answer(
                "rejected",
                "result",
                json!({"kind": "violations", "violations": list}),
            )
        };
        let command = |key: &str| {
            let result = json!({"kind": "suspend_command", "argv": ["x"], "hint": line(key)});
            answer("done", "result", result)
        };
        let receipt = |key: &str| {
            let receipt = json!({"receipt_id": "f1", "message": line(key)});
            answer("accepted", "receipt", receipt)
        };
        let refused = error("refused", "error.refused");
        let cases = [
            // The refusal stays, in words this peer has.
            (error("refused", "error.single_judge"), refused.clone()),
            (
                error("conflict", "error.conflict"),
                error("conflict", "error.conflict"),
            ),
            // Nobody may confirm a question they could not read.
            (question("resume", "confirm.resume_repo"), refused.clone()),
            (question("goal_cancel", "confirm.resume_all"), refused),
            (
                question("resume", "confirm.resume_all"),
                question("resume", "confirm.resume_all"),
            ),
            // The action has run: its status stays, and what cannot be read goes.
            (
                violations(&["violation.intake", "size.files"]),
                violations(&["violation.intake"]),
            ),
            (command("size.files"), answer("done", "result", Value::Null)),
            (command("receipt.received"), command("receipt.received")),
            (
                receipt("size.files"),
                answer("accepted", "receipt", Value::Null),
            ),
        ];
        let s = Running::start(PeerLevel::Operate, 4);
        let hello = |version: &str| {
            format!(
                r#"{{"v":1,"id":"h","op":"ux_hello","args":{{"contract_version":"{version}"}}}}"#
            )
        };
        let (mut same, mut same_r) = s.connect();
        ask(&mut same, &mut same_r, &hello(CONTRACT_VERSION));
        let (mut older, mut older_r) = s.connect();
        ask(&mut older, &mut older_r, &hello("2.0"));
        let (mut silent, mut silent_r) = s.connect();
        for (given, left) in cases {
            *s.fake.answer.lock().unwrap() = Some(serde_json::from_value(given.clone()).unwrap());
            let act = act_line("a", "pause");
            assert_eq!(ask(&mut same, &mut same_r, &act)["result"], given);
            assert_eq!(ask(&mut older, &mut older_r, &act)["result"], left);
            assert_eq!(ask(&mut silent, &mut silent_r, &act)["result"], left);
        }
        s.stop();
    }

    /// The `todo_upsert` a subscription sends and the event after it, after `hello` when one is
    /// given.
    fn first_rows(s: &Running, hello: Option<&str>) -> (Value, Value) {
        let (mut c, mut r) = s.connect();
        if let Some(hello) = hello {
            assert_eq!(ask(&mut c, &mut r, hello)["ok"], true);
        }
        let sub =
            format!(r#"{{"v":1,"id":"s","op":"ux_subscribe","args":{{"since_seq":{ROWS_SEQ}}}}}"#);
        assert_eq!(ask(&mut c, &mut r, &sub)["result"]["subscribed"], true);
        // The source sends the row first; a few heartbeats may not come before it.
        for _ in 0..50 {
            let v = read(&mut r);
            if v["event"]["body"]["kind"] == "todo_upsert" {
                let next = read(&mut r);
                assert_eq!(next["event"]["seq"], ROWS_SEQ + 2);
                return (
                    v["event"]["body"]["item"].clone(),
                    next["event"]["body"].clone(),
                );
            }
        }
        panic!("no todo_upsert came");
    }

    #[test]
    fn a_stream_sends_the_fields_added_later_to_a_peer_of_this_version_only() {
        let s = Running::start(PeerLevel::Operate, 4);
        let current = format!(
            r#"{{"v":1,"id":"h","op":"ux_hello","args":{{"contract_version":"{CONTRACT_VERSION}"}}}}"#
        );
        let places = json!({"kind": "places", "places": []});
        assert_eq!(first_rows(&s, Some(&current)), (later_row("r"), places));
        let mut stripped = later_row("r");
        stripped.as_object_mut().unwrap().remove("proof");
        stripped.as_object_mut().unwrap().remove("control_apply");
        let older = r#"{"v":1,"id":"h","op":"ux_hello","args":{"contract_version":"2.0"}}"#;
        // An event kind it does not know becomes one that makes it read the snapshot again.
        let resync = json!({"kind": "resync_required", "reason": "contract_version"});
        assert_eq!(
            first_rows(&s, Some(older)),
            (stripped.clone(), resync.clone())
        );
        assert_eq!(first_rows(&s, None), (stripped, resync));
        s.stop();
    }

    #[test]
    fn a_design_in_folders_makes_a_screen_without_them_read_the_snapshot_again() {
        let design = include_str!("../../tests/fixtures/design_before_folders.json");
        let mut design: Value = serde_json::from_str(design).unwrap();
        let mut sent = |cwd: &str, current| {
            design["contracts"]["environment"]["packages"][0]["cwd"] = cwd.into();
            let mut ev: UxEvent = serde_json::from_value(json!({
                "run_id": "r", "seq": 1, "at": 1.0,
                "body": {"kind": "phase0_update", "session": {
                    "goal_id": "G1", "phase": "blueprint", "attachments": [], "questions": [],
                    "input_text": DisplayText::new("a", TextOrigin::Human),
                    "folder": {"path_display": "~/a", "kind": "git", "default_branch": null,
                        "dirty_files": null, "manifests": [], "languages": []},
                    "approval_mode": "review_important", "blueprint": design, "prepare": null,
                    "plan": null, "countdown_deadline": null, "failure": null}},
            }))
            .unwrap();
            serde_json::to_value(&Greeted { current }.event(&mut ev).body).unwrap()
        };
        let resync = json!({"kind": "resync_required", "reason": "contract_version"});
        assert_eq!(sent("web", false), resync);
        assert_eq!(sent("web", true) == resync, !SCREENS_SHOW_FOLDERS);
        for current in [false, true] {
            assert_eq!(sent(".", current)["session"]["blueprint"]["version"], 1);
        }
    }

    #[test]
    fn readonly_and_stop_only_peers_are_limited() {
        let s = Running::start(PeerLevel::ReadOnly, 4);
        let (mut c, mut r) = s.connect();
        let v = ask(
            &mut c,
            &mut r,
            r#"{"v":1,"id":"q","op":"ux_query","args":{"name":"snapshot"}}"#,
        );
        assert_eq!(v["ok"], true);
        let v = ask(&mut c, &mut r, &act_line("a", "stop"));
        assert_eq!(v["error"]["code"], "readonly");
        assert_eq!(
            v["error"]["message"],
            json!({"key": "error.readonly", "args": {}, "text_args": {}})
        );
        // The reason and the agent's name come with hello instead.
        let v = ask(&mut c, &mut r, r#"{"v":1,"id":"h","op":"ux_hello"}"#);
        assert_eq!(v["result"]["reason"], "agent_host_app");
        assert_eq!(v["result"]["agent"]["text"], "Codex[31m");
        assert_eq!(v["result"]["agent"]["tainted"], true);
        let v = ask(&mut c, &mut r, &act_line("a2", "stop"));
        assert_eq!(v["error"]["code"], "readonly");
        let recs = s.refusals.lock().unwrap().clone();
        assert_eq!(recs.len(), 1, "the same refusal is recorded once");
        assert_eq!(recs[0].op, Some("ux_act"));
        s.stop();

        let s = Running::start(PeerLevel::StopOnly, 4);
        let (mut c, mut r) = s.connect();
        let v = ask(&mut c, &mut r, &act_line("a", "stop"));
        assert_eq!(v["result"]["status"], "accepted");
        let v = ask(&mut c, &mut r, &act_line("b", "pause"));
        assert_eq!(v["error"]["code"], "stop_only");
        let v = ask(
            &mut c,
            &mut r,
            r#"{"v":1,"id":"p","op":"ux_query","args":{"name":"peek"}}"#,
        );
        assert_eq!(v["error"]["code"], "stop_only");
        s.stop();
    }

    #[test]
    fn deny_peer_gets_one_answer() {
        let s = Running::start(PeerLevel::Deny, 4);
        let (mut c, mut r) = s.connect();
        let v = ask(&mut c, &mut r, r#"{"v":1,"id":"h","op":"ux_hello"}"#);
        assert_eq!(
            (v["id"].as_str(), v["error"]["code"].as_str()),
            (Some("-"), Some("denied"))
        );
        assert!(at_eof(&mut r));
        // Saying nothing is also cut short.
        let (_c, mut r) = s.connect();
        let t = Instant::now();
        assert!(at_eof(&mut r));
        assert!(t.elapsed() < Duration::from_secs(2));
        s.stop();
    }

    #[test]
    fn a_trickled_line_is_cut_off_at_the_read_timeout() {
        // `Running` reads with a 2 s timeout. A stuck client that sends a byte now and then,
        // each well inside the timeout but never a whole line, is still closed by then.
        let s = Running::start(PeerLevel::Operate, 4);
        let (c, mut r) = s.connect();
        let mut w = c.try_clone().unwrap();
        let trickle = std::thread::spawn(move || {
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(6) && w.write_all(b" ").is_ok() {
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        let t = Instant::now();
        assert!(at_eof(&mut r), "a trickling connection is kept open");
        assert!(t.elapsed() < Duration::from_secs(4));
        trickle.join().unwrap();
        s.stop();
    }

    #[test]
    fn busy_past_the_connection_limit() {
        let s = Running::start(PeerLevel::Operate, 1);
        let (mut c, mut r) = s.connect();
        let v = ask(&mut c, &mut r, r#"{"v":1,"id":"h","op":"ux_hello"}"#);
        assert_eq!(v["ok"], true);
        let (_c2, mut r2) = s.connect();
        let v = read(&mut r2);
        assert_eq!(v["error"]["code"], "busy");
        assert!(at_eof(&mut r2));
        drop((c, r));
        std::thread::sleep(Duration::from_millis(300));
        let (mut c3, mut r3) = s.connect();
        let v = ask(&mut c3, &mut r3, r#"{"v":1,"id":"h","op":"ux_hello"}"#);
        assert_eq!(v["ok"], true);
        s.stop();
    }

    #[test]
    fn a_connection_that_panics_gives_its_slot_back() {
        let s = Running::start(PeerLevel::Operate, 1);
        let (mut c, mut r) = s.connect();
        let v = ask(
            &mut c,
            &mut r,
            &format!(r#"{{"v":1,"id":"s","op":"ux_subscribe","args":{{"since_seq":{BOMB_SEQ}}}}}"#),
        );
        assert_eq!(v["result"]["subscribed"], true);
        // Leaving ends the stream; dropping the source then panics on the connection's thread.
        drop((c, r));
        let t = Instant::now();
        while !s.has_slot() {
            assert!(
                t.elapsed() < Duration::from_secs(5),
                "the connection that panicked kept its slot"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        s.stop();
    }

    #[test]
    fn subscribe_streams_events_and_takes_leases() {
        let s = Running::start(PeerLevel::Operate, 4);
        let (mut c, mut r) = s.connect();
        let v = ask(
            &mut c,
            &mut r,
            r#"{"v":1,"id":"s","op":"ux_subscribe","args":{"since_seq":10,"lease":true}}"#,
        );
        assert_eq!(v["result"], json!({"subscribed": true, "lease": true}));
        let ev = read(&mut r);
        assert_eq!(ev["stream"], "ux");
        assert_eq!(ev["event"]["seq"], 11);
        assert_eq!(ev["event"]["body"]["kind"], "heartbeat");
        c.write_all(b"{\"v\":1,\"id\":\"l1\",\"op\":\"ux_lease\"}\n")
            .unwrap();
        c.write_all(b"{\"v\":1,\"id\":\"q\",\"op\":\"ux_hello\"}\n")
            .unwrap();
        let (mut lease, mut other) = (None, None);
        for _ in 0..200 {
            let v = read(&mut r);
            match v["id"].as_str() {
                Some("l1") => lease = Some(v),
                Some("q") => other = Some(v),
                _ => assert_eq!(v["stream"], "ux"),
            }
            if lease.is_some() && other.is_some() {
                break;
            }
        }
        assert_eq!(lease.unwrap()["result"]["lease"], true);
        assert_eq!(other.unwrap()["error"]["code"], "bad_request");
        drop((c, r));
        let v = {
            let (mut c, mut r) = s.connect();
            ask(
                &mut c,
                &mut r,
                r#"{"v":1,"id":"s","op":"ux_subscribe","args":{"since_seq":-1}}"#,
            )
        };
        assert_eq!(v["error"]["code"], "bad_request");
        s.stop();
    }

    #[test]
    fn a_stream_peer_that_outpaces_its_answers_is_dropped() {
        // A stuck subscriber keeps sending lines but never reads: the answers back up behind
        // the events, and the peer is dropped instead of having them queued without end.
        // One slot, so that the slot coming back shows the server ended the connection.
        let s = Running::start(PeerLevel::Operate, 1);
        let (mut c, mut r) = s.connect();
        let v = ask(&mut c, &mut r, r#"{"v":1,"id":"s","op":"ux_subscribe"}"#);
        assert_eq!(v["result"]["subscribed"], true);
        c.set_write_timeout(Some(Duration::from_secs(1))).unwrap();
        let lines = b"{\"v\":1,\"id\":\"q\",\"op\":\"ux_hello\"}\n".repeat(16);
        let t = Instant::now();
        let err = loop {
            match c.write_all(&lines) {
                Ok(()) => {
                    assert!(
                        t.elapsed() < Duration::from_secs(5),
                        "the server keeps taking lines from a peer that does not read"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => break e,
            }
        };
        // A server that only stopped reading would let our own write timeout end the loop.
        assert!(
            !matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ),
            "the write timed out instead of finding the connection closed: {err:?}"
        );
        let t = Instant::now();
        while !s.has_slot() {
            assert!(
                t.elapsed() < Duration::from_secs(5),
                "the dropped peer kept its slot"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        drop((c, r));
        s.stop();
    }

    #[test]
    fn socket_file_is_private_and_cleaned_up() {
        let s = Running::start(PeerLevel::Operate, 4);
        let path = s.path.clone();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert!(meta.file_type().is_socket());
        assert_eq!(meta.mode() & 0o777, 0o600);
        let dir = std::fs::symlink_metadata(path.parent().unwrap()).unwrap();
        assert_eq!(dir.mode() & 0o777, 0o700);
        // A second manager on the same path is refused while the first answers.
        let err = HumanServer::bind(
            &path,
            Arc::new(Fake::default()),
            ServerOptions::new(Arc::new(|_: &UnixStream| {
                ctx(PeerLevel::Operate, &[], None)
            })),
        )
        .err()
        .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        let (server, _dir) = s.stop();
        assert!(path.exists());
        drop(server);
        assert!(!path.exists());
    }

    #[test]
    fn a_stopped_server_closes_its_connections_and_acts_on_nothing_more() {
        // Team B's repro on PR #49: an action's last byte arrives after serve() has returned
        // and the socket file is gone.
        let s = Running::start(PeerLevel::Operate, 4);
        let (path, fake) = (s.path.clone(), Arc::clone(&s.fake));
        let (mut c, mut r) = s.connect();
        let v = ask(&mut c, &mut r, r#"{"v":1,"id":"h","op":"ux_hello"}"#);
        assert_eq!(v["ok"], true);
        c.write_all(act_line("a", "pause").as_bytes()).unwrap();
        let t = Instant::now();
        let (server, _dir) = s.stop();
        // Within a poll, not after the connection's read timeout (2 s here).
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        drop(server);
        assert!(!path.exists());
        let _ = c.write_all(b"\n"); // fails if the connection is already shut
        let t = Instant::now();
        assert!(at_eof(&mut r));
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        assert_eq!(fake.acts.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_idle_connection_ends_with_the_stop_and_a_later_request_is_not_acted_on() {
        // Team B's second case on PR #49: a connection with nothing pending when the stop
        // came, then a whole request once serve() has returned.
        let s = Running::start(PeerLevel::Operate, 4);
        let fake = Arc::clone(&s.fake);
        let (mut c, mut r) = s.connect();
        let v = ask(&mut c, &mut r, r#"{"v":1,"id":"h","op":"ux_hello"}"#);
        assert_eq!(v["ok"], true);
        let t = Instant::now();
        let (server, _dir) = s.stop();
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        drop(server);
        let _ = c.write_all(act_line("a", "pause").as_bytes());
        let _ = c.write_all(b"\n");
        assert!(at_eof(&mut r));
        assert_eq!(fake.acts.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_line_finished_after_the_stop_is_not_acted_on() {
        let s = Running::start(PeerLevel::Operate, 4);
        let fake = Arc::clone(&s.fake);
        let (mut c, mut r) = s.connect();
        let v = ask(&mut c, &mut r, r#"{"v":1,"id":"h","op":"ux_hello"}"#);
        assert_eq!(v["ok"], true);
        c.write_all(act_line("a", "pause").as_bytes()).unwrap();
        // The line ends before the accept loop sees the stop: it looks once a poll.
        s.stopper.stop();
        let _ = c.write_all(b"\n");
        assert!(at_eof(&mut r));
        s.stop();
        assert_eq!(fake.acts.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_answer_under_way_when_the_stop_comes_is_still_sent() {
        // Team B on PR #213: the manager had answered, the connection's thread had not
        // written it yet, and the stop shut the connection first. The action ran, so its
        // answer is still the one to give.
        let s = Running::start(PeerLevel::Operate, 4);
        let fake = Arc::clone(&s.fake);
        let (mut c, mut r) = s.connect();
        let line =
            act_line("a", "pause").replace(r#""request_id":"r-1""#, r#""request_id":"hold""#);
        c.write_all(line.as_bytes()).unwrap();
        c.write_all(b"\n").unwrap();
        fake.wait_held();
        let t = Instant::now();
        s.stopper.stop();
        // Past a poll: the accept loop has seen the stop and the connections are being shut.
        std::thread::sleep(POLL * 3);
        fake.let_go();
        let v = read(&mut r);
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(v["result"]["request_id"], "hold", "{v}");
        // Nothing more is read once it is written.
        let _ = c.write_all(act_line("b", "pause").as_bytes());
        let _ = c.write_all(b"\n");
        assert!(at_eof(&mut r));
        let (server, _dir) = s.stop();
        assert!(t.elapsed() < STOP_WAIT, "{:?}", t.elapsed());
        assert!(server.shared.conns().open.is_empty());
        assert_eq!(fake.acts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn serve_returns_once_its_connection_threads_are_done() {
        let s = Running::start(PeerLevel::Operate, 4);
        let fake = Arc::clone(&s.fake);
        let (mut c, _r) = s.connect();
        c.write_all(
            b"{\"v\":1,\"id\":\"q\",\"op\":\"ux_query\",\"args\":{\"name\":\"peek\",\"slow\":1}}\n",
        )
        .unwrap();
        let t = Instant::now();
        while fake.slow.load(Ordering::SeqCst) == 0 && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let (server, _dir) = s.stop();
        // The handler call under way when the stop came has ended, and so has its thread.
        assert_eq!(fake.slow.load(Ordering::SeqCst), 2);
        assert!(server.shared.conns().open.is_empty());
    }

    #[test]
    fn accept_failures_are_retried_paused_or_fatal() {
        let os = io::Error::from_raw_os_error;
        for kind in [
            io::ErrorKind::WouldBlock,
            io::ErrorKind::Interrupted,
            io::ErrorKind::ConnectionAborted,
        ] {
            assert_eq!(
                accept_failure(&io::Error::from(kind)),
                AcceptFailure::Retry,
                "{kind:?}"
            );
        }
        for errno in [libc::EAGAIN, libc::EINTR, libc::ECONNABORTED] {
            assert_eq!(accept_failure(&os(errno)), AcceptFailure::Retry, "{errno}");
        }
        for errno in [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM] {
            assert_eq!(accept_failure(&os(errno)), AcceptFailure::Pause, "{errno}");
        }
        for errno in [libc::EBADF, libc::EINVAL, libc::ENOTSOCK, libc::EFAULT] {
            assert_eq!(accept_failure(&os(errno)), AcceptFailure::Fatal, "{errno}");
        }
    }

    /// Set in the child [`a_server_out_of_descriptors_accepts_again_once_they_are_back`]
    /// starts.
    const FD_CHILD: &str = "ORCH_TEST_ACCEPT_FD_CHILD";

    #[test]
    fn a_server_out_of_descriptors_accepts_again_once_they_are_back() {
        // The descriptor limit is the process's: lower it only in a child running one test.
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "human::server::tests::child_runs_out_of_descriptors",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(FD_CHILD, "1")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        // "1 passed": the child found the test and ran it.
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
    }

    /// User and system time this process has used.
    fn cpu_time() -> Duration {
        // SAFETY: all zeroes is a valid rusage.
        let mut u: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: getrusage writes one valid rusage we own.
        assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &raw mut u) }, 0);
        let tv = |t: libc::timeval| {
            Duration::from_secs(u64::try_from(t.tv_sec).unwrap())
                + Duration::from_micros(u64::try_from(t.tv_usec).unwrap())
        };
        tv(u.ru_utime) + tv(u.ru_stime)
    }

    #[test]
    fn child_runs_out_of_descriptors() {
        if std::env::var_os(FD_CHILD).is_none() {
            return;
        }
        let s = Running::start(PeerLevel::Operate, 4);
        let first = std::fs::File::open("/dev/null").unwrap();
        // A limit a little above the lowest free descriptor fills the table quickly.
        let lowest = libc::rlim_t::try_from(first.as_raw_fd()).unwrap();
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: getrlimit writes one valid rlimit we own.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut lim) },
            0
        );
        lim.rlim_cur = lim.rlim_cur.min(lowest + 32);
        // SAFETY: setrlimit reads one valid rlimit; the lower limit is this child's alone.
        assert_eq!(
            unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const lim) },
            0
        );
        let mut held = vec![first];
        loop {
            match std::fs::File::open("/dev/null") {
                Ok(f) => held.push(f),
                Err(e) => {
                    assert_eq!(e.raw_os_error(), Some(libc::EMFILE), "{e}");
                    break;
                }
            }
        }
        // One descriptor for a client and none left for the server to accept it with.
        held.pop();
        let _waiting = UnixStream::connect(&s.path).unwrap();
        let before = cpu_time();
        std::thread::sleep(POLL * 3);
        // The waiting connection may keep the listener readable: the server must not spin.
        let spent = cpu_time() - before;
        assert!(spent < POLL, "{spent:?} of CPU while out of descriptors");
        drop(held);
        let (mut c, mut r) = s.connect();
        let v = ask(&mut c, &mut r, r#"{"v":1,"id":"h","op":"ux_hello"}"#);
        assert_eq!(v["result"]["level"], "operate");
        s.stop();
    }

    #[test]
    fn a_socket_file_that_fails_the_check_is_left_alone() {
        let dir = tempfile::Builder::new()
            .prefix("hs")
            .tempdir_in("/tmp")
            .unwrap();
        let path = dir.path().join("orch.sock");
        let listener = UnixListener::bind(&path).unwrap();
        // Something else now sits where the socket was bound.
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"not ours").unwrap();
        let opts = ServerOptions::new(Arc::new(|_: &UnixStream| {
            ctx(PeerLevel::Operate, &[], None)
        }));
        let err = HumanServer::from_bound(&path, listener, Arc::new(Fake::default()), opts)
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(std::fs::read(&path).unwrap(), b"not ours");
    }

    #[test]
    fn concurrent_binds_leave_the_umask_as_it_was() {
        /// Sets the mask under the lock binds take; the old one is returned.
        fn set(mask: libc::mode_t) -> libc::mode_t {
            let _binds = UMASK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // SAFETY: umask only swaps the process's file-creation mask.
            unsafe { libc::umask(mask) }
        }
        /// Puts the process's mask back however the test ends, a bind that panics included:
        /// the other tests in this process create files under it.
        struct Restore(libc::mode_t);
        impl Drop for Restore {
            fn drop(&mut self) {
                set(self.0);
            }
        }
        // A mask other than the bind's `077`, so a swap left undone shows.
        let _restore = Restore(set(0o022));
        let dir = tempfile::Builder::new()
            .prefix("hs")
            .tempdir_in("/tmp")
            .unwrap();
        std::thread::scope(|scope| {
            for t in 0..8 {
                let dir = dir.path();
                scope.spawn(move || {
                    for i in 0..100 {
                        drop(bind_private(&dir.join(format!("{t}-{i}.sock"))).unwrap());
                    }
                });
            }
        });
        assert_eq!(set(0o022), 0o022);
    }

    #[test]
    fn socket_dir_and_stale_files() {
        let dir = tempfile::Builder::new()
            .prefix("hs")
            .tempdir_in("/tmp")
            .unwrap();
        let loose = dir.path().join("loose");
        std::fs::create_dir(&loose).unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            prepare_socket_dir(&loose).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            std::fs::symlink_metadata(&loose).unwrap().mode() & 0o777,
            0o755,
            "never tightened"
        );
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path(), &link).unwrap();
        assert!(prepare_socket_dir(&link).is_err());
        let ok = dir.path().join("a/b");
        prepare_socket_dir(&ok).unwrap();

        let file = ok.join("orch.sock");
        std::fs::write(&file, b"").unwrap();
        assert_eq!(
            remove_stale_socket(&file).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        std::fs::remove_file(&file).unwrap();
        drop(UnixListener::bind(&file).unwrap()); // leaves a socket nobody answers
        // A child that another test thread forks holds a copy of the listener until it
        // execs, and until then the socket still answers. Wait that out; a socket that
        // keeps answering still fails. Each try leaves one unaccepted connection, so stay
        // well under the listen backlog: macOS refuses connections to a full backlog, and
        // a refusal reads as a stale socket.
        let mut tries = 0;
        loop {
            match remove_stale_socket(&file) {
                Err(e) if e.kind() == io::ErrorKind::AddrInUse && tries < 30 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(100));
                }
                done => break done.unwrap(),
            }
        }
        assert!(!file.exists());
        remove_stale_socket(&file).unwrap();

        let long = PathBuf::from(format!("/tmp/{}", "x".repeat(SUN_PATH_MAX)));
        assert_eq!(
            check_socket_path(&long).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn a_socket_with_a_full_backlog_is_live_and_not_waited_on() {
        let dir = tempfile::Builder::new()
            .prefix("hs")
            .tempdir_in("/tmp")
            .unwrap();
        let path = dir.path().join("orch.sock");
        let listener = UnixListener::bind(&path).unwrap();
        // A manager that accepts nothing. On Linux one connection fills a backlog of 0, and a
        // blocking connect then waits until the backlog drains: for a hung manager, never.
        // macOS reads 0 as its default backlog, so there the probe just connects.
        // SAFETY: listen on our own listening socket only sets its backlog.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let _queued = UnixStream::connect(&path).unwrap();
        let (tx, rx) = mpsc::channel();
        let probed = path.clone();
        std::thread::spawn(move || tx.send(remove_stale_socket(&probed).map_err(|e| e.kind())));
        let got = rx.recv_timeout(Duration::from_secs(5));
        assert_eq!(got, Ok(Err(io::ErrorKind::AddrInUse)));
        assert!(path.exists());
    }

    #[test]
    fn real_peer_check_names_this_process() {
        let (a, _b) = UnixStream::pair().unwrap();
        let ck = HumanCheck {
            my_uid: i64::from(euid()),
            manager_spawned_pgids: std::collections::BTreeSet::new(),
            manager_pid: i64::from(std::process::id()),
            require_foreground: true,
            own_home: None,
        };
        let peer = human_peer_check(ck)(&a);
        assert_eq!(peer.pid, Some(i64::from(std::process::id())));
        assert!(!peer.reasons.is_empty() || peer.level == PeerLevel::Operate);
    }

    #[test]
    fn a_slow_peer_check_is_told_once_a_minute() {
        let (a, _b) = UnixStream::pair().unwrap();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let told = Arc::clone(&lines);
        let check = timed_peer_check(
            HumanCheck::default(),
            BTreeSet::new,
            move || {
                std::thread::sleep(Duration::from_millis(1_050));
                Err(ProcessTableError("no table".into()))
            },
            move |line| told.lock().unwrap().push(line.to_owned()),
        );
        assert_eq!(check(&a).level, PeerLevel::Deny);
        let first = lines.lock().unwrap().clone();
        assert_eq!(first.len(), 1, "{first:?}");
        assert!(first[0].starts_with("human socket: the look at who connected took "));
        // Within the same minute.
        check(&a);
        assert_eq!(*lines.lock().unwrap(), first);
    }

    /// A lookup's mild check must not hide the one that cost an action its answer.
    #[test]
    fn a_much_slower_peer_check_is_told_within_the_same_minute() {
        let (a, _b) = UnixStream::pair().unwrap();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let told = Arc::clone(&lines);
        let waits = Mutex::new(vec![1_050, 2_300, 1_050]);
        let check = timed_peer_check(
            HumanCheck::default(),
            BTreeSet::new,
            move || {
                let ms = waits.lock().unwrap().pop().unwrap();
                std::thread::sleep(Duration::from_millis(ms));
                Err(ProcessTableError("no table".into()))
            },
            move |line| told.lock().unwrap().push(line.to_owned()),
        );
        for _ in 0..3 {
            check(&a);
        }
        let lines = lines.lock().unwrap().clone();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].contains(" took 2."), "{lines:?}");
    }

    /// Nobody looks at who these are, so the line about a slow look says nothing of them.
    #[test]
    fn a_connection_without_a_place_is_told() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let told = Arc::clone(&lines);
        let s = Running::noting(PeerLevel::Operate, 1, move |line| {
            told.lock().unwrap().push(line.to_owned());
        });
        let (mut c, mut r) = s.connect();
        ask(&mut c, &mut r, r#"{"v":1,"id":"h","op":"ux_hello"}"#);
        assert!(lines.lock().unwrap().is_empty());
        assert!(!s.has_slot());
        assert!(!s.has_slot());
        let mut lines = lines.lock().unwrap().clone();
        lines.retain(|line| !line.contains("for its thread"));
        assert_eq!(
            lines,
            ["human socket: a connection was turned away, all 1 places were taken"]
        );
    }

    /// Nothing is known against this peer, and it may do nothing: `denied` would tell the
    /// client not to come back.
    #[test]
    fn a_peer_nobody_looked_at_in_time_is_told_that_the_manager_is_busy() {
        let (a, _b) = UnixStream::pair().unwrap();
        let s = Running::start(PeerLevel::Operate, 4);
        let (server, _dir) = s.stop();
        let late = || run_ps_within(&["/bin/sleep", "30"], Duration::from_millis(50));
        for (error, code) in [
            (late().unwrap_err(), "busy"),
            (ProcessTableError("ps exited 1".into()), "denied"),
        ] {
            let table = move || Err(error.clone());
            let check = timed_peer_check(HumanCheck::default(), BTreeSet::new, table, |_| ());
            let peer = check(&a);
            assert_eq!(peer.level, PeerLevel::Deny);
            assert_eq!(peer.reason(), "process_table_unavailable");
            for line in [
                r#"{"v":1,"id":"h","op":"ux_hello"}"#,
                &act_line("a", "stop"),
                "no request",
            ] {
                let answer: Value =
                    serde_json::from_slice(&server.handle_line(line.as_bytes(), &peer)).unwrap();
                assert_eq!(answer["error"]["code"], code, "{line}");
            }
        }
    }

    #[test]
    fn a_live_peer_check_asks_for_the_spawned_groups_on_each_connection() {
        let (a, _b) = UnixStream::pair().unwrap();
        // SAFETY: getpgrp cannot fail.
        let own = i64::from(unsafe { libc::getpgrp() });
        let spawned = Arc::new(Mutex::new(BTreeSet::new()));
        let asked = Arc::clone(&spawned);
        let check = live_peer_check(
            HumanCheck {
                my_uid: i64::from(euid()),
                // Replaced by what the callback answers.
                manager_spawned_pgids: [own].into(),
                ..HumanCheck::default()
            },
            move || asked.lock().unwrap().clone(),
        );
        let reason = format!("manager_spawned_pgid:pid={},pgid={own}", std::process::id());
        assert!(!check(&a).reasons.contains(&reason));
        spawned.lock().unwrap().insert(own);
        let peer = check(&a);
        assert_eq!(peer.level, PeerLevel::Deny);
        assert!(peer.reasons.contains(&reason), "{:?}", peer.reasons);
        spawned.lock().unwrap().clear();
        assert!(!check(&a).reasons.contains(&reason));
    }
}
