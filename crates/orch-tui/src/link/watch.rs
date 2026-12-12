//! Home subscription with an independent emergency stop. Only the transport can renew a lease.
//! No terminal input or draw call is required to drive this loop (DESIGN.md §27.6).
use super::{EngineLink, ExitChoice, FeedbackUpdate, LinkError, Sync, feedback::FeedbackLog};
use orch_client::{ClientError, EngineClient};
use orch_contract::{ActionResponse, ActionStatus, EngineState, LeaseState, RunMode, Snapshot};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

const PERIOD: Duration = Duration::from_secs(5);
const LOST: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(200);

type View = Result<ForegroundFrame, LinkError>;
type Answer = Result<ActionResponse, LinkError>;

enum Command {
    StopAll,
    Exit(ExitChoice),
}

enum Control {
    Close,
    Request(String, Command, mpsc::Sender<Answer>),
}

/// The snapshot and feedback signals observed at the same event cursor.
#[derive(Clone)]
pub struct ForegroundFrame {
    pub snapshot: Arc<Snapshot>,
    feedback: FeedbackLog,
}

impl ForegroundFrame {
    pub fn feedback(&self) -> &[FeedbackUpdate] {
        &self.feedback.0
    }
}

/// The render thread reads just the newest snapshot. A suspended UI cannot build up a
/// backlog of stale frames. Dropping the handle ends the subscription and joins its task.
pub struct ForegroundWatch {
    latest: Arc<Mutex<View>>,
    control: mpsc::Sender<Control>,
    task: Option<JoinHandle<()>>,
}

impl ForegroundWatch {
    /// Wake the subscription task without waiting for a redraw or the next poll.
    /// The receiver reports the engine's answer, not just that the request was queued.
    pub fn stop_all(&self, request_id: String) -> Result<mpsc::Receiver<Answer>, LinkError> {
        self.request(request_id, Command::StopAll)
    }

    /// Release the subscription only once the engine has completed the explicit exit.
    pub fn exit_choice(
        &self,
        request_id: String,
        choice: ExitChoice,
    ) -> Result<mpsc::Receiver<Answer>, LinkError> {
        self.request(request_id, Command::Exit(choice))
    }

