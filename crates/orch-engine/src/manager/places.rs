//! Sampling and admission for the single local R1 place (§17.2–17.5).
//! The resident supervisor supplies outstanding reservations on each tick.

use std::collections::HashMap;

use orch_contract::{MessageKey, MessageRef, PlaceRow};
use orch_store::write;
use serde_json::{Value, json};

use super::applied::Config;
use super::engine::{Engine, Result, event};
use crate::admission::{
    self, AdmissionGate, LinuxAsk, LinuxPoint, MAC_PERIOD_S, Mode, NEW_WORKER_PROCS, NO_BASELINE,
    Point, Reservation, ShedController, ShedState, SwapHours, Why,
};
use crate::events::Level;
use crate::model::{Card, CardState};
use crate::uxview::day_start;

pub struct Places<'a> {
    measure: &'a mut dyn FnMut() -> Option<Point>,
    ctl: ShedController,
    pub gate: AdmissionGate,
    pub mac_enabled: bool,
    pub vm_size: i64,
    max_workers: Option<u32>,
    sampled_at: Option<f64>,
    point: Option<Point>,
    state: Option<ShedState>,
    blocked: Vec<&'static str>,
    /// The reasons of each card that waits, since the last start. All were reported.
    reported: HashMap<String, Vec<&'static str>>,
    /// The newest report.
    latest: Vec<&'static str>,
    reservations: Vec<Reservation>,
    swap: Option<Swap>,
    /// When the sizes of a worker last did not fit, and what was short.
    refused: Option<(f64, MessageKey)>,
    /// The row the screens have, and since when.
    shown: Option<(PlaceRow, f64)>,
}

/// What the Mac swaps by itself, for a manager that lives long enough to learn it (§17.2).
struct Swap {
    hours: SwapHours,
    /// Since when nothing of orch runs.
    quiet_since: Option<f64>,
    saved: Value,
    saved_at: f64,
}

/// Seconds without work of orch before a point counts as the Mac's own: a worker that just
/// ended leaves pages behind that the other apps bring back in.
const SWAP_LEARN_AFTER_S: f64 = 60.0;
/// Seconds between two writes of what was learned.
const SWAP_SAVE_EVERY_S: f64 = 600.0;
/// Seconds between two samples after which the manager is taken to have been in a check or a
/// review in between, which hold no reservation. Otherwise it samples each [`MAC_PERIOD_S`].
const OWN_WORK_GAP_S: f64 = 10.0;
/// Seconds between two rows of the screens that differ only in what was measured. No event
/// carries a row, so each new one makes every screen read everything anew.
const ROW_EVERY_S: f64 = 300.0;
/// The least change of the free memory, in GiB, that makes another row.
const ROW_GIB: f64 = 0.5;
/// Seconds a refused worker counts as what blocks the machine: one that still waits asks
/// again within a minute.
const REFUSED_FOR_S: f64 = 90.0;

impl<'a> Places<'a> {
    /// An unavailable or failed measurement must be returned as None.
    pub fn new(measure: &'a mut dyn FnMut() -> Option<Point>, mode: Mode) -> Self {
        Self {
            measure,
            ctl: ShedController::new("mac", mode, NO_BASELINE, None),
            gate: AdmissionGate::new(),
            mac_enabled: true,
            vm_size: 0,
            max_workers: None,
            sampled_at: None,
            point: None,
            state: None,
            blocked: Vec::new(),
            reported: HashMap::new(),
            latest: Vec::new(),
            reservations: Vec::new(),
            swap: None,
            refused: None,
            shown: None,
        }
    }

    /// Learn from now on what the Mac swaps without a worker, beginning with `saved`, which
    /// an earlier [`Self::learned`] gave.
    pub(super) fn learn_swap(&mut self, saved: Value) {
        self.swap = Some(Swap {
            hours: SwapHours::from_json(&saved),
            quiet_since: None,
            saved,
            saved_at: f64::NEG_INFINITY,
        });
    }

