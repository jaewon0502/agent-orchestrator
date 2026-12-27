//! Human socket transport (DESIGN §27.12). The one-shot read-only paths do not
//! subscribe, hold a lease or act, including when the peer grants those rights.
mod json;
mod live;
mod stream;
pub use live::SocketClient;
pub use stream::LEASE_LASTS;

use crate::ClientError;
use orch_contract::{CONTRACT_VERSION, DisplayText, MessageRef, Snapshot};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
    net::{self, AddressFamily, SocketAddrUnix, SocketType},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::{Duration, Instant},
};

const MAX_LINE: usize = 256 * 1024; // Server limit, including LF.
const TIMEOUT: Duration = Duration::from_secs(2);
const VERSION: u8 = 1;

/// How long an action waits at most to connect and to be greeted. The engine looks at every
/// process before it reads the hello (DESIGN §2.1), which takes seconds on a busy machine. It
/// gives `ps` less than this, so that one out of time is still told so. Lookups, snapshots and
/// lease renewals keep [`TIMEOUT`]: they can simply be asked again.
pub const ACTION_GREETING: Duration = Duration::from_secs(4);
/// What an action has left to write its request in when the greeting took all of its time.
const ACTION_WRITE: Duration = Duration::from_millis(500);
/// How long an action waits for its answer once it is written: the four seconds the manager
/// may take to start on it, and one more.
const ACTION_REPLY: Duration = Duration::from_secs(5);
/// The longest one action can take.
pub const ACTION_LIMIT: Duration =
    Duration::from_millis(millis(ACTION_GREETING) + millis(ACTION_WRITE) + millis(ACTION_REPLY));
/// How often a screen renews its lease (DESIGN §27.6). It does not while an action runs.
pub const RENEW_EVERY: Duration = Duration::from_secs(5);
/// What an action leaves of the lease, for the renewal that follows it.
const LEASE_SPARE: Duration = Duration::from_secs(1);

// Of the lease: a renewal that was just not due, a lookup that the screen made for its action,
// the least an action waits to write its request, its answer, and the spare.
const _: () = assert!(
    millis(RENEW_EVERY) + 2 * millis(TIMEOUT) + millis(ACTION_REPLY) + millis(LEASE_SPARE)
        <= millis(LEASE_LASTS)
);
// Without such a lookup an action has its whole time to be greeted.
const _: () = assert!(
    millis(RENEW_EVERY) + millis(ACTION_GREETING) + millis(ACTION_REPLY) + millis(LEASE_SPARE)
        <= millis(LEASE_LASTS)
);

const fn millis(d: Duration) -> u64 {
    d.as_secs() * 1000 + d.subsec_millis() as u64
}

/// Until when an action that starts at `now` may wait for its greeting, and until when it may
/// write its request. `lease` is when the caller's lease was renewed, if it holds one: an
/// action that then waits `reply` for its answer ends before that lease does. It always has
/// [`TIMEOUT`], since a person who acts matters more than a lease already that old.
fn action_deadlines(now: Instant, lease: Option<Instant>, reply: Duration) -> (Instant, Instant) {
    let mut written = now + ACTION_GREETING + ACTION_WRITE;
    if let Some(renewed) = lease {
        let last = renewed + (LEASE_LASTS - LEASE_SPARE - reply);
        written = written.min(last.max(now + TIMEOUT));
    }
    (written.min(now + ACTION_GREETING), written)
}

/// Read the human socket's current snapshot without acquiring a lease.
///
/// This blocks for at most one two-second I/O budget across connect, hello
/// and query. Run on the engine task, not the terminal thread. A different
/// contract major may still supply a decodable, strictly read-only view.
///
/// # Errors
/// Transport failures (including timeouts) are offline. Unrecognized replies,
/// invalid versions and malformed snapshots are protocol errors. Peer-supplied
/// strings never become error messages.
pub fn read_snapshot(path: &Path) -> Result<Snapshot, ClientError> {
    let deadline = Instant::now() + TIMEOUT;
    let (mut stream, hello) = handshake(path, deadline)?;
    snapshot(&mut stream, &hello, deadline)
}

fn handshake(path: &Path, deadline: Instant) -> Result<(UnixStream, Hello), ClientError> {
    let mut stream = connect(path, deadline).map_err(offline)?;
    let hello = greet(&mut stream, deadline)?;
    Ok((stream, hello))
}