    fn request(
        &self,
        request_id: String,
        command: Command,
    ) -> Result<mpsc::Receiver<Answer>, LinkError> {
        let (reply, answer) = mpsc::channel();
        self.control
            .send(Control::Request(request_id, command, reply))
            .map_err(|_| LinkError::Offline)?;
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

impl Drop for ForegroundWatch {
    fn drop(&mut self) {
        let _ = self.control.send(Control::Close);
        if let Some(task) = self.task.take() {
            let _ = task.join();
        }
    }
}

impl<C: EngineClient + Send + 'static> EngineLink<C> {
    fn frame(&self) -> View {
        Ok(ForegroundFrame {
            snapshot: Arc::new(self.snapshot().ok_or(LinkError::Offline)?.clone()),
            feedback: self.feedback.clone(),
        })
    }

    /// Start immediately after connecting a lease=true subscription. The callback must
    /// renew on that same client, with bounded I/O. EngineClient does not yet expose the
    /// socket's ux_lease operation. Never emulate it with an action or a query.
    pub fn watch_foreground(
        self,
        renew: impl FnMut(&mut C) -> Result<(), ClientError> + Send + 'static,
    ) -> Result<ForegroundWatch, LinkError> {
        self.watch_with_clock(renew, Tick::now)
    }

    fn watch_with_clock(
        mut self,
        mut renew: impl FnMut(&mut C) -> Result<(), ClientError> + Send + 'static,
        clock: impl Fn() -> Tick + Send + 'static,
    ) -> Result<ForegroundWatch, LinkError> {
        if self.challenge().is_some() {
            return Err(LinkError::InvalidAction);
        }
        let latest = Arc::new(Mutex::new(Ok(self.frame()?)));
        let shared = Arc::clone(&latest);
        let (control, rx) = mpsc::channel();
        let mut lease = Lease::new(&self, clock());
        let task = thread::Builder::new()
            .name("orch-home".into())
            .spawn(move || {
                loop {
                    let wait = lease.wait(clock());
                    let command = match rx.recv_timeout(wait) {
                        Ok(Control::Request(id, command, reply)) => {
                            let result = match command {
                                Command::StopAll => self.stop_all(id),
                                Command::Exit(choice) => self.exit_choice(id, choice),
                            };
                            let outcome = result.as_ref().map(|r| r.status).map_err(|e| *e);
                            if matches!(command, Command::Exit(_))
                                && outcome == Ok(ActionStatus::Done)
                            {
                                // No final poll or heartbeat on a relinquished subscription.
                                drop(rx);
                                if let Ok(mut view) = shared.lock() {
                                    *view = Err(LinkError::Offline);
                                }
                                let _ = reply.send(result);
                                return;
                            }
                            let _ = reply.send(result);
                            Some(outcome)
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Ok(Control::Close) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    // Poll even after a command so repeated input cannot starve the lease.
                    let next = if let Some(Err(e)) = command
                        && self.snapshot().is_none()
                    {
                        Err(e)
                    } else {
                        match lease.step(&mut self, &mut renew, &clock) {
                            Ok(Sync::Events(0)) if command != Some(Ok(ActionStatus::Stale)) => {
                                continue;
                            }
                            Ok(_) => self.frame(),
                            Err(e) => Err(e),
                        }
                    };
                    let failed = next.is_err();
                    let Ok(mut view) = shared.lock() else { break };
                    *view = next;
                    if failed {
                        break;
                    }
                }
            })
            .map_err(|_| LinkError::Offline)?;
        Ok(ForegroundWatch {
            latest,
            control,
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

    fn held<C: EngineClient>(link: &EngineLink<C>) -> bool {
        link.writable()
            && link.snapshot().is_some_and(|s| {
                s.modes.run_mode == RunMode::Foreground
                    && s.engine.lease == LeaseState::Held
                    && !matches!(s.engine.state, EngineState::Offline | EngineState::Stopped)
            })
    }

    fn wait(&self, now: Tick) -> Duration {
        if self.held {
            PERIOD.saturating_sub(now.since(self.last)).min(POLL)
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
            if elapsed >= PERIOD {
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
    use orch_mock::MockEngine;
    use std::cell::Cell;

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
    fn no_renewal_on_release_unattended_mode_or_incompatible_version() {
        for condition in ["released", "lost", "unattended", "wrong-version", "stopped"] {
            let mut link = connected();
            let start = Tick::now();
            let mut lease = Lease::new(&link, start);
            let mut s = link.snapshot().unwrap().clone();
            match condition {
                "released" => s.engine.lease = LeaseState::Released,
                "lost" => s.engine.lease = LeaseState::Lost,
                "unattended" => s.modes.run_mode = RunMode::Unattended,
                "wrong-version" => link.writable = false,
                _ => s.engine.state = EngineState::Stopped,
            }
            link.state = Some(ScreenState::new(s));
            lease
                .step(&mut link, &mut |_| panic!("unexpected renewal"), || {
                    start.after(PERIOD)
                })
                .unwrap();
            assert!(!lease.held);
        }
    }

    #[test]
    fn clock_changes_cannot_keep_an_expired_subscription_alive() {
        let start = Tick::now();
        for now in [
            Tick(start.0, start.1 + LOST),
            Tick(start.0 + LOST, start.1 - PERIOD),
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
        let mut released = held.clone();
        released.engine.lease = LeaseState::Released;
        link.state = Some(ScreenState::new(released));
        lease
            .step(&mut link, &mut |_| panic!("released"), || {
                start.after(PERIOD)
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
        let calls = Cell::new(0u32);
        let clock = move || {
            let n = calls.get();
            calls.set(n + 1);
            start.after(PERIOD * n.div_ceil(2))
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
        watch.task.take().unwrap().join().unwrap();
        assert_eq!(watch.latest().unwrap_err(), LinkError::Offline);
    }
}
