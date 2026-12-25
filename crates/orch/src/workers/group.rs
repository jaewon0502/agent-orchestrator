//! One worker's process group, shared by the thread that runs the CLI and the
//! manager that may have to end it (§7.3, §11.2, §17.5).
//!
//! The launcher enters the group right after spawn and leaves it before it reaps
//! the leader. Every signal is sent while holding the same lock, so a signal can
//! only reach a leader that has not been reaped yet and whose id therefore
//! cannot have been reused.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use orch_adapter_codex::{Cancel, Stop as CodexStop};
use orch_client::process::{Stop, signal_worker};
use orch_engine::manager::live::{Outbox, Output};
use orch_engine::manager::resident::{Groups, Member};
use orch_engine::manager::turn::Watch;

/// The reference's stop sequence (proc.terminate): SIGINT to the leader and
/// 30 s, SIGTERM to the group and 10 s, then SIGKILL to the group.
pub const INTERRUPT_GRACE: Duration = Duration::from_secs(30);
pub const TERMINATE_GRACE: Duration = Duration::from_secs(10);

#[derive(Default)]
struct State {
    leader: Option<i32>,
    first: Option<i32>,
    reported: bool,
    // How often the turn marked the group; it should be once.
    initialized: u32,
    init_reported: bool,
    stop: bool,
    cooperative: bool,
}

pub struct Group {
    state: Mutex<State>,
    left: Condvar,
    graces: (Duration, Duration),
    cancel: Cancel,
    /// The manager's groups a leader joins while it runs, for the human socket's peer
    /// check: set for a judge's CLI, which the worker pool does not report.
    counted: Mutex<Option<Groups>>,
    /// What the turn's CLI printed and the manager has not taken yet.
    outbox: Outbox,
    /// The collector and the runaway rules of a worker's turn; a judge's has none.
    watch: Mutex<Option<Arc<Watch>>>,
}

impl Default for Group {
    fn default() -> Self {
        Self::with_graces(INTERRUPT_GRACE, TERMINATE_GRACE)
    }
}

/// Held by the launcher while its leader is unreaped. Dropping it leaves the group.
pub struct Entered {
    group: Arc<Group>,
    leader: i32,
    _counted: Option<Member>,
}

impl Drop for Entered {
    fn drop(&mut self) {
        let mut state = self.group.lock();
        if state.leader == Some(self.leader) {
            state.leader = None;
            state.cooperative = false;
        }
        drop(state);
        self.group.left.notify_all();
    }
}

impl Group {
    #[must_use]
    pub fn with_graces(interrupt: Duration, terminate: Duration) -> Self {
        Self {
            state: Mutex::default(),
            left: Condvar::new(),
            graces: (interrupt, terminate),
            cancel: Cancel::new(),
            counted: Mutex::default(),
            outbox: Outbox::default(),
            watch: Mutex::default(),
        }
    }

    /// Let `watch` follow the turn and end it, as [`Self::stop`], when a rule is hit.
    pub fn watch(self: &Arc<Self>, watch: &Arc<Watch>) {
        let group = Arc::downgrade(self);
        watch.on_hit(move || {
            if let Some(group) = group.upgrade() {
                group.stop();
            }
        });
        *self.watched() = Some(Arc::clone(watch));
    }

    fn watched(&self) -> MutexGuard<'_, Option<Arc<Watch>>> {
        self.watch.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take a line of the turn, for the rules that watch it and for the manager.
    pub(crate) fn hear(&self, output: Output) {
        if let Some(watch) = &*self.watched() {
            watch.heard(&output.events);
        }
        self.outbox.put(output);
    }

    #[must_use]
    pub fn outbox(&self) -> &Outbox {
        &self.outbox
    }

    /// Count each leader that enters among `groups` until it leaves.
    pub fn count_in(&self, groups: Groups) {
        *self.counted.lock().unwrap_or_else(PoisonError::into_inner) = Some(groups);
    }