fn greet(stream: &mut UnixStream, deadline: Instant) -> Result<Hello, ClientError> {
    let hello: Hello = request(
        stream,
        deadline,
        "hello",
        "ux_hello",
        json!({"contract_version": CONTRACT_VERSION}),
    )?;
    if hello.protocol != VERSION
        || crate::major(&hello.contract_version).is_none()
        || hello.contract_match != (hello.contract_version == CONTRACT_VERSION)
    {
        return Err(protocol());
    }
    Ok(hello)
}

// A stale socket from an exited manager is equivalent to an absent one.
// After connecting, even a timeout or bad handshake must not authorize a
// local read behind a running manager's back.
pub(crate) fn status_snapshot(path: &Path) -> Result<Option<Snapshot>, ClientError> {
    let deadline = Instant::now() + TIMEOUT;
    let mut stream = match connect(path, deadline) {
        Ok(stream) => stream,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(offline(e)),
    };
    let hello = greet(&mut stream, deadline)?;
    snapshot(&mut stream, &hello, deadline).map(Some)
}

pub(crate) fn act(
    path: &Path,
    request: &orch_contract::ActionRequest,
) -> Result<orch_contract::ActionResponse, ClientError> {
    let (greeted, written) = action_deadlines(Instant::now(), None, live::reply_timeout(request));
    let (mut stream, hello) = handshake(path, greeted)?;
    live::act(&mut stream, written, &hello, request)
}

fn snapshot(
    stream: &mut UnixStream,
    hello: &Hello,
    deadline: Instant,
) -> Result<Snapshot, ClientError> {
    let snapshot: Snapshot = request(
        stream,
        deadline,
        "snapshot",
        "ux_query",
        json!({"name": "snapshot"}),
    )?;
    if snapshot.contract_version != hello.contract_version
        || snapshot.run_id.trim().is_empty()
        || snapshot.engine.run_id != snapshot.run_id
        || snapshot.seq < 0
    {
        return Err(protocol());
    }
    Ok(snapshot)
}

/// P0 has no UX handshake. This is an explicit, separate read-only protocol,
/// never a retry after the resident endpoint has refused a request.
pub(crate) fn read_p0_status<T: DeserializeOwned>(path: &Path) -> Result<T, ClientError> {
    let deadline = Instant::now() + TIMEOUT;
    let mut stream = connect(path, deadline).map_err(offline)?;
    request(&mut stream, deadline, "status", "status", json!({}))
}

fn protocol() -> ClientError {
    ClientError::Protocol("invalid human socket response".into())
}

fn lease_conflict() -> ClientError {
    ClientError::Offline("lease unavailable".into())
}

fn offline(error: io::Error) -> ClientError {
    ClientError::Offline(error.kind().to_string())
}

// The standard UnixStream::connect can wait indefinitely on a full accept
// queue. Enable nonblocking mode *before* connecting, and use the same
// monotonic deadline for every I/O operation, including short reads.
fn connect(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
    let addr = SocketAddrUnix::new(path)?;
    let fd = net::socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
    rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(true)?;
    match net::connect(&stream, &addr) {
        Ok(()) => {}
        Err(Errno::INPROGRESS) => {
            ready(&stream, PollFlags::OUT, deadline)?;
            if let Some(err) = stream.take_error()? {
                return Err(err);
            }
        }
        Err(e) => return Err(e.into()),
    }
    Ok(stream)
}

pub(crate) fn ready(
    stream: &impl std::os::fd::AsFd,
    flags: PollFlags,
    deadline: Instant,
) -> io::Result<()> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let timeout = Timespec::try_from(left).map_err(|_| io::ErrorKind::InvalidInput)?;
        match poll(&mut [PollFd::new(stream, flags)], Some(&timeout)) {
            Ok(0) | Err(Errno::INTR) => continue,
            Ok(_) => return Ok(()),
            Err(err) => return Err(err.into()),
        }
    }
}

fn retry(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
    )
}

fn request<T: DeserializeOwned>(
    stream: &mut UnixStream,
    deadline: Instant,
    id: &str,
    op: &str,
    args: Value,
) -> Result<T, ClientError> {
    write_request(stream, deadline, id, op, args)?;
    decode(&read_reply(stream, deadline)?, id)
}

