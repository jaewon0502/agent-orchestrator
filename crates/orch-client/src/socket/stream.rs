//! The connection becomes a stream after ux_subscribe. A lease reply can
//! arrive between any two events, even in the same read (DESIGN §27.6).
use super::{
    ClientError, MAX_LINE, PollFlags, TIMEOUT, VERSION, decode, object, offline, protocol, ready,
    write_request,
};
use orch_contract::{Snapshot, UxEvent, UxEventBody};
use serde::Deserialize;
use serde_json::json;
use std::{
    io::{self, BufRead, BufReader},
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};

/// A lease lasts this long after its last renewal, and a silent stream counts as lost.
pub const LEASE_LASTS: Duration = Duration::from_secs(15);
// Bound both the time spent draining a busy stream per poll and the memory
// for events held until the next poll while waiting for a lease reply.
const MAX_EVENTS: usize = 1_000;
const MAX_BATCH: usize = 4 * MAX_LINE;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Subscribed {
    subscribed: bool,
    lease: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Renewed {
    lease: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame {
    v: u8,
    stream: String,
    #[serde(deserialize_with = "object")]
    event: UxEvent,
}

pub(super) struct Subscription {
    reader: BufReader<UnixStream>,
    partial: Vec<u8>,
    partial_since: Option<Instant>,
    last_event: Instant,
    last_lease: Option<Instant>,
    renewal: u64,
    run: String,
    seq: i64,
    pending: Vec<UxEvent>,
    bytes: usize,
}

impl Subscription {
    pub fn start(
        mut stream: UnixStream,
        snapshot: &Snapshot,
        lease: bool,
        deadline: Instant,
    ) -> Result<Self, ClientError> {
        let now = Instant::now();
        write_request(
            &mut stream,
            deadline,
            "subscribe",
            "ux_subscribe",
            json!({"since_seq":snapshot.seq, "lease":lease}),
        )?;
        let mut sub = Self {
            reader: BufReader::new(stream),
            partial: Vec::new(),
            partial_since: None,
            last_event: now,
            last_lease: lease.then_some(now),
            renewal: 0,
            run: snapshot.run_id.clone(),
            seq: snapshot.seq,
            pending: Vec::new(),
            bytes: 0,
        };
        let ack: Subscribed = decode(&sub.wait_line(deadline)?, "subscribe")?;
        if !ack.subscribed || ack.lease != lease {
            return Err(protocol());
        }
        Ok(sub)
    }

    pub fn leased(&self) -> bool {
        self.last_lease.is_some()
    }

    /// Since when the lease lasts, for a subscription that holds one.
    pub fn leased_at(&self) -> Option<Instant> {
        self.last_lease
    }

    /// Makes the last renewal `by` older.
    #[cfg(test)]
    pub fn age_lease(&mut self, by: Duration) {
        self.last_lease = self.last_lease.and_then(|at| at.checked_sub(by));
    }

    fn check_clock(&self, now: Instant) -> Result<(), ClientError> {
        let expired = |then| now.saturating_duration_since(then) >= LEASE_LASTS;
        if expired(self.last_event)
            || self.last_lease.is_some_and(expired)
            || self
                .partial_since
                .is_some_and(|t| now.saturating_duration_since(t) >= TIMEOUT)
        {
            return Err(offline(io::ErrorKind::TimedOut.into()));
        }
        Ok(())
    }

    // The fd is always nonblocking. Keep both incomplete lines and bytes
    // following LF for the next call. A peer never gets an unbounded read.
    fn line(&mut self) -> Result<Option<Vec<u8>>, ClientError> {
        loop {
            let buf = match self.reader.fill_buf() {
                Ok([]) if !self.partial.is_empty() => return Err(protocol()),
                Ok([]) => return Err(offline(io::ErrorKind::UnexpectedEof.into())),
                Ok(b) => b,
                Err(e) if super::retry(&e) => return Ok(None),
                Err(e) => return Err(offline(e)),
            };
            let end = buf.iter().position(|&b| b == b'\n');
            let n = end.map_or(buf.len(), |i| i + 1);
            if self.partial.len() + n > MAX_LINE {
                return Err(protocol());
            }
            self.partial.extend_from_slice(&buf[..n]);
            self.reader.consume(n);
            if end.is_some() {
                self.partial_since = None;
                return Ok(Some(std::mem::take(&mut self.partial)));
            }
            if self.partial.len() == MAX_LINE {
                return Err(protocol());
            }
            self.partial_since.get_or_insert_with(Instant::now);
        }
    }

    fn wait_line(&mut self, deadline: Instant) -> Result<Vec<u8>, ClientError> {
        while Instant::now() < deadline {
            if let Some(line) = self.line()? {
                return Ok(line);
            }
            ready(self.reader.get_ref(), PollFlags::IN, deadline).map_err(offline)?;
        }
        Err(offline(io::ErrorKind::TimedOut.into()))
    }

    fn buffer_event(&mut self, line: &[u8]) -> Result<bool, ClientError> {
        if !line.trim_ascii_start().starts_with(b"{") {
            return Err(protocol());
        }
        let Ok(frame) = serde_json::from_slice::<Frame>(line) else {
            return Ok(false);
        };
        if frame.v != VERSION || frame.stream != "ux" {
            return Err(protocol());
        }
        if self.pending.len() >= MAX_EVENTS || self.bytes >= MAX_BATCH {
            return Err(ClientError::Offline("event backlog exceeded".into()));
        }
        self.last_event = Instant::now();
        self.bytes += line.len();
        self.pending.push(frame.event);
        Ok(true)
    }

    pub fn renew(&mut self, deadline: Instant) -> Result<(), ClientError> {
        let now = Instant::now();
        self.check_clock(now)?;
        if !self.leased() {
            return Err(ClientError::Protocol("no foreground lease".into()));
        }
        self.renewal = self.renewal.checked_add(1).ok_or_else(protocol)?;
        let id = format!("lease-{}", self.renewal);
        write_request(self.reader.get_mut(), deadline, &id, "ux_lease", json!({}))?;
        loop {
            let line = self.wait_line(deadline)?;
            if !self.buffer_event(&line)? {
                let ack: Renewed = decode(&line, &id)?;
                if !ack.lease {
                    return Err(protocol());
                }
                self.last_lease = Some(now);
                return Ok(());
            }
        }
    }

    pub fn events(&mut self, since: i64) -> Result<(Vec<UxEvent>, bool), ClientError> {
        if since != self.seq {
            return Err(protocol());
        }
        while self.pending.len() < MAX_EVENTS && self.bytes < MAX_BATCH {
            let line = match self.line() {
                Ok(Some(line)) => line,
                Ok(None) => break,
                // Deliver complete events before reporting a clean EOF on
                // the next poll. A truncated line is still a protocol error.
                Err(ClientError::Offline(_)) if !self.pending.is_empty() => break,
                Err(e) => return Err(e),
            };
            if !self.buffer_event(&line)? {
                return Err(protocol());
            }
        }
        // Only now: an action or a lookup keeps this thread from reading for seconds, and what
        // came meanwhile is no silence.
        self.check_clock(Instant::now())?;
        let mut batch = std::mem::take(&mut self.pending);
        self.bytes = 0;
        for (index, event) in batch.iter().enumerate() {
            if event.run_id != self.run
                || self.seq.checked_add(1) != Some(event.seq)
                || matches!(event.body, UxEventBody::ResyncRequired { .. })
            {
                // Include the discontinuity itself. The screen's reducer
                // requests a new handshake, discarding the entire old batch.
                batch.truncate(index + 1);
                return Ok((batch, true));
            }
            self.seq = event.seq;
        }
        Ok((batch, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn stream() -> (Subscription, UnixStream) {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        let state =
            serde_json::from_value(super::super::tests::snapshot()["result"].take()).unwrap();
        peer.write_all(b"{\"v\":1,\"id\":\"subscribe\",\"ok\":true,\"result\":{\"subscribed\":true,\"lease\":true}}\n")
            .unwrap();
        let sub = Subscription::start(socket, &state, true, Instant::now() + TIMEOUT).unwrap();
        (sub, peer)
    }

    #[test]
    fn silence_expired_lease_and_stalled_partial_lines_are_bounded_independently() {
        let (mut sub, mut peer) = stream();
        let now = sub.last_event;
        assert!(sub.check_clock(now + TIMEOUT).is_ok());
        sub.last_lease = Some(now + LEASE_LASTS);
        assert!(matches!(
            sub.check_clock(now + LEASE_LASTS),
            Err(ClientError::Offline(_))
        ));
        sub.last_lease = Some(now);
        sub.last_event = now + LEASE_LASTS;
        assert!(matches!(
            sub.check_clock(now + LEASE_LASTS),
            Err(ClientError::Offline(_))
        ));
        peer.write_all(b"{").unwrap();
        assert!(sub.events(3).unwrap().0.is_empty());
        let stalled = sub.partial_since.unwrap() + TIMEOUT;
        assert!(matches!(
            sub.check_clock(stalled),
            Err(ClientError::Offline(_))
        ));
    }

    /// An action keeps this thread from reading for seconds. What came meanwhile is no silence.
    #[test]
    fn what_waits_unread_is_no_silence() {
        let long_ago = Instant::now().checked_sub(LEASE_LASTS + TIMEOUT).unwrap();
        let line = "{\"v\":1,\"stream\":\"ux\",\"event\":{\"at\":1,\"run_id\":\"r\",\"seq\":4,\"body\":{\"kind\":\"heartbeat\"}}}\n";
        let (mut sub, mut peer) = stream();
        sub.last_event = long_ago;
        peer.write_all(line.as_bytes()).unwrap();
        let read = sub.events(3).map(|(events, _)| events.len());
        assert_eq!(read, Ok(1));

        // A line of which only the start was read before.
        let (mut sub, mut peer) = stream();
        peer.write_all(&line.as_bytes()[..9]).unwrap();
        assert!(sub.events(3).unwrap().0.is_empty());
        sub.partial_since = Some(long_ago);
        peer.write_all(&line.as_bytes()[9..]).unwrap();
        let read = sub.events(3).map(|(events, _)| events.len());
        assert_eq!(read, Ok(1));

        // Nothing came: the stream is lost.
        let (mut sub, _peer) = stream();
        sub.last_event = long_ago;
        assert!(matches!(sub.events(3), Err(ClientError::Offline(_))));
        // What came does not bring back a lease that ran out.
        let (mut sub, mut peer) = stream();
        sub.last_lease = Some(long_ago);
        peer.write_all(line.as_bytes()).unwrap();
        assert!(matches!(sub.events(3), Err(ClientError::Offline(_))));
    }

    #[test]
    fn renew_cannot_wait_past_the_deadline_and_event_buffer_is_bounded() {
        let (mut sub, _peer) = stream();
        assert!(matches!(
            sub.renew(Instant::now()),
            Err(ClientError::Offline(_))
        ));
        let line = br#"{"v":1,"stream":"ux","event":{"at":1,"run_id":"r","seq":4,"body":{"kind":"heartbeat"}}}"#;
        for _ in 0..MAX_EVENTS {
            assert!(sub.buffer_event(line).unwrap());
        }
        assert!(matches!(
            sub.buffer_event(line),
            Err(ClientError::Offline(_))
        ));
    }
}
