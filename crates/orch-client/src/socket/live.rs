//! Screen-side sessions. Only a subscription keeps a socket open between
//! polls. A quiet screen can outlive the server's 10-second RPC idle timeout.
use super::{
    ACTION_REPLY, ClientError, Hello, SocketAccess, TIMEOUT, action_deadlines, decode, envelope,
    handshake, json::QueryResult, protocol, read_reply, snapshot, stream::Subscription,
    write_request,
};
use crate::{EngineClient, same_major};
use orch_contract::{
    ActionKind, ActionRequest, ActionResponse, CONTRACT_VERSION, QUERIES, RunMode, Snapshot,
    UxEvent,
};
use serde_json::Value;
use std::{
    os::unix::net::UnixStream,
    path::PathBuf,
    time::{Duration, Instant},
};

// The server checks a closed subscription between source polls (200 ms), and a busy
// machine can delay that further. Retry well after a few polls, inside TIMEOUT (2 s).
const HANDOFF: Duration = Duration::from_secs(1);

fn full_stop(action: &ActionRequest) -> bool {
    matches!(
        &action.params,
        orch_contract::ActionParams::Stop {
            scope,
            target: None,
        } if scope == "all" && action.target.is_none()
    )
}

// Give the manager's two- and four-second waits one second of headroom
// (backend.py STOP_TIMEOUT_S / CALL_TIMEOUT_S). Only a full stop has the
// shorter wait and a file fallback. A scoped stop uses the normal inbox.
pub(super) fn reply_timeout(action: &ActionRequest) -> Duration {
    if full_stop(action) {
        Duration::from_secs(3)
    } else {
        ACTION_REPLY
    }
}

/// Unix transport for one screen. Call [`EngineClient::hello`] followed by
/// [`EngineClient::snapshot`] to connect or reconnect, and pass the current
/// sequence to [`EngineClient::events`] on each poll. A gap or resync event
/// goes to the reducer and ends the old subscription. Never replay an action
/// after an ambiguous transport failure.
pub struct SocketClient {
    path: PathBuf,
    foreground: bool,
    hello: Option<Hello>,
    opening: Option<UnixStream>,
    subscription: Option<Subscription>,
    released: Option<Instant>,
}

impl SocketClient {
    /// Construct a client that subscribes without taking a foreground lease.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            foreground: false,
            hello: None,
            opening: None,
            subscription: None,
            released: None,
        }
    }

    /// Request the foreground lease on compatible, operating terminals only.
    /// After connecting, use [`Self::has_lease`] to decide whether to schedule
    /// [`Self::renew_lease`] every [`RENEW_EVERY`](super::RENEW_EVERY) on the screen's engine
    /// task.
    #[must_use]
    pub fn foreground(path: impl Into<PathBuf>) -> Self {
        Self {
            foreground: true,
            ..Self::new(path)
        }
    }

    /// Peer permissions on the current connection, before version checks.
    #[must_use]
    pub fn access(&self) -> Option<SocketAccess> {
        self.hello.as_ref().map(|h| h.level)
    }

    /// Read-only terminals and incompatible contract majors have no stream.
    #[must_use]
    pub fn subscribed(&self) -> bool {
        self.subscription.is_some()
    }

    /// Whether the subscription acknowledged a lease for this client.
    #[must_use]
    pub fn has_lease(&self) -> bool {
        self.subscription.as_ref().is_some_and(Subscription::leased)
    }

    /// Renew on the subscription itself, preserving intervening events.
    ///
    /// # Errors
    /// A missing lease, failed acknowledgement or timed-out stream requires a
    /// new handshake. No connection or lease is acquired by this method.
    pub fn renew_lease(&mut self) -> Result<(), ClientError> {
        let sub = self.subscription.as_mut().ok_or_else(disconnected)?;
        let result = sub.renew(Instant::now() + TIMEOUT);
        if result.is_err() {
            self.disconnect();
        }
        result
    }

    fn disconnect(&mut self) {
        if self.has_lease() {
            self.released = Some(Instant::now());
        }
        self.subscription = None;
        self.opening = None;
        self.hello = None;
    }

    // Recheck permissions and compatibility on each independent request.
    // Do not repurpose a streaming socket or retry a sent request.
    fn rpc(&self, deadline: Instant) -> Result<UnixStream, ClientError> {
        let current = self.hello.as_ref().ok_or_else(disconnected)?;
        let (stream, hello) = handshake(&self.path, deadline)?;
        if current.level != hello.level || current.contract_version != hello.contract_version {
            return Err(protocol());
        }
        Ok(stream)
    }

    /// As [`EngineClient::act`]. The outer error means that nothing was sent.
    pub(crate) fn try_act(
        &self,
        action: &ActionRequest,
    ) -> Result<Result<ActionResponse, ClientError>, ClientError> {
        let hello = self.hello.as_ref().ok_or_else(disconnected)?;
        // Another major opens the screens read-only (§27.1).
        if !compatible(hello) {
            return Err(ClientError::Protocol("action unavailable".into()));
        }
        authorize(hello, action)?;
        let lease = self.subscription.as_ref().and_then(Subscription::leased_at);
        let (greeted, written) = action_deadlines(Instant::now(), lease, reply_timeout(action));
        let mut stream = self.rpc(greeted)?;
        Ok(act(&mut stream, written, hello, action))
    }

    fn start(&mut self, wait: impl Fn(Duration)) -> Result<Snapshot, ClientError> {
        if self.opening.is_none() {
            self.hello()?;
        }
        let deadline = Instant::now() + TIMEOUT;
        let hello = self.hello.as_ref().ok_or_else(disconnected)?;
        let mut stream = self.opening.take().ok_or_else(disconnected)?;
        let mut retry_at = self.released.take().map(|at| at + HANDOFF);
        loop {
            let state = snapshot(&mut stream, hello, deadline)?;
            if hello.level == SocketAccess::ReadOnly || !compatible(hello) {
                return Ok(state);
            }
            let lease = self.foreground
                && hello.level == SocketAccess::Operate
                && state.modes.run_mode == RunMode::Foreground;
            match Subscription::start(stream, &state, lease, deadline) {
                Ok(sub) => {
                    self.subscription = Some(sub);
                    return Ok(state);
                }
                Err(error) => {
                    // A resync can beat the previous writer's teardown. Allow
                    // one fresh handshake and snapshot only for this race,
                    // within the original deadline. Never retry an action.
                    let now = Instant::now();
                    let Some(at) = retry_at.take().filter(|&at| {
                        lease && error == super::lease_conflict() && now < at && at < deadline
                    }) else {
                        return Err(error);
                    };
                    wait(at - now);
                    stream = self.rpc(deadline)?;
                }
            }
        }
    }
}