    /// What was learned, when it is time to store it and it changed.
    pub(super) fn learned(&mut self, now: f64) -> Option<Value> {
        let swap = self.swap.as_mut()?;
        if now - swap.saved_at < SWAP_SAVE_EVERY_S {
            return None;
        }
        let hours = swap.hours.to_json();
        if swap.hours == SwapHours::default() || hours == swap.saved {
            return None;
        }
        swap.saved_at = now;
        swap.saved.clone_from(&hours);
        Some(hours)
    }

    /// Work of orch without a reservation runs: a planning call, a preparation or a proof.
    /// What the Mac swaps now, and for a while after, is not its own.
    pub(super) fn not_quiet(&mut self) {
        if let Some(swap) = &mut self.swap {
            swap.quiet_since = None;
        }
    }

    fn follow_swap(&mut self, now: f64) {
        let (Some(swap), Some(Point::Mac(point))) = (&mut self.swap, &self.point) else {
            return;
        };
        let hour = ((now - day_start(now)) / 3600.0) as usize;
        if self.reservations.is_empty() {
            let since = *swap.quiet_since.get_or_insert(now);
            if now - since >= SWAP_LEARN_AFTER_S {
                swap.hours.learn(hour, point);
            }
        } else {
            swap.quiet_since = None;
        }
        self.ctl.baseline = swap.hours.at(hour);
    }

    /// A place under the applied policy `config`.
    pub(super) fn under(measure: &'a mut dyn FnMut() -> Option<Point>, config: &Config) -> Self {
        let mut places = Self::new(measure, config.mode);
        places.follow(config);
        places
    }

    /// Take the memory mode, the number of workers, the size of the machines inside this one
    /// and whether it is on from the applied policy.
    pub(super) fn follow(&mut self, config: &Config) {
        self.mac_enabled = config.mac_enabled;
        self.vm_size = config.vm_size;
        self.set_mode(config.mode);
        self.set_max_workers(config.max_workers);
    }

    pub fn set_mode(&mut self, mode: Mode) {
        self.ctl.mode = mode;
    }

    /// The person's number of workers at once, `None` for as many as fit (§7.4). A number
    /// takes the place of the forecast of what workers will grow into: up to it, a worker
    /// starts while the memory measured now keeps the reserve and nothing else is short.
    pub fn set_max_workers(&mut self, max: Option<u32>) {
        self.max_workers = max;
        self.ctl.forecast = max.is_none();
    }

    /// Whether the person's number of workers already run.
    #[must_use]
    pub fn full(&self, running: usize) -> bool {
        self.max_workers.is_some_and(|max| running >= max as usize)
    }

