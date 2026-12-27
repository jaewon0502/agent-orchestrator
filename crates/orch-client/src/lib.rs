//! Client side of the human socket protocol: the `EngineClient` trait, and the paths of
//! `orch stop` and `orch status` (which open the store read-only when no manager runs). These
//! paths call neither the TUI nor the engine (docs/RUST_ARCHITECTURE.md §4).
//!
//! On Unix, [`read_snapshot`] performs one read-only transaction. [`SocketClient`]
//! implements [`EngineClient`] for a live screen (DESIGN.md §27.12).

#[cfg(unix)]
mod commands;
#[cfg(unix)]
pub use commands::{
    GoalError, StatusReport, StopOutcome, act, human_socket, query, release, standing, state_root,
    status, stop, submit_goal,
};
pub mod intent;
#[cfg(unix)]
pub mod local;
pub mod process;
#[cfg(unix)]
mod socket;
#[cfg(unix)]
pub use socket::{
    ACTION_GREETING, ACTION_LIMIT, LEASE_LASTS, RENEW_EVERY, SocketAccess, SocketClient,
    read_snapshot,
};

use std::fmt;

use orch_contract::{ActionRequest, ActionResponse, Snapshot, UxEvent};

/// Why a call to the engine did not give an answer. A refused action is not an error: it is an
/// `ActionResponse` with status `rejected` or `stale`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ClientError {
    /// No engine answers (no socket, connection refused or closed). The screens show
    /// `engine_offline`.
    Offline(String),
    /// The engine answered something this client cannot read.
    Protocol(String),
    /// A read-only query the engine does not know, or whose target does not exist.
    UnknownQuery(String),
    /// The server refused a response that would exceed its line budget.
    ResponseTooLarge,
    /// The engine reported a failure while servicing the request.
    ServerInternal,
    /// The engine has another contract major. It did not get the action, or its answer to a
    /// full stop cannot be read.
    Incompatible,
    /// The engine refused this peer. Reconnecting cannot change its permissions.
    AccessDenied,
}

impl ClientError {
    const BUSY_REASON: &str = "engine busy";

    /// A busy engine remains offline for retry purposes.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Offline(reason) if reason == Self::BUSY_REASON)
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Offline(why) => write!(f, "engine offline: {why}"),
            Self::Protocol(why) => write!(f, "protocol error: {why}"),
            Self::UnknownQuery(what) => write!(f, "unknown query: {what}"),
            Self::ResponseTooLarge => f.write_str("engine response too large"),
            Self::ServerInternal => f.write_str("internal engine error"),
            Self::Incompatible => f.write_str("the engine has another contract version"),
            Self::AccessDenied => f.write_str("human socket access denied"),
        }
    }
}

impl std::error::Error for ClientError {}

/// The engine as the screens see it (DESIGN.md §27.12): `ux_hello`, `snapshot`, the event
/// stream, `ux_act` and `ux_query`. Synchronous: the TUI's EngineLink task calls it from its own
/// thread (§28.4 Track B), and the Mock answers at once.
pub trait EngineClient {
    /// `ux_hello`: the engine's `contract_version` (`<major>.<minor>`). Compare it with
    /// [`same_major`]; a different major opens the screens read-only (§27.1).
    fn hello(&mut self) -> Result<String, ClientError>;

    /// The whole current state.
    fn snapshot(&mut self) -> Result<Snapshot, ClientError>;

    /// The events after `since_seq` that the engine has sent so far, in order, without waiting.
    /// Apply them with `orch_contract::reduce`; on a `ReduceError` take a new snapshot.
    fn events(&mut self, since_seq: i64) -> Result<Vec<UxEvent>, ClientError>;

    /// `ux_act`: one action request (§27.5).
    fn act(&mut self, request: &ActionRequest) -> Result<ActionResponse, ClientError>;

    /// [`act`](Self::act) that tells an action that was never sent from one whose answer is
    /// missing. The outer error means that nothing was sent, so it is safe to ask the person
    /// again. After an inner `Offline` the engine may have carried the action out. A client that
    /// cannot tell them apart takes every error for the second.
    fn try_act(
        &mut self,
        request: &ActionRequest,
    ) -> Result<Result<ActionResponse, ClientError>, ClientError> {
        Ok(self.act(request))
    }

    /// `ux_query`: a read-only query by name with its arguments (§27.5, `QUERIES`). The answer
    /// is the JSON of the query's type (`PeekView`, `Briefing`, ...), decoded by the caller.
    fn query(
        &mut self,
        name: &str,
        args: &serde_json::Value,
    ) -> Result<serde_json::Value, ClientError>;
}

fn major(v: &str) -> Option<u32> {
    let (major, minor) = v.split_once('.')?;
    minor.parse::<u32>().ok()?;
    major.parse().ok()
}

/// Whether two contract versions `<major>.<minor>` share the major number. An unreadable version
/// does not match.
#[must_use]
pub fn same_major(a: &str, b: &str) -> bool {
    matches!((major(a), major(b)), (Some(x), Some(y)) if x == y)
}

#[cfg(test)]
mod tests {
    use super::same_major;

    #[test]
    fn only_the_major_number_matters() {
        assert!(same_major("0.5", "0.9"));
        assert!(same_major("1.0", "1.12"));
        assert!(!same_major("1.0", "0.5"));
        assert!(!same_major("1", "1.0"));
        assert!(!same_major("1.x", "1.0"));
        assert!(!same_major("", ""));
        assert!(same_major(
            orch_contract::CONTRACT_VERSION,
            orch_contract::CONTRACT_VERSION
        ));
    }
}
