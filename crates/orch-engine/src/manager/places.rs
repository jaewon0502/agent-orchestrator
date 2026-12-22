//! Sampling and admission for the single local R1 place (§17.2–17.5).
//! The resident supervisor supplies outstanding reservations on each tick.

use orch_store::write;
use serde_json::json;

use super::engine::{Engine, Result, event};
use crate::admission::{
    self, AdmissionGate, MAC_PERIOD_S, MacPoint, Mode, NEW_WORKER_PROCS, NO_BASELINE, Point,
    Reservation, ShedController, ShedState, Why,
};
use crate::events::Level;

pub struct Places<'a> {
    measure: &'a mut dyn FnMut() -> Option<MacPoint>,
    ctl: ShedController,
    pub gate: AdmissionGate,
    pub mac_enabled: bool,
    pub vm_size: i64,
    sampled_at: Option<f64>,
    point: Option<MacPoint>,
    state: Option<ShedState>,
    blocked: Vec<&'static str>,
    reported: Vec<&'static str>,
    reservations: Vec<Reservation>,
}

impl<'a> Places<'a> {
    /// An unavailable or failed measurement must be returned as None.
    pub fn new(measure: &'a mut dyn FnMut() -> Option<MacPoint>, mode: Mode) -> Self {
        Self {
            measure,
            ctl: ShedController::new("mac", mode, NO_BASELINE, None),
            gate: AdmissionGate::new(),
            mac_enabled: true,
            vm_size: 0,
            sampled_at: None,
            point: None,
            state: None,
            blocked: Vec::new(),
            reported: Vec::new(),
            reservations: Vec::new(),
        }
    }

    pub fn set_mode(&mut self, mode: Mode) {
        self.ctl.mode = mode;
    }

    #[must_use]
    pub fn due(&self, now: f64) -> bool {
        self.sampled_at
            .is_none_or(|last| now - last >= MAC_PERIOD_S)
            || self.state.is_none()
    }

    pub fn sample(&mut self, now: f64, reservations: &[Reservation]) -> Option<&ShedState> {
        reservations.clone_into(&mut self.reservations);
        if self.due(now) {
            self.sampled_at = Some(now);
            self.point = (self.measure)();
            self.state = if let Some(point) = &mut self.point {
                if point.ts > now {
                    point.ts = now;
                }
                Some(
                    self.ctl
                        .update(Point::Mac(point.clone()), now, reservations),
                )
            } else {
                self.ctl.on_missing(now)
            };
        }
        self.state.as_ref()
    }

    pub fn record_shed(&mut self, now: f64) {
        self.ctl.record_shed(now);
        if let Some(state) = &mut self.state {
            state.shed_now = false;
        }
    }

    #[must_use]
    pub fn blocked_reasons(&self) -> &[&'static str] {
        &self.blocked
    }

    /// Forget the last refusal, so that a refusal seen afterwards is a new one.
    pub(super) fn clear_blocked(&mut self) {
        self.blocked.clear();
    }

    pub fn admit(&mut self, now: f64, reservations: &[Reservation], new_peak: i64) -> bool {
        self.blocked.clear();
        if !self.mac_enabled {
            self.blocked.push("Mac workers are disabled");
        } else if let (Some(state), Some(point)) = (&self.state, &self.point) {
            if state.admit_stopped {
                self.blocked.extend(state.reasons.iter().map(reason));
                if self.blocked.is_empty() {
                    self.blocked.push("memory pressure");
                }
            } else if self.gate.may_decide(now) {
                let held = admission::readmit_held_back(state, reservations, new_peak)
                    + admission::mac_vm_held_back(point, self.vm_size);
                let decision = admission::decide_mac(
                    &self.ctl.mac_window(),
                    reservations,
                    new_peak,
                    self.ctl.mode,
                    now,
                    held,
                    &self.ctl.baseline,
                    NEW_WORKER_PROCS,
                );
                self.blocked.extend(decision.reasons.iter().map(reason));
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
}

const LOW_DISK: &str = "free disk below the floor";

// Stable descriptions suppress duplicate board events as measurements fluctuate.
pub(super) fn reason(why: &Why) -> &'static str {
    match why {
        Why::NoSample => "no measurement available",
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

    pub(super) fn may_start_worker(&mut self, peak: i64) -> Result<bool> {
        let now = self.now();
        let limits: &mut dyn Admission = match (&mut self.places, &mut self.admission) {
            (Some(p), _) => p,
            (_, Some(p)) => *p,
            _ => return Ok(true),
        };
        let (allowed, low_disk) = limits.check(self.conn, now, peak)?;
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
        peak: i64,
    ) -> Result<(bool, bool)>;
}

impl Admission for Places<'_> {
    fn check(
        &mut self,
        conn: &mut orch_store::Connection,
        now: f64,
        peak: i64,
    ) -> Result<(bool, bool)> {
        let reservations = std::mem::take(&mut self.reservations);
        let allowed = self.admit(now, &reservations, peak);
        self.reservations = reservations;
        if allowed {
            self.reported.clear();
            return Ok((true, false));
        }
        if self.blocked != self.reported {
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
            self.reported.clone_from(&self.blocked);
        }
        Ok((false, self.blocked.contains(&LOW_DISK)))
    }
}