    /// Whether the disk is short by the last measurement, with or without a worker to admit.
    pub(super) fn low_disk(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| state.reasons.iter().any(|why| reason(why) == LOW_DISK))
    }

    #[must_use]
    pub fn due(&self, now: f64) -> bool {
        self.state.is_none() || self.aged(now)
    }

    /// Whether the last measurement, also one that failed, is a period old.
    pub(super) fn aged(&self, now: f64) -> bool {
        self.sampled_at
            .is_some_and(|last| now - last >= MAC_PERIOD_S)
    }

    pub fn sample(&mut self, now: f64, reservations: &[Reservation]) -> Option<&ShedState> {
        reservations.clone_into(&mut self.reservations);
        if self.due(now) {
            if self
                .sampled_at
                .is_some_and(|last| now - last > OWN_WORK_GAP_S)
            {
                self.not_quiet();
            }
            self.sampled_at = Some(now);
            self.point = (self.measure)();
            self.follow_swap(now);
            self.state = if let Some(point) = &mut self.point {
                point.not_after(now);
                Some(self.ctl.update(point.clone(), now, reservations))
            } else {
                self.ctl.on_missing(now)
            };
        }
        self.state.as_ref()
    }

    /// Whether the CPU was overloaded when the place was last measured.
    pub(super) fn cpu_busy(&self) -> bool {
        self.point.as_ref().is_some_and(Point::cpu_busy)
    }

    pub fn record_shed(&mut self, now: f64) {
        self.ctl.record_shed(now);
        if let Some(state) = &mut self.state {
            state.shed_now = false;
        }
    }

    /// This machine as the screens show it (§18), `None` before it was measured. It stays
    /// the same until a person would see a difference: what blocks the next worker changes it
    /// at once, the numbers at most each [`ROW_EVERY_S`].
    pub(super) fn row(&mut self, now: f64) -> Option<&PlaceRow> {
        self.sampled_at?;
        let gib = |bytes: i64| (bytes.max(0) as f64 / admission::GIB as f64 * 10.0).round() / 10.0;
        let disk = match &self.point {
            None => None,
            Some(Point::Mac(p)) => p.disk_free,
            Some(Point::Linux(p)) => p.disk_free,
        };
        let (free, pressure) = match &self.point {
            None => (None, None),
            Some(Point::Mac(p)) => (
                Some(p.h),
                ["normal", "warn", "critical"]
                    .into_iter()
                    .find(|level| *level == p.pressure),
            ),
            Some(Point::Linux(p)) => (p.mem_available, linux_pressure(p)),
        };
        let next = PlaceRow {
            place: "local".to_owned(),
            kind: "local".to_owned(),
            free_gib: free.map(gib),
            free_disk_gib: disk.map(gib),
            pressure: pressure.map(str::to_owned),
            blocked_reason: self.blocked_by(now).map(|key| MessageRef {
                key,
                args: Default::default(),
                text_args: Default::default(),
            }),
        };
        let stays = self.shown.as_ref().is_some_and(|(row, since)| {
            let far = |before: Option<f64>, after: Option<f64>| match (before, after) {
                (Some(before), Some(after)) => (before - after).abs() >= ROW_GIB,
                (before, after) => before != after,
            };
            let moved = row.pressure != next.pressure
                || far(row.free_gib, next.free_gib)
                || far(row.free_disk_gib, next.free_disk_gib);
            row.blocked_reason == next.blocked_reason && (!moved || now - since < ROW_EVERY_S)
        });
        if !stays {
            self.shown = Some((next, now));
        }
        self.shown.as_ref().map(|(row, _)| row)
    }

    fn blocked_by(&self, now: f64) -> Option<MessageKey> {
        match &self.state {
            None => Some(MessageKey::PlaceBlockedStaleSample),
            Some(state) if state.admit_stopped && state.reasons.is_empty() => {
                Some(MessageKey::PlaceBlockedMemory)
            }
            Some(state) if state.admit_stopped => state.reasons.iter().find_map(short_of),
            Some(_) => self
                .refused
                .filter(|(at, _)| now - at < REFUSED_FOR_S)
                .map(|(_, key)| key),
        }
    }

    #[must_use]
    pub fn blocked_reasons(&self) -> &[&'static str] {
        &self.blocked
    }

    /// A worker was let in. What keeps the others waiting now is news again.
    pub(super) fn started(&mut self, attempt: &str, now: f64) {
        self.gate.record_admit(attempt, now);
        self.reported.clear();
    }

    /// Forget why cards waited that no longer wait for a worker, a check, a verdict or a merge.
    pub(super) fn keep_waiting(&mut self, cards: &[Card]) {
        self.reported.retain(|id, _| {
            cards.iter().any(|card| {
                card.id == *id
                    && matches!(
                        card.state,
                        CardState::Ready
                            | CardState::Checking
                            | CardState::RedCheck
                            | CardState::Judging
                            | CardState::Queued
                            | CardState::Merging
                    )
            })
        });
    }

    /// Forget the last refusal, so that a refusal seen afterwards is a new one.
    pub(super) fn clear_blocked(&mut self) {
        self.blocked.clear();
    }

    pub fn admit(&mut self, now: f64, reservations: &[Reservation], new_peak: i64) -> bool {
        if !self.mac_enabled {
            self.blocked = vec!["Mac workers are disabled"];
            return false;
        }
        let settled = self.gate.may_decide(now);
        self.decide(now, reservations, new_peak, settled)
    }

    /// Whether a review, a check or a judge, may take `peak` beside the workers that hold
    /// `reservations`, and whether the disk is short. All it may take is set aside from its
    /// start, so it neither waits for the last worker to settle nor makes the next one wait. It
    /// goes on where the person switched the Mac off for new workers.
    pub(super) fn admit_review(
        &mut self,
        conn: &mut orch_store::Connection,
        now: f64,
        card: &str,
        reservations: &[Reservation],
        peak: i64,
    ) -> Result<(bool, bool)> {
        let allowed = self.decide(now, reservations, peak, true);
        self.report(conn, now, card, allowed)
    }

    fn decide(
        &mut self,
        now: f64,
        reservations: &[Reservation],
        new_peak: i64,
        settled: bool,
    ) -> bool {
        self.blocked.clear();
        if let (Some(state), Some(point)) = (&self.state, &self.point) {
            if state.admit_stopped {
                self.blocked.extend(state.reasons.iter().map(reason));
                if self.blocked.is_empty() {
                    self.blocked.push("memory pressure");
                }
            } else if settled {
                // The gap after a shed (§17.5) keeps the sizes even under the person's number:
                // without it the place fills again at the bare reserve and sheds again.
                let held = admission::readmit_held_back(state, reservations, new_peak);
                let decide = |reservations: &[Reservation], new_peak| match point {
                    Point::Mac(point) => admission::decide_mac(
                        &self.ctl.mac_window(),
                        reservations,
                        new_peak,
                        self.ctl.mode,
                        now,
                        held + admission::mac_vm_held_back(point, self.vm_size),
                        &self.ctl.baseline,
                        NEW_WORKER_PROCS,
                    ),
                    Point::Linux(_) => admission::decide_linux(
                        &self.ctl.linux_window(),
                        reservations,
                        new_peak,
                        now,
                        &LinuxAsk {
                            held_back: held,
                            ..LinuxAsk::default()
                        },
                    ),
                };
                let decision = if self.ctl.forecast {
                    decide(reservations, new_peak)
                } else {
                    decide(&[], 0)
                };
                self.blocked.extend(decision.reasons.iter().map(reason));
                let key = decision.reasons.iter().find_map(short_of);
                // The person's number would let it in now ([`Self::set_max_workers`]).
                let forecast = self.ctl.forecast && !decision.admit && decide(&[], 0).admit;
                let key = key.map(|key| match forecast {
                    true => MessageKey::PlaceBlockedMemoryGrowth,
                    false => key,
                });
                self.refused = key.map(|key| (now, key));
                return decision.admit;
            } else {
                self.blocked
                    .push("waiting for the previous worker to settle");
            }
        } else {
            self.blocked.push("no measurement available");
        }
        false
    }

    /// Tell why `card` was refused, unless it is known already.
    fn report(
        &mut self,
        conn: &mut orch_store::Connection,
        now: f64,
        card: &str,
        allowed: bool,
    ) -> Result<(bool, bool)> {
        if allowed {
            self.reported.remove(card);
            return Ok((true, false));
        }
        // Each waiting card has reasons of its own, as each asks for its own peak. Cards
        // that wait for the same are told of once. A person is shown the newest report, so
        // one that is true of no waiting card any more is followed by this one.
        let known = self.reported.values().any(|told| *told == self.blocked);
        let current = self.latest == self.blocked
            || (self.reported.iter()).any(|(id, told)| id != card && *told == self.latest);
        if !known || !current {
            let reasons = self.blocked.iter().take(5).collect::<Vec<_>>();
            write(conn, |tx| {
                event(
                    tx,
                    "admission_blocked",
                    Level::Info,
                    &[("host", "mac")],
                    json!({"reasons":reasons}),
                    now,
                )
            })?;
            self.latest.clone_from(&self.blocked);
        }
        self.reported.insert(card.into(), self.blocked.clone());
        Ok((false, self.blocked.contains(&LOW_DISK)))
    }
}