fn write_request(
    stream: &mut UnixStream,
    deadline: Instant,
    id: &str,
    op: &str,
    args: Value,
) -> Result<(), ClientError> {
    let outgoing = format!("{}\n", json!({"v": VERSION, "id":id, "op":op, "args":args}));
    if outgoing.len() > MAX_LINE {
        return Err(ClientError::Protocol(
            "human socket request too large".into(),
        ));
    }
    let mut remaining = outgoing.as_bytes();
    while !remaining.is_empty() {
        ready(stream, PollFlags::OUT, deadline).map_err(offline)?;
        match stream.write(remaining) {
            Ok(0) => return Err(offline(io::ErrorKind::WriteZero.into())),
            Ok(n) => remaining = &remaining[n..],
            Err(e) if retry(&e) => continue,
            Err(e) => {
                // An early refusal may be waiting even after a write failure.
                // Never allow the offline stop path after a denial.
                if op == "ux_hello"
                    && matches!(
                        e.kind(),
                        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                    )
                    && let Ok(bytes) = read_reply(stream, deadline)
                    && let Err(err) = decode::<Hello>(&bytes, "-")
                    && (err.is_busy() || err == ClientError::AccessDenied)
                {
                    return Err(err);
                }
                return Err(offline(e));
            }
        }
    }

    Ok(())
}

fn read_reply(stream: &mut UnixStream, deadline: Instant) -> Result<Vec<u8>, ClientError> {
    let mut reply = Vec::new();
    let mut buf = [0; 8192];
    while reply.len() < MAX_LINE {
        ready(stream, PollFlags::IN, deadline).map_err(offline)?;
        let n = match stream.read(&mut buf) {
            Ok(0) if reply.is_empty() => return Err(offline(io::ErrorKind::UnexpectedEof.into())),
            Ok(0) => return Err(protocol()),
            Ok(n) => n,
            Err(e) if retry(&e) => continue,
            Err(e) => return Err(offline(e)),
        };
        if reply.len() + n > MAX_LINE {
            return Err(protocol());
        }
        reply.extend_from_slice(&buf[..n]);
        if let Some(end) = buf[..n].iter().position(|&b| b == b'\n') {
            // No unsolicited lines can be valid on an unsubscribed socket.
            if end + 1 != n {
                return Err(protocol());
            }
            return Ok(reply);
        }
    }
    Err(protocol())
}

/// Permissions granted to this terminal by the human socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SocketAccess {
    /// Only the snapshot is available.
    ReadOnly,
    /// Snapshot, stream and emergency stop only.
    StopOnly,
    /// Normal screen access, subject to contract compatibility.
    Operate,
}

impl<'de> Deserialize<'de> for SocketAccess {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // The hello level is a string. A tagged object must never grant access.
        match String::deserialize(d)?.as_str() {
            "readonly" => Ok(Self::ReadOnly),
            "stop_only" => Ok(Self::StopOnly),
            "operate" => Ok(Self::Operate),
            _ => Err(serde::de::Error::custom("invalid human socket level")),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hello {
    protocol: u8,
    contract_version: String,
    contract_match: bool,
    level: SocketAccess,
    #[serde(rename = "reason")]
    _reason: String,
    #[serde(rename = "agent")]
    _agent: Option<DisplayText>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Refusal {
    code: String,
    #[serde(rename = "message")]
    _message: MessageRef,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, bound(deserialize = "T: Deserialize<'de>"))]
struct Reply<T> {
    v: u8,
    id: String,
    ok: bool,
    #[serde(default, deserialize_with = "present")]
    result: Option<T>,
    #[serde(default, deserialize_with = "present")]
    error: Option<Object<Refusal>>,
}

// A present null must fail deserialization, not become an absent field.
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(transparent, bound(deserialize = "T: Deserialize<'de>"))]
struct Object<T>(#[serde(deserialize_with = "object")] T);

// Require an object when the field is present: null or a positional struct
// (a sequence of field values) is not a valid payload.
fn object<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<T, D::Error> {
    struct Object<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Object<T> {
        type Value = T;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an object")
        }
        fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
            T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
        }
    }
    d.deserialize_map(Object(std::marker::PhantomData))
}

fn decode<T: DeserializeOwned>(bytes: &[u8], expected_id: &str) -> Result<T, ClientError> {
    envelope::<Object<T>>(bytes, expected_id).map(|result| result.0)
}

