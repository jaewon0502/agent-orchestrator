//! The screen's view of one event stream (DESIGN.md §27.6). No transport or engine access.
use orch_contract::{ReduceError, Snapshot, UxEvent, reduce};
use std::sync::{Arc, Weak};

/// An opaque identity for a single subscription. Reconnecting to the same engine run
/// must still distinguish queued events from the old stream.
#[derive(Clone)]
pub struct StreamId(Weak<()>);

impl StreamId {
    // Only ScreenState owns the subscription. Queued events and cached
    // suggestions must not keep it alive across a disconnect.
    pub(crate) fn is_live(&self) -> bool {
        self.0.strong_count() != 0
    }
}

/// Only a synchronized snapshot can supply visible rows or targets for UI actions.
pub struct ScreenState {
    stream: Arc<()>,
    current: Option<Snapshot>,
}

/// Diagnostic categories without untrusted event text, IDs or server error messages.
#[derive(Debug, PartialEq, Eq)]
pub enum ResyncReason {
    EngineRequested,
    RunChanged,
    Sequence { have: i64, got: i64 },
    InconsistentEvent,
}

#[derive(Debug, PartialEq, Eq)]
#[must_use = "a rejected event requires a fresh snapshot and stream"]
pub enum Update {
    Applied,
    /// Stop the old stream and fetch a snapshot. The error is for diagnostics only.
    RequestSnapshot(ResyncReason),
    /// The event belongs to a retired subscription or a resync is already in progress.
    Ignored,
}

impl ScreenState {
    pub fn new(snapshot: Snapshot) -> Self {
        Self {
            stream: Arc::new(()),
            current: Some(snapshot),
        }
    }

    /// Capture this once when subscribing and tag every queued event with it.
    pub fn stream_id(&self) -> StreamId {
        StreamId(Arc::downgrade(&self.stream))
    }

    pub(crate) fn on_stream(&self, stream: &StreamId) -> bool {
        Weak::ptr_eq(&Arc::downgrade(&self.stream), &stream.0)
    }

    /// No stale rows or resume cursor are exposed during a resync.
    pub fn current(&self) -> Option<&Snapshot> {
        self.current.as_ref()
    }

    /// After resync, replace this state with `ScreenState::new(fresh)` and subscribe
    /// from the new snapshot's run ID and sequence, discarding the old stream.
    pub fn apply(&mut self, stream: &StreamId, event: &UxEvent) -> Update {
        if !self.on_stream(stream) {
            return Update::Ignored;
        }
        let Some(snapshot) = self.current() else {
            return Update::Ignored;
        };
        match reduce(snapshot, event) {
            Ok(next) => {
                self.current = Some(next);
                Update::Applied
            }
            Err(error) => {
                self.current = None;
                Update::RequestSnapshot(match error {
                    ReduceError::Resync { .. } => ResyncReason::EngineRequested,
                    ReduceError::OtherRun { .. } => ResyncReason::RunChanged,
                    ReduceError::Seq { have, got } => ResyncReason::Sequence { have, got },
                    _ => ResyncReason::InconsistentEvent,
                })
            }
        }
    }
}