fn disconnected() -> ClientError {
    ClientError::Offline("no active engine session".into())
}

fn compatible(hello: &Hello) -> bool {
    same_major(&hello.contract_version, CONTRACT_VERSION)
}

fn authorize(hello: &Hello, action: &ActionRequest) -> Result<(), ClientError> {
    if hello.level == SocketAccess::ReadOnly
        || (hello.level == SocketAccess::StopOnly && action.action != ActionKind::Stop)
        || action.action != action.params.action()
        || action.request_id.trim().is_empty()
    {
        return Err(ClientError::Protocol("action unavailable".into()));
    }
    Ok(())
}

pub(super) fn act(
    stream: &mut UnixStream,
    deadline: Instant,
    hello: &Hello,
    action: &ActionRequest,
) -> Result<ActionResponse, ClientError> {
    authorize(hello, action)?;
    if !compatible(hello) {
        // Nothing but a full stop is sent to another contract major: a manager that was left
        // running must always be stoppable (§11.2).
        if !full_stop(action) {
            return Err(ClientError::Incompatible);
        }
        return send(stream, deadline, action).map_err(|e| match e {
            ClientError::Protocol(_) => ClientError::Incompatible,
            e => e,
        });
    }
    send(stream, deadline, action)
}

fn send(
    stream: &mut UnixStream,
    deadline: Instant,
    action: &ActionRequest,
) -> Result<ActionResponse, ClientError> {
    let args = serde_json::to_value(action).map_err(|_| protocol())?;
    write_request(stream, deadline, "act", "ux_act", args)?;
    let reply = read_reply(stream, Instant::now() + reply_timeout(action))?;
    let response: ActionResponse = decode(&reply, "act")?;
    if response.request_id != action.request_id {
        return Err(protocol());
    }
    Ok(response)
}

impl EngineClient for SocketClient {
    fn hello(&mut self) -> Result<String, ClientError> {
        self.disconnect();
        let (stream, hello) = handshake(&self.path, Instant::now() + TIMEOUT)?;
        let version = hello.contract_version.clone();
        self.hello = Some(hello);
        self.opening = Some(stream);
        Ok(version)
    }

    fn snapshot(&mut self) -> Result<Snapshot, ClientError> {
        let result = self.start(std::thread::sleep);
        if result.is_err() {
            self.disconnect();
        }
        result
    }

    fn events(&mut self, since_seq: i64) -> Result<Vec<UxEvent>, ClientError> {
        let Some(sub) = self.subscription.as_mut() else {
            return if self.hello.is_some() && self.opening.is_none() {
                Ok(Vec::new()) // Connected without a subscription.
            } else {
                Err(disconnected())
            };
        };
        let result = sub.events(since_seq);
        if !matches!(result, Ok((_, false))) {
            self.disconnect();
        }
        result.map(|(events, _)| events)
    }

    fn act(&mut self, action: &ActionRequest) -> Result<ActionResponse, ClientError> {
        self.try_act(action)?
    }

    fn query(&mut self, name: &str, args: &Value) -> Result<Value, ClientError> {
        if !QUERIES.contains(&name) {
            return Err(ClientError::UnknownQuery(name.into()));
        }
        let hello = self.hello.as_ref().ok_or_else(disconnected)?;
        let mut args = args.as_object().ok_or_else(protocol)?.clone();
        if args.contains_key("name") || (name == "snapshot" && !args.is_empty()) {
            return Err(protocol());
        }
        let deadline = Instant::now() + TIMEOUT;
        if name == "snapshot" {
            let state = snapshot(&mut self.rpc(deadline)?, hello, deadline)?;
            return serde_json::to_value(state).map_err(|_| protocol());
        }
        // A foreign major still permits read-only queries at the peer's level (§27.1).
        if hello.level != SocketAccess::Operate {
            return Err(ClientError::Protocol("query unavailable".into()));
        }
        args.insert("name".into(), name.into());
        let mut stream = self.rpc(deadline)?;
        write_request(&mut stream, deadline, name, "ux_query", Value::Object(args))?;
        let reply = read_reply(&mut stream, deadline)?;
        envelope::<QueryResult>(&reply, name).map(|r| r.0)
    }
}

#[cfg(test)]
mod tests;