fn envelope<T: DeserializeOwned>(bytes: &[u8], expected_id: &str) -> Result<T, ClientError> {
    // Decode directly into the contract. Going through serde_json::Value
    // first would silently discard duplicate fields and duplicate map keys.
    if !bytes.trim_ascii_start().starts_with(b"{") {
        return Err(protocol());
    }
    let reply: Reply<T> = serde_json::from_slice(bytes).map_err(|_| protocol())?;
    // The server may reject a busy or denied connection before reading its ID.
    if reply.v != VERSION || (reply.id != expected_id && (reply.ok || reply.id != "-")) {
        return Err(protocol());
    }
    match (reply.ok, reply.result, reply.error) {
        (true, Some(data), None) => Ok(data),
        (false, None, Some(Object(err))) => Err(match err.code.as_str() {
            "busy" => ClientError::Offline(ClientError::BUSY_REASON.into()),
            "too_large" => ClientError::ResponseTooLarge,
            "internal" => ClientError::ServerInternal,
            "conflict" if expected_id == "subscribe" || expected_id.starts_with("lease-") => {
                lease_conflict()
            }
            "not_found" if orch_contract::QUERIES.contains(&expected_id) => {
                ClientError::UnknownQuery(expected_id.into())
            }
            "denied" => ClientError::AccessDenied,
            _ => protocol(),
        }),
        _ => Err(protocol()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        os::unix::net::UnixListener,
        sync::atomic::{AtomicUsize, Ordering},
        thread,
    };

    pub(crate) fn hello() -> Value {
        json!({"v":1,"id":"hello","ok":true,"result":{
            "protocol":1,"contract_version":CONTRACT_VERSION,"contract_match":true,
            "level":"readonly","reason":"test"
        }})
    }

    pub(crate) fn snapshot() -> Value {
        json!({"v":1,"id":"snapshot","ok":true,"result":{
            "contract_version":CONTRACT_VERSION,"run_id":"r","seq":3,"at":42.0,
            "modes":{"run_mode":"foreground","judge_diversity":"cross_vendor",
                "approval_default":"review_important","locale":"ko",
                "onboarding_tier":1,"human_reserve_pct":20},
            "engine":{"state":"running","run_id":"r","started_at":1.0,
                "heartbeat_age_s":0.0,"lease":"held","stops":[],"paused_reason":null},
            "orchestration":{"engine_version":"0.1.0","run_mode":"foreground",
                "commander":{"state":"not_yet","generation":null,"route":null,
                    "model":null,"context_pct":null,"last_turn_at":null,"actions_pending":0},
                "roles":[],"workers_by_model":[],"verify_share":{"target":0.7,"actual":0.64}},
            "counters":{"merged_today":0,"running":0,"judging":0,"merge_queue":0,
                "held":0,"waiting_human":0},
            "limits":[],"places":[],"goals":[],"cards":[],"todo":{"decide_now":[],"fyi":[]},
            "phase0":[],"recovery":null,"banners":[],"unread_briefings":0
        }})
    }

    // Close `peer` and wait until `stream` sees the hang-up. A test spawning a
    // child at that moment hands it a copy of every descriptor until exec, so
    // the socket can outlive the drop; meanwhile a write still succeeds and the
    // client reads the queued reply as if the request had been answered.
    fn hang_up(peer: UnixStream, stream: &UnixStream) {
        drop(peer);
        let deadline = Instant::now() + TIMEOUT;
        let now = Timespec::try_from(Duration::ZERO).unwrap();
        loop {
            let mut fds = [PollFd::new(stream, PollFlags::IN)];
            match poll(&mut fds, Some(&now)) {
                Ok(_) | Err(Errno::INTR) => {}
                Err(err) => panic!("poll: {err}"),
            }
            if fds[0].revents().contains(PollFlags::HUP) {
                return;
            }
            assert!(Instant::now() < deadline, "the peer never hung up");
            thread::sleep(Duration::from_millis(1));
        }
    }

    // A real listener exercises the connect path. Assert the complete request
    // allowlist and the absence of a trailing subscription/action, too.
    fn serve(answers: &[String]) -> Result<Snapshot, ClientError> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "orch-sock-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let listener = UnixListener::bind(&path).unwrap();
        let result = thread::scope(|scope| {
            let client = scope.spawn(|| read_snapshot(&path));
            ready(&listener, PollFlags::IN, Instant::now() + TIMEOUT).unwrap();
            let (peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(TIMEOUT)).unwrap();
            peer.set_write_timeout(Some(TIMEOUT)).unwrap();
            let mut r = BufReader::new(peer);
            let requests = [
                json!({"v":1,"id":"hello","op":"ux_hello","args":{"contract_version":CONTRACT_VERSION}}),
                json!({"v":1,"id":"snapshot","op":"ux_query","args":{"name":"snapshot"}}),
            ];
            for (index, answer) in answers.iter().enumerate() {
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&line).unwrap(),
                    requests[index]
                );
                for part in answer.as_bytes().chunks(512) {
                    r.get_mut().write_all(part).unwrap();
                }
            }
            // The client may already have closed on a complete or malformed reply.
            if matches!(answers.last(), Some(last) if !last.ends_with('\n') && last.len() < MAX_LINE)
            {
                r.get_mut().shutdown(std::net::Shutdown::Write).unwrap();
            }
            assert_eq!(r.read_line(&mut String::new()).unwrap(), 0);
            client.join().unwrap()
        });
        std::fs::remove_file(&path).unwrap();
        result
    }

    #[test]
    fn reads_only_hello_and_snapshot_and_enforces_the_inclusive_limit() {
        let mut line = snapshot().to_string();
        line.push_str(&" ".repeat(MAX_LINE - line.len() - 1));
        let snapshot = serve(&[format!("{}\n", hello()), format!("{line}\n")]).unwrap();
        assert_eq!(snapshot.seq, 3);
        assert!(matches!(
            serve(&[format!("{}\n", hello()), format!("{line} ")]),
            Err(ClientError::Protocol(_))
        ));
    }

    #[test]
    fn a_compatible_shape_with_a_different_major_stays_read_only() {
        let mut greetings = hello();
        greetings["result"]["contract_version"] = json!("991.0");
        greetings["result"]["contract_match"] = json!(false);
        let mut data = snapshot();
        data["result"]["contract_version"] = json!("991.0");
        let reply = serve(&[format!("{greetings}\n"), format!("{data}\n")]).unwrap();
        assert_eq!(reply.contract_version, "991.0");
    }

    #[test]
    fn rejects_truncation_and_mismatched_versions_and_runs() {
        let mut invalid_hello = hello();
        invalid_hello["result"]["protocol"] = json!(2);
        assert!(matches!(
            serve(&[format!("{invalid_hello}\n")]),
            Err(ClientError::Protocol(_))
        ));
        assert!(matches!(
            serve(&[hello().to_string()]),
            Err(ClientError::Protocol(_))
        ));
        for (field, value) in [
            ("run_id", json!("other")),
            ("seq", json!(-1)),
            ("contract_version", json!("999.0")),
        ] {
            let mut bad = snapshot();
            bad["result"][field] = value;
            assert!(matches!(
                serve(&[format!("{}\n", hello()), format!("{bad}\n")]),
                Err(ClientError::Protocol(_))
            ));
        }
    }

    #[test]
    fn rejects_malformed_duplicate_and_crossed_replies() {
        let good = hello().to_string();
        for bad in [
            good.replace("\"hello\"", "\"other\""),
            good.replace("\"v\":1", "\"v\":1.0"),
            good.replace("\"v\":1", "\"v\":1,\"v\":1"),
            good.replace("\"protocol\":1", "\"protocol\":2,\"protocol\":1"),
            good.replace("\"v\":1", "\"v\":1,\"error\":null"),
            good.replace("\"ok\":true", "\"ok\":false"),
            good.replace("\"ok\":true", "\"ok\":true,\"extra\":0"),
            good + "{}",
        ] {
            assert!(matches!(
                decode::<Hello>(bad.as_bytes(), "hello"),
                Err(ClientError::Protocol(_))
            ));
        }
        let duplicate = snapshot()
            .to_string()
            .replace("\"seq\":3", "\"seq\":2,\"seq\":3");
        assert!(matches!(
            decode::<Snapshot>(duplicate.as_bytes(), "snapshot"),
            Err(ClientError::Protocol(_))
        ));
    }

    #[test]
    fn a_snapshot_never_subscribes_even_with_operate_access() {
        let mut reply = hello();
        for level in ["readonly", "operate", "stop_only"] {
            reply["result"]["level"] = json!(level);
            serve(&[format!("{reply}\n"), format!("{}\n", snapshot())]).unwrap();
        }
        for level in [
            json!("invalid"),
            json!({"operate": null}),
            json!({"stop_only": null}),
            json!({"readonly": null}),
        ] {
            reply["result"]["level"] = level;
            assert_eq!(serve(&[format!("{reply}\n")]).unwrap_err(), protocol());
        }
    }

    #[test]
    fn busy_is_offline_and_untrusted_error_text_is_not_displayed() {
        let busy = br#"{"v":1,"id":"-","ok":false,"error":{"code":"busy","message":{"key":"error.busy","args":{"path":"sensitive"}}}}"#;
        let Err(err @ ClientError::Offline(_)) = decode::<Hello>(busy, "hello") else {
            panic!("busy response misclassified")
        };
        assert!(!err.to_string().contains("sensitive"));
    }

    #[test]
    fn a_peer_can_refuse_before_hello_but_cannot_fake_a_success() {
        let busy = json!({"v":1,"id":"-","ok":false,"error":{
            "code":"busy","message":{"key":"error.busy","args":{}}
        }});
        let mut crossed = busy.clone();
        crossed["id"] = json!("other");
        for (line, is_busy) in [(busy, true), (crossed, false), (hello(), false)] {
            let (mut stream, mut peer) = UnixStream::pair().unwrap();
            stream.set_nonblocking(true).unwrap();
            writeln!(peer, "{line}").unwrap();
            hang_up(peer, &stream);
            let Err(err) = request::<Hello>(
                &mut stream,
                Instant::now() + TIMEOUT,
                "hello",
                "ux_hello",
                json!({}),
            ) else {
                panic!("a closed socket cannot acknowledge an unsent hello")
            };
            assert_eq!(err.is_busy(), is_busy);
            assert!(matches!(err, ClientError::Offline(_)));
        }
    }

    #[test]
    fn denied_hello_drops_the_server_reason_even_before_a_write_completes() {
        let denied = json!({"v":1,"id":"-","ok":false,"error":{
            "code":"denied","message":{"key":"error.denied","args":{"reason":"private"}}
        }});
        assert_eq!(
            serve(&[format!("{denied}\n")]).unwrap_err(),
            ClientError::AccessDenied
        );
        let (mut stream, mut peer) = UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        writeln!(peer, "{denied}").unwrap();
        hang_up(peer, &stream);
        let err = request::<Hello>(
            &mut stream,
            Instant::now() + TIMEOUT,
            "hello",
            "ux_hello",
            json!({}),
        )
        .err()
        .expect("a pre-request denial");
        assert_eq!(err, ClientError::AccessDenied);
    }

    #[test]
    fn snapshot_refusals_are_distinct_from_malformed_replies() {
        for (code, expected) in [
            ("too_large", ClientError::ResponseTooLarge),
            ("internal", ClientError::ServerInternal),
            ("denied", ClientError::AccessDenied),
            ("conflict", protocol()),
            ("unrecognized", protocol()),
        ] {
            let line = json!({"v":1,"id":"snapshot","ok":false,"error":{
                "code":code,"message":{"key":format!("error.{code}"),"args":{"info":"private"}}
            }});
            let reply = serve(&[format!("{}\n", hello()), format!("{line}\n")]);
            assert_eq!(reply.unwrap_err(), expected);
        }
    }

    #[test]
    fn an_early_denial_is_final_even_when_hello_cannot_be_written() {
        let denied = json!({"v":1,"id":"-","ok":false,"error":{
            "code":"denied","message":{"key":"error.denied","args":{"reason":"sensitive"}}
        }});
        let (mut stream, mut peer) = UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        writeln!(peer, "{denied}").unwrap();
        hang_up(peer, &stream);
        let Err(ClientError::AccessDenied) = greet(&mut stream, Instant::now() + TIMEOUT) else {
            panic!("a wire denial must not authorize the offline stop path")
        };
    }

    #[test]
    fn a_snapshot_conflict_is_not_a_lease_conflict() {
        let bytes = br#"{"v":1,"id":"snapshot","ok":false,"error":{"code":"conflict","message":{"key":"error.conflict"}}}"#;
        assert_eq!(
            decode::<Snapshot>(bytes, "snapshot").unwrap_err(),
            protocol()
        );
    }

    #[test]
    fn stalled_read_is_bounded() {
        let (mut stream, _peer) = UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        let reply = request::<Hello>(
            &mut stream,
            Instant::now() + Duration::from_millis(10),
            "hello",
            "ux_hello",
            json!({}),
        );
        assert!(matches!(reply, Err(ClientError::Offline(_))));
    }
}