const LOW_DISK: &str = "free disk below the floor";

/// What a person is told is short, if the screens have words for it.
fn short_of(why: &Why) -> Option<MessageKey> {
    match why {
        Why::NoSample
        | Why::MemAvailableUnread
        | Why::Stale { .. }
        | Why::PressureUnknown
        | Why::MissingStage3 => Some(MessageKey::PlaceBlockedStaleSample),
        Why::MacDiskShort { .. } | Why::LinuxDiskShort { .. } => Some(MessageKey::PlaceBlockedDisk),
        Why::CpuBusy { .. } | Why::PsiCpuSome { .. } => Some(MessageKey::PlaceBlockedCpu),
        Why::ProcsNearLimit { .. } => Some(MessageKey::PlaceBlockedProcesses),
        _ => Some(MessageKey::PlaceBlockedMemory),
    }
}

/// Linux gives no level of its own: warn is where no worker starts any more, critical where
/// one ends (§17.3, §17.5).
fn linux_pressure(point: &LinuxPoint) -> Option<&'static str> {
    let some = point.psi_mem_some?;
    let full = point.psi_mem_full.unwrap_or(0.0);
    Some(if full >= admission::PSI_MEMORY_FULL_SHED {
        "critical"
    } else if some >= admission::PSI_MEMORY_SOME_ADMIT || full >= admission::PSI_MEMORY_FULL_ADMIT {
        "warn"
    } else {
        "normal"
    })
}