    fn member(&self, leader: i32) -> Option<Member> {
        self.counted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|groups| groups.enter(i64::from(leader)))
    }

    /// Cooperative cancellation flag tripped by [`Self::stop`], including
    /// during pre-launch probes before a worker leader enters the group.
    #[must_use]
    pub fn cancel_handle(&self) -> Cancel {
        self.cancel.clone()
    }

    /// The same interrupt/terminate grace policy in the Codex adapter's format.
    #[must_use]
    pub fn stop_policy(&self) -> CodexStop {
        CodexStop {
            interrupt_grace: self.graces.0,
            term_grace: self.graces.1,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Call right after spawning a leader with `process_group(0)`, before reaping it.
    /// A stop requested earlier starts at once.
    #[must_use]
    pub fn enter(self: &Arc<Self>, leader: u32) -> Option<Entered> {
        self.spawned(leader);
        let leader = i32::try_from(leader).ok().filter(|&id| id > 1)?;
        let mut state = self.lock();
        state.leader = Some(leader);
        state.first.get_or_insert(leader);
        state.cooperative = false;
        let stop = state.stop;
        drop(state);
        if stop {
            self.spawn_stop(leader);
        }
        Some(Entered {
            group: Arc::clone(self),
            leader,
            _counted: self.member(leader),
        })
    }

    fn spawned(&self, leader: u32) {
        if let Some(watch) = &*self.watched() {
            watch.spawned(leader);
        }
    }

    /// Record a leader whose adapter drives the stop sequence cooperatively via
    /// [`Self::cancel_handle`], so [`Self::stop`] does not send duplicate signals.
    #[must_use]
    pub fn enter_controlled(self: &Arc<Self>, leader: u32) -> Option<Entered> {
        self.spawned(leader);
        let leader = i32::try_from(leader).ok().filter(|&id| id > 1)?;
        let mut state = self.lock();
        state.leader = Some(leader);
        state.first.get_or_insert(leader);
        state.cooperative = true;
        drop(state);
        Some(Entered {
            group: Arc::clone(self),
            leader,
            _counted: self.member(leader),
        })
    }

    /// The first leader's group, reported once, for orphan cleanup after a crash.
    pub fn take_spawned(&self) -> Option<i64> {
        let mut state = self.lock();
        if state.reported {
            return None;
        }
        let first = state.first?;
        state.reported = true;
        Some(i64::from(first))
    }

    /// Whether a leader entered: the turn's CLI was spawned. Unlike the two
    /// reports it takes nothing, so a judge can ask after its run without hiding
    /// the PID from recovery or the init from the admission gate.
    #[must_use]
    pub fn entered(&self) -> bool {
        self.lock().first.is_some()
    }

    /// The turn passed its init check: Codex when its leader enters, Claude and
    /// agy once their stream's init event is accepted. Entering alone never
    /// marks it, so a turn whose init never comes holds the gate its 2 minutes.
    pub fn mark_initialized(&self) {
        let mut state = self.lock();
        state.initialized = state.initialized.saturating_add(1);
    }

    /// How often the turn marked the group initialized. Public so the coupling
    /// test can check that a turn marks it once, after more events follow.
    #[must_use]
    pub fn init_marks(&self) -> u32 {
        self.lock().initialized
    }

    /// Whether the turn was marked initialized, reported once (the §17.3
    /// "stable" signal).
    pub fn take_initialized(&self) -> bool {
        let mut state = self.lock();
        let initialized = state.initialized > 0 && !state.init_reported;
        state.init_reported |= initialized;
        initialized
    }

    #[must_use]
    pub fn stop_requested(&self) -> bool {
        self.lock().stop
    }

    /// End the running leader's group and any leader that enters later. Never
    /// blocks the caller: the sequence runs on its own short-lived thread.
    pub fn stop(self: &Arc<Self>) {
        let mut state = self.lock();
        if std::mem::replace(&mut state.stop, true) {
            return;
        }
        let leader = (!state.cooperative).then_some(state.leader).flatten();
        drop(state);
        self.cancel.cancel();
        if let Some(leader) = leader {
            self.spawn_stop(leader);
        }
    }

    fn spawn_stop(self: &Arc<Self>, leader: i32) {
        let group = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("orch-stop".into())
            .spawn(move || group.run_stop(leader));
        if spawned.is_err() {
            // No thread to wait with: skip the graces rather than leave it running.
            self.signal(leader, Stop::Kill);
        }
    }

    fn run_stop(&self, leader: i32) {
        let (interrupt, terminate) = self.graces;
        for (stop, grace) in [
            (Stop::Interrupt, Some(interrupt)),
            (Stop::Terminate, Some(terminate)),
            (Stop::Kill, None),
        ] {
            if !self.signal(leader, stop) {
                return;
            }
            if let Some(grace) = grace
                && self.wait_left(leader, grace)
            {
                return;
            }
        }
    }

    // False when the leader already left, so nothing may be signalled.
    fn signal(&self, leader: i32, stop: Stop) -> bool {
        let state = self.lock();
        if state.leader != Some(leader) {
            return false;
        }
        let _ = signal_worker(leader, stop);
        true
    }

    fn wait_left(&self, leader: i32, grace: Duration) -> bool {
        let until = Instant::now() + grace;
        let mut state = self.lock();
        while state.leader == Some(leader) {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            state = self
                .left
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }
}

#[cfg(test)]
mod tests;