// Stable descriptions suppress duplicate board events as measurements fluctuate.
pub(super) fn reason(why: &Why) -> &'static str {
    match why {
        Why::NoSample | Why::MemAvailableUnread => "no measurement available",
        Why::Stale { .. } => "stale measurement",
        Why::MemoryShort { .. } => "insufficient memory headroom",
        Why::PressureCritical => "critical memory pressure",
        Why::PressureUnknown => "unknown memory pressure",
        Why::PressureWarn => "elevated memory pressure",
        Why::SwapInFast { .. } | Why::SwapInHeld => "high swap-in rate",
        Why::SwapOutFast { .. } => "high swap-out rate",
        Why::SwapGrowth { .. } => "rapid swap growth",
        Why::Compressor { .. } => "high memory compression",
        Why::MacDiskShort { .. } | Why::LinuxDiskShort { .. } => LOW_DISK,
        Why::CpuBusy { .. } | Why::PsiCpuSome { .. } => "CPU busy",
        Why::ProcsNearLimit { .. } => "process limit near",
        Why::Clearing { .. } => "waiting for sustained recovery",
        Why::Resting { .. } => "resting after a shed",
        Why::MissingStage3 => "missing measurement after critical pressure",
        _ => "memory pressure",
    }
}

impl<'a> Engine<'a> {
    /// Enable measurement-based admission for local workers.
    #[must_use]
    pub fn with_places(mut self, places: Places<'a>) -> Self {
        self.places = Some(places);
        self
    }

    /// Whether a worker expected to take `peak` may start on `card` now, or `alone` when no
    /// other one runs.
    pub(super) fn may_start_worker(&mut self, card: &str, peak: i64, alone: i64) -> Result<bool> {
        let now = self.now();
        let (allowed, low_disk) = match (&mut self.places, &mut self.admission, &mut self.pump) {
            (Some(p), ..) => p.check(self.conn, now, card, peak, alone)?,
            (_, Some(p), _) => p.check(self.conn, now, card, peak, alone)?,
            // The resident's judge.
            (_, _, Some(pump)) => pump.admit(self.conn, now, card, peak)?,
            _ => return Ok(true),
        };
        if low_disk {
            self.sweep_kept_worktrees(true)?;
        }
        Ok(allowed)
    }
}

// Borrow the supervisor's measurements across short-lived engine phases.
pub(super) trait Admission {
    fn check(
        &mut self,
        conn: &mut orch_store::Connection,
        now: f64,
        card: &str,
        peak: i64,
        alone: i64,
    ) -> Result<(bool, bool)>;
}

impl Admission for Places<'_> {
    fn check(
        &mut self,
        conn: &mut orch_store::Connection,
        now: f64,
        card: &str,
        peak: i64,
        alone: i64,
    ) -> Result<(bool, bool)> {
        let reservations = std::mem::take(&mut self.reservations);
        let peak = if reservations.is_empty() { alone } else { peak };
        let allowed = self.admit(now, &reservations, peak);
        self.reservations = reservations;
        self.report(conn, now, card, allowed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission::MacPoint;
    use crate::manager::resident::tests::{Test, registered};
    use crate::model::{CardKind, CardSpec};

    /// A Mac with room for a worker whose own apps read 30 MB/s from swap.
    fn swapping(ts: f64) -> MacPoint {
        MacPoint {
            ts,
            h: 64 << 30,
            pressure: "normal".into(),
            swapin_bps: Some(30e6),
            swapout_bps: Some(0.0),
            ..MacPoint::default()
        }
    }

    fn worker() -> Reservation {
        Reservation {
            attempt_id: "A00001".into(),
            expected_peak: 0,
            current: 0,
            memory_max: None,
        }
    }

    #[test]
    fn the_macs_own_swapping_closes_admission_only_until_it_is_learned() {
        let start = day_start(1_800_000_000.0) + 10.0 * 3600.0;
        let clock = std::cell::Cell::new(start);
        let mut measure = || Some(Point::Mac(swapping(clock.get())));
        let mut places = Places::new(&mut measure, Mode::Max);
        places.learn_swap(Value::Null);
        assert_eq!(places.learned(start), None);
        let admits = |places: &mut Places<'_>, at: f64, running: &[Reservation]| {
            clock.set(start + at);
            places.sample(start + at, running);
            places.admit(start + at, running, 1 << 30)
        };
        // Learned after a minute; the place opens a minute after the last reason went.
        for at in (0..120).step_by(2).map(f64::from) {
            assert!(!admits(&mut places, at, &[]), "{at}");
        }
        assert!(admits(&mut places, 122.0, &[]));
        let learned = places.learned(start + 122.0).expect("something to store");
        assert_eq!(learned[10][0], json!([30_000_000, 0, 0]));
        assert_eq!(places.learned(start + 1000.0), None, "nothing new");

        // A later manager starts with it, also in an hour that has no value of its own.
        let mut measure = || Some(Point::Mac(swapping(clock.get())));
        let mut places = Places::new(&mut measure, Mode::Max);
        places.learn_swap(learned);
        assert!(admits(&mut places, 3.0 * 3600.0, &[]));
        // What the Mac swaps while a worker runs is not its own.
        for at in 0..100 {
            admits(&mut places, 4.0 * 3600.0 + f64::from(at) * 2.0, &[worker()]);
        }
        assert_eq!(places.learned(start + 5.0 * 3600.0), None);
    }

    #[test]
    fn what_the_mac_swaps_while_orch_works_without_a_worker_is_not_learned() {
        let start = day_start(1_800_000_000.0) + 10.0 * 3600.0;
        let clock = std::cell::Cell::new(start);
        let mut measure = || Some(Point::Mac(swapping(clock.get())));
        let mut places = Places::new(&mut measure, Mode::Max);
        places.learn_swap(Value::Null);
        let mut learned = |at: i32, busy: bool| {
            let now = start + f64::from(at);
            clock.set(now);
            if busy {
                places.not_quiet();
            }
            places.sample(now, &[]);
            places.learned(now).is_some()
        };
        // A preparation that runs beside the manager, and the time right after it.
        assert!((0..200).step_by(2).all(|at| !learned(at, true)));
        assert!((200..250).step_by(2).all(|at| !learned(at, false)));
        // A check that keeps the manager from sampling, likewise.
        assert!((350..410).step_by(2).all(|at| !learned(at, false)));
        assert!(learned(410, false));
    }

    #[test]
    fn a_linux_machine_admits_by_its_own_rules() {
        let quiet = LinuxPoint {
            mem_available: Some(4 << 30),
            mem_total: Some(16 << 30),
            psi_mem_some: Some(0.0),
            psi_mem_full: Some(0.0),
            psi_cpu_some: Some(1.0),
            disk_free: Some(40 << 30),
            ..LinuxPoint::default()
        };
        let admits = |point: LinuxPoint, peak: i64| {
            // The clock of the measurement may run ahead of the manager's.
            let mut measure = || {
                Some(Point::Linux(LinuxPoint {
                    ts: 101.0,
                    ..point.clone()
                }))
            };
            let mut places = Places::new(&mut measure, Mode::Max);
            places.sample(100.0, &[]);
            let admitted = places.admit(100.0, &[], peak);
            (
                admitted,
                places.blocked_reasons().to_vec(),
                places.low_disk(),
            )
        };
        assert_eq!(admits(quiet.clone(), 3 << 30), (true, vec![], false));
        // 3 % of 16 GiB is less than the half GiB that always stays free.
        let short = vec!["insufficient memory headroom"];
        assert_eq!(admits(quiet.clone(), (7 << 29) + 1), (false, short, false));
        for (point, why, low_disk) in [
            (
                LinuxPoint {
                    mem_available: None,
                    ..quiet.clone()
                },
                "no measurement available",
                false,
            ),
            (
                LinuxPoint {
                    psi_mem_some: Some(5.0),
                    ..quiet.clone()
                },
                "memory pressure",
                false,
            ),
            (
                LinuxPoint {
                    psi_cpu_some: Some(20.0),
                    ..quiet.clone()
                },
                "CPU busy",
                false,
            ),
            (
                LinuxPoint {
                    disk_free: Some(9 << 30),
                    ..quiet.clone()
                },
                "free disk below the floor",
                true,
            ),
        ] {
            assert_eq!(
                admits(point, 1 << 30),
                (false, vec![why], low_disk),
                "{why}"
            );
        }
    }

    #[test]
    fn the_row_of_the_machine_changes_when_a_person_would_see_it() {
        let mac = std::cell::RefCell::new(Some(MacPoint {
            h: 5 << 30,
            pressure: "normal".into(),
            disk_free: Some(120 << 30),
            ..MacPoint::default()
        }));
        let clock = std::cell::Cell::new(100.0);
        let mut measure = || {
            let mac = mac.borrow().clone();
            mac.map(|p| {
                Point::Mac(MacPoint {
                    ts: clock.get(),
                    ..p
                })
            })
        };
        let mut places = Places::new(&mut measure, Mode::Max);
        assert_eq!(places.row(100.0), None);
        let mut row = |after: f64, change: &dyn Fn(&mut MacPoint), ask: i64| {
            if let Some(point) = mac.borrow_mut().as_mut() {
                change(point);
            }
            clock.set(clock.get() + after);
            let now = clock.get();
            places.sample(now, &[]);
            if ask > 0 {
                places.admit(now, &[], ask);
            }
            let row = places.row(now).expect("no row").clone();
            (
                row.free_gib,
                row.pressure,
                row.blocked_reason.map(|r| r.key),
            )
        };
        let normal = Some("normal".to_owned());
        assert_eq!(row(0.0, &|_| (), 0), (Some(5.0), normal.clone(), None));
        // Little, or too soon after the last change.
        let little = &|p: &mut MacPoint| p.h -= 200 << 20;
        assert_eq!(row(310.0, little, 0).0, Some(5.0));
        let more = &|p: &mut MacPoint| p.h = 4 << 30;
        assert_eq!(row(2.0, more, 0).0, Some(4.0));
        assert_eq!(row(2.0, &|p| p.h = 6 << 30, 0).0, Some(4.0));
        assert_eq!(row(290.0, &|_| (), 0).0, Some(4.0));
        assert_eq!(row(10.0, &|_| (), 0).0, Some(6.0));
        // A worker that does not fit shows at once, for as long as one waits. What is free now
        // would do for one more, so a number of workers in the settings lets it in.
        let short = Some(MessageKey::PlaceBlockedMemoryGrowth);
        assert_eq!(row(2.0, &|_| (), 20 << 30).2, short);
        assert_eq!(row(60.0, &|_| (), 0).2, short);
        assert_eq!(row(40.0, &|_| (), 0).2, None);
        // No number does with a busy CPU as well.
        let busy = |load| move |p: &mut MacPoint| (p.load1, p.ncpu) = (Some(load), Some(8));
        let full = Some(MessageKey::PlaceBlockedMemory);
        assert_eq!(row(2.0, &busy(16.0), 20 << 30).2, full);
        assert_eq!(row(100.0, &busy(1.0), 0).2, None);
        // What closes admission needs no worker that asks.
        let disk = Some(MessageKey::PlaceBlockedDisk);
        assert_eq!(row(2.0, &|p| p.disk_free = Some(1 << 30), 0).2, disk);
    }

    #[test]
    fn a_machine_that_is_not_measured_says_so() {
        let mut measure = || None;
        let mut places = Places::new(&mut measure, Mode::Max);
        places.sample(100.0, &[]);
        let row = places.row(100.0).expect("no row");
        assert_eq!((row.free_gib, row.pressure.as_deref()), (None, None));
        let key = row.blocked_reason.as_ref().map(|r| r.key);
        assert_eq!(key, Some(MessageKey::PlaceBlockedStaleSample));
    }

    #[test]
    fn linux_pressure_has_the_levels_of_admission() {
        let level = |some, full| {
            linux_pressure(&LinuxPoint {
                psi_mem_some: some,
                psi_mem_full: full,
                ..LinuxPoint::default()
            })
        };
        assert_eq!(level(None, None), None);
        assert_eq!(level(Some(4.9), None), Some("normal"));
        assert_eq!(level(Some(5.0), Some(0.0)), Some("warn"));
        assert_eq!(level(Some(1.0), Some(0.5)), Some("warn"));
        assert_eq!(level(Some(9.0), Some(5.0)), Some("critical"));
    }

    #[test]
    fn cards_refused_for_different_reasons_are_reported_once_each_until_a_start() -> Test {
        let tmp = tempfile::tempdir()?;
        let mut db = orch_store::open(registered(tmp.path())?.db())?;
        let (small, large) = (1 << 30, 3 << 30);
        // A busy CPU refuses both cards, and only the large one lacks memory too.
        let mut measure = || {
            Some(Point::Mac(MacPoint {
                ts: 1.0,
                h: Mode::Max.reserve() + (2 << 30),
                pressure: "normal".into(),
                disk_free: Some(120 << 30),
                load1: Some(16.0),
                ncpu: Some(8),
                ..MacPoint::default()
            }))
        };
        let mut places = Places::new(&mut measure, Mode::Max);
        let running = Reservation {
            attempt_id: "A00001".into(),
            expected_peak: 0,
            current: 0,
            memory_max: None,
        };
        places.sample(1.0, &[running]);
        let ids = ["C00002", "C00003", "C00004"];
        // Asks for the last cards, one for each peak.
        let mut round = |places: &mut Places<'_>, peaks: &[i64]| -> Test<i64> {
            for (card, &peak) in ids[3 - peaks.len()..].iter().zip(peaks) {
                let (allowed, _) = places.check(&mut db, 1.0, card, peak, peak)?;
                assert!(!allowed);
            }
            let count = "SELECT count(*) FROM events WHERE kind = 'admission_blocked'";
            Ok(db.query_row(count, [], |r| r.get(0))?)
        };
        for _ in 0..3 {
            assert_eq!(round(&mut places, &[large, small, small])?, 2);
        }
        assert_eq!(places.blocked_reasons(), ["CPU busy"]);
        places.started("A00002", 1.0);
        places.gate.record_ended("A00002");
        assert_eq!(round(&mut places, &[large, small, small])?, 4);

        // The newest report, the CPU alone, is still true of the last card, then of none.
        assert_eq!(round(&mut places, &[large, large, small])?, 4);
        for _ in 0..2 {
            assert_eq!(round(&mut places, &[large; 3])?, 5);
        }
        // What was told of a card that is held now says nothing about the others.
        assert_eq!(round(&mut places, &[large, small, small])?, 6);
        let cards = [CardState::Held, CardState::Ready, CardState::Judging];
        let cards: Vec<_> = (ids.into_iter().zip(cards))
            .map(|(id, state)| {
                let spec = CardSpec::new(id, CardKind::Chore, "T", "I");
                Card::new(id, "G1", "R1", "L1", spec, state)
            })
            .collect();
        places.keep_waiting(&cards);
        assert_eq!(round(&mut places, &[small, large])?, 7);

        // A check that waits beside a worker asks at every step.
        let mut checking = cards;
        for state in [CardState::Checking, CardState::RedCheck, CardState::Queued] {
            checking.iter_mut().for_each(|card| card.state = state);
            places.keep_waiting(&checking);
            assert_eq!(round(&mut places, &[small, large])?, 7, "{state:?}");
        }
        Ok(())
    }
}
