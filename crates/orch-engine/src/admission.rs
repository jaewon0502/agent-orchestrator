//! Admission and shedding per place (DESIGN §17.3, §17.5), ported from
//! `src/orch/admission.py`.
//!
//! Pure decisions over a window of recent measurement points and the running workers'
//! reservations; the clock is always passed in. No worker count is fixed here (§7.4): a
//! place takes one more worker when every check passes, and [`AdmissionGate`] paces the
//! decisions. A number the person set is the manager's to keep ([`ShedController::forecast`]).
//!
//! Inputs are small point records ([`MacPoint`], [`LinuxPoint`]) so tests can feed numbers
//! directly. Memory sizes are bytes, rates bytes per second, swap growth bytes per minute,
//! PSI percent.
//!
//! Planned differences from the reference (R5): reasons are [`Why`] values, not Korean
//! text, and a decision's numbers are typed [`Num`] values in insertion order. Converting
//! the P0 samples (`mac_point`, `linux_point`) waits for the measurement port (S4).

use std::collections::{HashMap, VecDeque};

use orch_contract::shared::CardKind;
use serde_json::{Value, json};

use crate::pystr::py_fsum;

pub const GIB: i64 = 1 << 30;
/// §17.3 writes priors as GB and the swap start values as MB.
pub const GB: i64 = 1_000_000_000;
pub const MB: i64 = 1_000_000;

/// §17.3 mode. `Max` ("memory to the limit") is the default.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    #[default]
    Max,
    Normal,
}

impl Mode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Max => "max",
            Self::Normal => "normal",
        }
    }

    /// The reserve kept free in this mode.
    #[must_use]
    pub fn reserve(self) -> i64 {
        match self {
            Self::Max => GIB / 2,
            Self::Normal => GIB,
        }
    }

    /// Pressure levels that admit: max mode also at warn (macOS stays at warn a long time).
    #[must_use]
    pub fn admits_pressure(self, level: &str) -> bool {
        match self {
            Self::Max => matches!(level, "normal" | "warn"),
            Self::Normal => level == "normal",
        }
    }
}

/// Swap in/out rate start value, above the baseline.
pub const SWAP_RATE_ADMIT_BPS: f64 = 2.0 * MB as f64;
/// Swap usage growth start value, above the baseline.
pub const SWAP_GROWTH_ADMIT_PER_MIN: f64 = 50.0 * MB as f64;

// §17.3 physical floors (all modes).
pub const COMPRESSOR_ADMIT_STOP: f64 = 0.7;
pub const COMPRESSOR_SHED: f64 = 0.85;
pub const MAC_DISK_FLOOR: i64 = 16 * GIB;
pub const DISK_SWAP_GROWTH_FACTOR: i64 = 2;
pub const SWAP_GROWTH_LOOKBACK_S: f64 = 3600.0;

// §17.3 CPU and process count.
pub const LOAD_PER_CPU_ADMIT: f64 = 1.5;
pub const PROC_LIMIT_SHARE: f64 = 0.8;
/// P1a default: expected process growth of one new worker.
pub const NEW_WORKER_PROCS: i64 = 64;

// §17.2 decision window and staleness.
pub const H_WINDOW_S: f64 = 180.0;
pub const H_PERCENTILE: f64 = 10.0;
pub const RATE_WINDOW_S: f64 = 30.0;
pub const STALE_PERIODS: f64 = 3.0;
pub const MAC_PERIOD_S: f64 = 2.0;
pub const LINUX_LOCAL_PERIOD_S: f64 = 2.0;
pub const LINUX_REMOTE_PERIOD_S: f64 = 5.0;

// §17.3 Linux.
pub const LINUX_RESERVE_MIN: i64 = GIB / 2;
pub const LINUX_RESERVE_RAM_SHARE: f64 = 0.03;
pub const LINUX_DISK_FLOOR: i64 = 10 * GIB;
pub const NEW_WORKER_DISK_PRIOR: i64 = 5 * GIB;
pub const NEW_WORKER_CPU_PRIOR: f64 = 1.0;
pub const CGROUP_HIGH_LOOKBACK_S: f64 = 60.0;
/// Linux PSI limits, from `orch.measure.linux`.
pub const PSI_MEMORY_SOME_ADMIT: f64 = 5.0;
pub const PSI_MEMORY_FULL_ADMIT: f64 = 0.5;
pub const PSI_MEMORY_FULL_SHED: f64 = 5.0;
pub const PSI_CPU_SOME_ADMIT: f64 = 20.0;

// §17.3 expected peak.
pub const LEARN_MIN_SAMPLES: usize = 20;
pub const LEARN_PERCENTILE: f64 = 90.0;
pub const LEARN_MARGIN: f64 = 1.2;
/// Priors before 20 measured runs: headless CLI per harness; an unknown harness gets
/// the headless Claude prior.
pub const PRIOR_HEADLESS_BYTES: &[(&str, i64)] = &[("claude", GIB), ("agy", GIB)];
pub const PRIOR_UNKNOWN_HARNESS: i64 = GIB;
pub const PRIOR_TEST_EXTRA: i64 = GB / 2;
pub const PRIOR_BUILD_EXTRA: i64 = GB;

// §17.3 pacing between admissions.
pub const STABLE_S: f64 = 30.0;
pub const MAX_WAIT_S: f64 = 120.0;

// §17.5 shedding.
pub const STAGE2_HOLD_S: f64 = 180.0;
pub const SWAPIN_SHED_OVER_BASELINE_BPS: f64 = 20.0 * MB as f64;
pub const SWAPIN_SHED_HOLD_S: f64 = 60.0;
pub const PSI_FULL_SHED_HOLD_S: f64 = 30.0;
pub const OOM_STAGE3_HOLD_S: f64 = 20.0;
pub const SHED_INTERVAL_S: f64 = 20.0;
pub const READMIT_CLEAR_S: f64 = 60.0;
pub const SHED_REST_S: [f64; 3] = [300.0, 600.0, 1200.0];
pub const SHED_REST_RESET_S: f64 = 3600.0;
pub const READMIT_GAP_WORKERS: i64 = 2;
pub const MISSING_STAGE3_HOLD_S: f64 = 120.0;

fn pressure_rank(level: &str) -> Option<u8> {
    match level {
        "normal" => Some(0),
        "warn" => Some(1),
        "critical" => Some(2),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Input points

/// One Mac measurement as admission sees it (§17.2). `None`: not measured.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct MacPoint {
    pub ts: f64,
    /// Headroom H.
    pub h: i64,
    /// "normal", "warn", "critical" or anything else (unknown).
    pub pressure: String,
    pub swapin_bps: Option<f64>,
    pub swapout_bps: Option<f64>,
    pub swap_used: Option<i64>,
    pub swap_growth_per_min: Option<f64>,
    pub compressor_ratio: Option<f64>,
    pub disk_free: Option<i64>,
    pub load1: Option<f64>,
    pub ncpu: Option<i64>,
    pub user_procs: Option<i64>,
    pub proc_limit: Option<i64>,
    /// A Mac-hosted VM process is running (§17.4); `None` when ps was not read.
    pub vm_running: Option<bool>,
    /// Summed footprint of the VM processes: what the VMs touched so far.
    pub vm_footprint: Option<i64>,
}

/// One Linux measurement as admission sees it (§17.2). `None`: not measured.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct LinuxPoint {
    pub ts: f64,
    /// cgroup-based inside a container.
    pub mem_available: Option<i64>,
    pub mem_total: Option<i64>,
    /// 0 or `None`: treated as no swap.
    pub swap_total: Option<i64>,
    pub psi_mem_some: Option<f64>,
    pub psi_mem_full: Option<f64>,
    pub psi_cpu_some: Option<f64>,
    pub disk_free: Option<i64>,
    /// Cumulative host counter.
    pub oom_kill: Option<i64>,
    /// Worker cgroups' `memory.events` high rise since the previous point.
    pub cgroup_high_increase: i64,
    pub load1: Option<f64>,
    pub ncpu: Option<i64>,
    pub user_procs: Option<i64>,
    pub proc_limit: Option<i64>,
}

/// A point of either kind; one place always feeds the same kind.
#[derive(Clone, Debug, PartialEq)]
pub enum Point {
    Mac(MacPoint),
    Linux(LinuxPoint),
}

impl Point {
    #[must_use]
    pub fn ts(&self) -> f64 {
        match self {
            Self::Mac(p) => p.ts,
            Self::Linux(p) => p.ts,
        }
    }

    /// A clock that ran ahead does not put a point in the future.
    pub fn not_after(&mut self, now: f64) {
        let ts = match self {
            Self::Mac(p) => &mut p.ts,
            Self::Linux(p) => &mut p.ts,
        };
        *ts = ts.min(now);
    }

    /// §17.3: the load is past the one that stops admission.
    #[must_use]
    pub fn cpu_busy(&self) -> bool {
        let (load1, ncpu, ..) = self.cpu();
        load_per_cpu(load1, ncpu, 0.0).is_some_and(|load| load >= LOAD_PER_CPU_ADMIT)
    }

    fn cpu(&self) -> (Option<f64>, Option<i64>, Option<i64>, Option<i64>) {
        match self {
            Self::Mac(p) => (p.load1, p.ncpu, p.user_procs, p.proc_limit),
            Self::Linux(p) => (p.load1, p.ncpu, p.user_procs, p.proc_limit),
        }
    }
}

trait Stamped {
    fn ts(&self) -> f64;
}

impl Stamped for MacPoint {
    fn ts(&self) -> f64 {
        self.ts
    }
}

impl Stamped for LinuxPoint {
    fn ts(&self) -> f64 {
        self.ts
    }
}

/// §17.4: while a Mac VM process runs, hold back (configured size - touched). `vm_size`
/// is the configured memory of the Mac-hosted VMs the orchestrator uses (0: none).
#[must_use]
pub fn mac_vm_held_back(point: &MacPoint, vm_size: i64) -> i64 {
    if vm_size <= 0 || point.vm_running != Some(true) {
        return 0;
    }
    (vm_size - point.vm_footprint.unwrap_or(0)).max(0)
}

/// Swap activity without orchestrator workers (§17.2). Zeros until learned.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct SwapBaseline {
    pub swapin_bps: f64,
    pub swapout_bps: f64,
    pub growth_per_min: f64,
}

pub const NO_BASELINE: SwapBaseline = SwapBaseline {
    swapin_bps: 0.0,
    swapout_bps: 0.0,
    growth_per_min: 0.0,
};

/// What the Mac swaps while no worker of the orchestrator runs, learned for each hour of the
/// day (§17.2): the person's own apps may swap already.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SwapHours([Option<(SwapBaseline, u32)>; 24]);

/// Points that weigh in one hour's mean: about ten minutes, so that a new habit counts soon.
const SWAP_LEARN_POINTS: u32 = 300;

impl SwapHours {
    /// Take in a point measured at `hour` without a worker. One without rates says nothing.
    pub fn learn(&mut self, hour: usize, point: &MacPoint) {
        let (Some(swapin), Some(swapout)) = (point.swapin_bps, point.swapout_bps) else {
            return;
        };
        let (mean, n) = self.0[hour % 24].get_or_insert_default();
        *n = (*n + 1).min(SWAP_LEARN_POINTS);
        let near = |old: f64, new: f64| old + (new - old) / f64::from(*n);
        mean.swapin_bps = near(mean.swapin_bps, swapin);
        mean.swapout_bps = near(mean.swapout_bps, swapout);
        let growth = point.swap_growth_per_min.unwrap_or(0.0).max(0.0);
        mean.growth_per_min = near(mean.growth_per_min, growth);
    }

    /// The value of `hour`, or of the last hour before it that has one.
    #[must_use]
    pub fn at(&self, hour: usize) -> SwapBaseline {
        (0..24)
            .find_map(|back| self.0[(hour % 24 + 24 - back) % 24])
            .map_or(NO_BASELINE, |(mean, _)| mean)
    }

    /// As it is stored: per hour the three rates in whole numbers and the weight, or null.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let hour = |known: &Option<(SwapBaseline, u32)>| {
            known.map(|(b, n)| {
                let rates = [b.swapin_bps, b.swapout_bps, b.growth_per_min];
                json!([rates.map(|r| r.round() as i64), n])
            })
        };
        self.0.iter().map(hour).collect()
    }

    /// What [`Self::to_json`] gave; an hour that does not read is one not learned yet.
    #[must_use]
    pub fn from_json(stored: &Value) -> Self {
        let mut hours = Self::default();
        for (hour, stored) in hours
            .0
            .iter_mut()
            .zip(stored.as_array().into_iter().flatten())
        {
            let rate = |i: usize| stored[0][i].as_f64().filter(|r| *r >= 0.0);
            let n = stored[1].as_u64().and_then(|n| u32::try_from(n).ok());
            *hour = match (rate(0), rate(1), rate(2), n) {
                (Some(swapin_bps), Some(swapout_bps), Some(growth_per_min), Some(n)) => {
                    let mean = SwapBaseline {
                        swapin_bps,
                        swapout_bps,
                        growth_per_min,
                    };
                    Some((mean, n))
                }
                _ => None,
            };
        }
        hours
    }
}

// ---------------------------------------------------------------------------
// Reservations

/// A running worker's memory claim (§17.3). Released only when the attempt ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reservation {
    pub attempt_id: String,
    pub expected_peak: i64,
    /// `phys_footprint` on macOS, cgroup `memory.current` on Linux.
    pub current: i64,
    /// Linux cgroup `MemoryMax`.
    pub memory_max: Option<i64>,
}

impl Reservation {
    /// The part of the peak not grown into yet.
    #[must_use]
    pub fn unreserved(&self) -> i64 {
        (self.expected_peak - self.current).max(0)
    }
}

#[must_use]
pub fn unreserved_total(reservations: &[Reservation]) -> i64 {
    reservations.iter().map(Reservation::unreserved).sum()
}

/// Nearest-rank percentile; `None` for no values.
#[must_use]
pub fn percentile<T: Copy + PartialOrd>(values: &[T], p: f64) -> Option<T> {
    let mut vals = values.to_vec();
    if vals.is_empty() {
        return None;
    }
    vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let rank = (p / 100.0 * vals.len() as f64).ceil() as i64 - 1;
    let k = usize::try_from(rank.max(0)).unwrap_or(0);
    Some(vals[k.min(vals.len() - 1)])
}

/// Expected peak before 20 measured runs (§17.3 table). When not given: build and chore
/// cards run tests and build, test cards run tests, plan cards do neither.
#[must_use]
pub fn prior_peak(
    harness: &str,
    card_kind: CardKind,
    runs_tests: Option<bool>,
    builds: Option<bool>,
) -> i64 {
    let runs_tests = runs_tests.unwrap_or(matches!(
        card_kind,
        CardKind::Build | CardKind::Test | CardKind::Chore
    ));
    let builds = builds.unwrap_or(matches!(card_kind, CardKind::Build | CardKind::Chore));
    let mut peak = PRIOR_HEADLESS_BYTES
        .iter()
        .find(|(h, _)| *h == harness)
        .map_or(PRIOR_UNKNOWN_HARNESS, |(_, b)| *b);
    if runs_tests {
        peak += PRIOR_TEST_EXTRA;
    }
    if builds {
        peak += PRIOR_BUILD_EXTRA;
    }
    peak
}

/// §17.3: p90 of measured peaks + 20 % once 20 runs exist, else the prior. On the Mac,
/// `h_drops` (the falls of the 10th-percentile H right after admission) win when larger,
/// once 20 exist too.
#[must_use]
pub fn expected_peak(observed_peaks: &[i64], prior: i64, h_drops: &[i64]) -> i64 {
    let mut peak = prior;
    if observed_peaks.len() >= LEARN_MIN_SAMPLES
        && let Some(p) = percentile(observed_peaks, LEARN_PERCENTILE)
    {
        peak = (p as f64 * LEARN_MARGIN) as i64;
    }
    if h_drops.len() >= LEARN_MIN_SAMPLES
        && let Some(p) = percentile(h_drops, LEARN_PERCENTILE)
    {
        peak = peak.max(p);
    }
    peak
}

// ---------------------------------------------------------------------------
// Decisions

/// Why a place does not admit, or what keeps it from admitting again.
#[derive(Clone, Debug, PartialEq)]
pub enum Why {
    NoSample,
    Stale {
        age_s: f64,
    },
    MemoryShort {
        margin: i64,
        reserve: i64,
    },
    PressureCritical,
    PressureUnknown,
    /// Warn in normal mode, which admits only at normal.
    PressureWarn,
    SwapInFast {
        bps: f64,
    },
    SwapOutFast {
        bps: f64,
    },
    SwapGrowth {
        per_min: f64,
    },
    Compressor {
        ratio: f64,
        limit: f64,
    },
    MacDiskShort {
        free: i64,
        floor: i64,
    },
    CpuBusy {
        per_cpu: f64,
    },
    ProcsNearLimit {
        procs: i64,
        new: i64,
        limit: i64,
    },
    MemAvailableUnread,
    PsiMemSome {
        pct: f64,
    },
    PsiMemFull {
        pct: f64,
    },
    /// A worker hit `memory.high` on a place without swap.
    CgroupHigh,
    LinuxDiskShort {
        left: i64,
    },
    PsiCpuSome {
        pct: f64,
    },
    /// Swap-in above the baseline held past [`SWAPIN_SHED_HOLD_S`].
    SwapInHeld,
    /// PSI memory full held past [`PSI_FULL_SHED_HOLD_S`].
    PsiFullHeld,
    Oom,
    /// Pressure cleared this long ago; re-admission waits for [`READMIT_CLEAR_S`].
    Clearing {
        since_s: f64,
    },
    /// Resting after a shed, this many minutes left (rounded up).
    Resting {
        minutes: i64,
    },
    /// The sampler failed right after a stage-3 point: shedding goes on.
    MissingStage3,
}

/// A number shown with a decision, as the reference's dict holds it.
#[derive(Clone, Debug, PartialEq)]
pub enum Num {
    None,
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(String),
}

impl From<i64> for Num {
    fn from(v: i64) -> Self {
        Self::Int(v)
    }
}

impl From<f64> for Num {
    fn from(v: f64) -> Self {
        Self::Float(v)
    }
}

impl From<bool> for Num {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}

impl From<Option<i64>> for Num {
    fn from(v: Option<i64>) -> Self {
        v.map_or(Self::None, Self::Int)
    }
}

impl From<Option<f64>> for Num {
    fn from(v: Option<f64>) -> Self {
        v.map_or(Self::None, Self::Float)
    }
}

/// The numbers behind a decision, in insertion order (a key set twice keeps its place).
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Numbers(pub Vec<(&'static str, Num)>);

impl Numbers {
    fn set(&mut self, key: &'static str, v: impl Into<Num>) {
        let v = v.into();
        if let Some(slot) = self.0.iter_mut().find(|(k, _)| *k == key) {
            slot.1 = v;
        } else {
            self.0.push((key, v));
        }
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Num> {
        self.0.iter().find(|(k, _)| *k == key).map(|(_, v)| v)
    }

    fn int(&self, key: &str) -> Option<i64> {
        match self.get(key) {
            Some(Num::Int(v)) => Some(*v),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Decision {
    pub admit: bool,
    /// Why not (empty when admitted).
    pub reasons: Vec<Why>,
    pub numbers: Numbers,
}

fn within<P: Stamped>(points: &[P], start: f64, now: f64) -> impl Iterator<Item = &P> {
    points
        .iter()
        .filter(move |p| start <= p.ts() && p.ts() <= now)
}

/// The mean of the measured values, summed as Python's `sum` does.
fn mean(values: impl Iterator<Item = Option<f64>>) -> Option<f64> {
    let vals: Vec<f64> = values.flatten().collect();
    if vals.is_empty() {
        None
    } else {
        Some(py_fsum(vals.iter().copied()) / vals.len() as f64)
    }
}

/// The newest point at or before `now`; the first of equals.
fn latest<P: Stamped>(points: &[P], now: f64) -> Option<&P> {
    let mut best: Option<&P> = None;
    for p in points.iter().filter(|p| p.ts() <= now) {
        if best.is_none_or(|b| p.ts() > b.ts()) {
            best = Some(p);
        }
    }
    best
}

fn stale<P: Stamped>(
    latest: Option<&P>,
    now: f64,
    period_s: f64,
    nums: &mut Numbers,
) -> Option<Decision> {
    let Some(latest) = latest else {
        return Some(Decision {
            admit: false,
            reasons: vec![Why::NoSample],
            numbers: nums.clone(),
        });
    };
    let age = now - latest.ts();
    nums.set("sample_age_s", age);
    if age > STALE_PERIODS * period_s {
        return Some(Decision {
            admit: false,
            reasons: vec![Why::Stale { age_s: age }],
            numbers: nums.clone(),
        });
    }
    None
}

/// The 1-minute load of one core with `more` added, where it was measured.
fn load_per_cpu(load1: Option<f64>, ncpu: Option<i64>, more: f64) -> Option<f64> {
    let ncpu = ncpu.filter(|n| *n != 0)?;
    Some((load1? + more) / ncpu as f64)
}

fn check_cpu_procs(
    latest: &Point,
    reasons: &mut Vec<Why>,
    nums: &mut Numbers,
    new_cpu: f64,
    new_procs: i64,
) {
    let (load1, ncpu, user_procs, proc_limit) = latest.cpu();
    if let Some(per_cpu) = load_per_cpu(load1, ncpu, new_cpu) {
        nums.set("load_per_cpu", per_cpu);
        if per_cpu >= LOAD_PER_CPU_ADMIT {
            reasons.push(Why::CpuBusy { per_cpu });
        }
    }
    if let (Some(procs), Some(limit)) = (user_procs, proc_limit)
        && limit != 0
    {
        nums.set("user_procs", procs);
        nums.set("proc_limit", limit);
        if (procs + new_procs) as f64 >= PROC_LIMIT_SHARE * limit as f64 {
            reasons.push(Why::ProcsNearLimit {
                procs,
                new: new_procs,
                limit,
            });
        }
    }
}

/// The new worker's demands; all zero for the §17.5 stage-1 test.
#[derive(Clone, Copy, Debug)]
struct Ask {
    new_peak: i64,
    held_back: i64,
    new_disk: i64,
    new_cpu: f64,
    new_procs: i64,
    /// `false` is the stage-1 test: memory, mode and floors only.
    full: bool,
}

fn evaluate_mac(
    window: &[MacPoint],
    reservations: &[Reservation],
    mode: Mode,
    now: f64,
    baseline: &SwapBaseline,
    ask: Ask,
) -> Decision {
    let mut nums = Numbers::default();
    nums.set("mode", Num::Str(mode.as_str().to_owned()));
    let latest = latest(window, now);
    if let Some(d) = stale(latest, now, MAC_PERIOD_S, &mut nums) {
        return d;
    }
    let Some(latest) = latest else {
        unreachable!("stale() returns a decision when there is no point")
    };
    let mut reasons = Vec::new();

    // Memory by reservation: p10 H - Σ unreserved - new peak >= reserve.
    let recent: Vec<i64> = within(window, now - H_WINDOW_S, now).map(|p| p.h).collect();
    let h10 = percentile(&recent, H_PERCENTILE).unwrap_or(latest.h);
    let unreserved = unreserved_total(reservations);
    let reserve = mode.reserve();
    let margin = h10 - unreserved - ask.new_peak - ask.held_back;
    nums.set("h_p10", h10);
    nums.set("unreserved", unreserved);
    nums.set("new_peak", ask.new_peak);
    nums.set("held_back", ask.held_back);
    nums.set("reserve", reserve);
    nums.set("margin", margin);
    if margin < reserve {
        reasons.push(Why::MemoryShort { margin, reserve });
    }

    // Pressure level (floor: never at critical).
    nums.set("pressure", Num::Str(latest.pressure.clone()));
    if latest.pressure == "critical" {
        reasons.push(Why::PressureCritical);
    } else if pressure_rank(&latest.pressure).is_none() {
        reasons.push(Why::PressureUnknown);
    } else if !mode.admits_pressure(&latest.pressure) {
        reasons.push(Why::PressureWarn);
    }

    // Swap activity above the baseline.
    let rate_pts: Vec<&MacPoint> = within(window, now - RATE_WINDOW_S, now).collect();
    let sin = mean(rate_pts.iter().map(|p| p.swapin_bps));
    let sout = mean(rate_pts.iter().map(|p| p.swapout_bps));
    let growth = mean(rate_pts.iter().map(|p| p.swap_growth_per_min));
    nums.set("swapin_bps", sin);
    nums.set("swapout_bps", sout);
    nums.set("swap_growth_per_min", growth);
    if let Some(v) = sin
        && v - baseline.swapin_bps > SWAP_RATE_ADMIT_BPS
    {
        reasons.push(Why::SwapInFast { bps: v });
    }
    if let Some(v) = sout
        && v - baseline.swapout_bps > SWAP_RATE_ADMIT_BPS
    {
        reasons.push(Why::SwapOutFast { bps: v });
    }
    if let Some(v) = growth
        && v - baseline.growth_per_min > SWAP_GROWTH_ADMIT_PER_MIN
    {
        reasons.push(Why::SwapGrowth { per_min: v });
    }

    // Physical floors.
    nums.set("compressor_ratio", latest.compressor_ratio);
    if let Some(r) = latest.compressor_ratio
        && r >= COMPRESSOR_ADMIT_STOP
    {
        reasons.push(Why::Compressor {
            ratio: r,
            limit: COMPRESSOR_ADMIT_STOP,
        });
    }
    let hour: Vec<i64> = within(window, now - SWAP_GROWTH_LOOKBACK_S, now)
        .filter_map(|p| p.swap_used)
        .collect();
    let growth_1h = match (latest.swap_used, hour.iter().min()) {
        (Some(used), Some(low)) => (used - low).max(0),
        _ => 0,
    };
    let disk_floor = MAC_DISK_FLOOR.max(DISK_SWAP_GROWTH_FACTOR * growth_1h);
    nums.set("disk_free", latest.disk_free);
    nums.set("disk_floor", disk_floor);
    nums.set("swap_growth_1h", growth_1h);
    if let Some(free) = latest.disk_free
        && free < disk_floor
    {
        reasons.push(Why::MacDiskShort {
            free,
            floor: disk_floor,
        });
    }

    if ask.full {
        // CPU: 1-minute load / cores < 1.5 on the Mac (no new-worker share there).
        check_cpu_procs(
            &Point::Mac(latest.clone()),
            &mut reasons,
            &mut nums,
            0.0,
            ask.new_procs,
        );
    }
    Decision {
        admit: reasons.is_empty(),
        reasons,
        numbers: nums,
    }
}

/// May this Mac start one more worker now (§17.3)?
///
/// `window`: the place's recent points, up to an hour. `held_back`: memory to keep aside
/// besides the reservations (the §17.5 re-admission gap and a running Mac VM's untouched
/// size). A missing measurement skips its check, except H and the pressure level; data
/// older than three periods blocks everything.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn decide_mac(
    window: &[MacPoint],
    reservations: &[Reservation],
    new_peak: i64,
    mode: Mode,
    now: f64,
    held_back: i64,
    baseline: &SwapBaseline,
    new_procs: i64,
) -> Decision {
    evaluate_mac(
        window,
        reservations,
        mode,
        now,
        baseline,
        Ask {
            new_peak,
            held_back,
            new_disk: 0,
            new_cpu: 0.0,
            new_procs,
            full: true,
        },
    )
}

fn linux_reserve(latest: &LinuxPoint, reservations: &[Reservation]) -> (i64, bool) {
    let mut reserve = LINUX_RESERVE_MIN;
    if let Some(total) = latest.mem_total
        && total != 0
    {
        reserve = reserve.max((LINUX_RESERVE_RAM_SHARE * total as f64) as i64);
    }
    let no_swap = latest.swap_total.unwrap_or(0) == 0;
    if no_swap {
        // Without swap the reserve covers the largest (MemoryMax - current) of a worker.
        for r in reservations {
            if let Some(max) = r.memory_max {
                reserve = reserve.max(max - r.current);
            }
        }
    }
    (reserve, no_swap)
}

fn evaluate_linux(
    window: &[LinuxPoint],
    reservations: &[Reservation],
    now: f64,
    period_s: f64,
    ask: Ask,
) -> Decision {
    let mut nums = Numbers::default();
    let latest = latest(window, now);
    if let Some(d) = stale(latest, now, period_s, &mut nums) {
        return d;
    }
    let Some(latest) = latest else {
        unreachable!("stale() returns a decision when there is no point")
    };
    let mut reasons = Vec::new();

    // Memory: MemAvailable - Σ unreserved - new >= max(0.5 GiB, 3 % RAM), from the
    // 10th percentile over the H window as on the Mac.
    let recent: Vec<i64> = within(window, now - H_WINDOW_S, now)
        .filter_map(|p| p.mem_available)
        .collect();
    let (reserve, no_swap) = linux_reserve(latest, reservations);
    nums.set("reserve", reserve);
    nums.set("no_swap", no_swap);
    nums.set("new_peak", ask.new_peak);
    nums.set("held_back", ask.held_back);
    match percentile(&recent, H_PERCENTILE) {
        None => reasons.push(Why::MemAvailableUnread),
        Some(avail10) => {
            let unreserved = unreserved_total(reservations);
            let margin = avail10 - unreserved - ask.new_peak - ask.held_back;
            nums.set("mem_available_p10", avail10);
            nums.set("unreserved", unreserved);
            nums.set("margin", margin);
            if margin < reserve {
                reasons.push(Why::MemoryShort { margin, reserve });
            }
        }
    }

    // PSI memory: some < 5 %, full < 0.5 %.
    nums.set("psi_mem_some", latest.psi_mem_some);
    nums.set("psi_mem_full", latest.psi_mem_full);
    if let Some(v) = latest.psi_mem_some
        && v >= PSI_MEMORY_SOME_ADMIT
    {
        reasons.push(Why::PsiMemSome { pct: v });
    }
    if let Some(v) = latest.psi_mem_full
        && v >= PSI_MEMORY_FULL_ADMIT
    {
        reasons.push(Why::PsiMemFull { pct: v });
    }

    // Swapless early stop: a worker cgroup hit memory.high.
    if no_swap {
        let highs: i64 = within(window, now - CGROUP_HIGH_LOOKBACK_S, now)
            .map(|p| p.cgroup_high_increase)
            .sum();
        nums.set("cgroup_high_recent", highs);
        if highs > 0 {
            reasons.push(Why::CgroupHigh);
        }
    }

    // Disk floor 10 GiB after the new attempt's prior disk use.
    let need_disk = if ask.full { ask.new_disk } else { 0 };
    nums.set("disk_free", latest.disk_free);
    nums.set("disk_floor", LINUX_DISK_FLOOR);
    nums.set("new_disk", need_disk);
    if let Some(free) = latest.disk_free
        && free - need_disk < LINUX_DISK_FLOOR
    {
        reasons.push(Why::LinuxDiskShort {
            left: free - need_disk,
        });
    }

    if ask.full {
        nums.set("psi_cpu_some", latest.psi_cpu_some);
        if let Some(v) = latest.psi_cpu_some
            && v >= PSI_CPU_SOME_ADMIT
        {
            reasons.push(Why::PsiCpuSome { pct: v });
        }
        // The CPU test adds the new worker's share on Linux.
        check_cpu_procs(
            &Point::Linux(latest.clone()),
            &mut reasons,
            &mut nums,
            ask.new_cpu,
            ask.new_procs,
        );
    }
    Decision {
        admit: reasons.is_empty(),
        reasons,
        numbers: nums,
    }
}

/// The new Linux worker's demands, with the reference's defaults.
#[derive(Clone, Copy, Debug)]
pub struct LinuxAsk {
    /// 2 s locally, 5 s on a remote VM (§17.2), for the staleness rule.
    pub period_s: f64,
    pub held_back: i64,
    pub new_disk: i64,
    pub new_cpu: f64,
    pub new_procs: i64,
}

impl Default for LinuxAsk {
    fn default() -> Self {
        Self {
            period_s: LINUX_LOCAL_PERIOD_S,
            held_back: 0,
            new_disk: NEW_WORKER_DISK_PRIOR,
            new_cpu: NEW_WORKER_CPU_PRIOR,
            new_procs: NEW_WORKER_PROCS,
        }
    }
}

/// May this Linux place start one more worker now (§17.3 Linux)? A missing measurement
/// skips its check, except `MemAvailable`.
#[must_use]
pub fn decide_linux(
    window: &[LinuxPoint],
    reservations: &[Reservation],
    new_peak: i64,
    now: f64,
    ask: &LinuxAsk,
) -> Decision {
    evaluate_linux(
        window,
        reservations,
        now,
        ask.period_s,
        Ask {
            new_peak,
            held_back: ask.held_back,
            new_disk: ask.new_disk,
            new_cpu: ask.new_cpu,
            new_procs: ask.new_procs,
            full: true,
        },
    )
}

// ---------------------------------------------------------------------------
// Pacing

#[derive(Clone, Debug)]
struct Pending {
    admitted_at: f64,
    stable_since: Option<f64>,
}

/// §17.3: after an admission the next decision waits until the new worker has been stable
/// for 30 s, or 2 minutes passed. One gate per place. "Stable" is the caller's observation.
#[derive(Clone, Debug, Default)]
pub struct AdmissionGate {
    pending: HashMap<String, Pending>,
}

impl AdmissionGate {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_admit(&mut self, attempt_id: &str, now: f64) {
        self.pending.insert(
            attempt_id.to_owned(),
            Pending {
                admitted_at: now,
                stable_since: None,
            },
        );
    }

    pub fn record_stable(&mut self, attempt_id: &str, now: f64) {
        if let Some(p) = self.pending.get_mut(attempt_id)
            && p.stable_since.is_none()
        {
            p.stable_since = Some(now);
        }
    }

    pub fn record_unstable(&mut self, attempt_id: &str) {
        if let Some(p) = self.pending.get_mut(attempt_id) {
            p.stable_since = None;
        }
    }

    pub fn record_ended(&mut self, attempt_id: &str) {
        self.pending.remove(attempt_id);
    }

    pub fn may_decide(&mut self, now: f64) -> bool {
        self.pending.retain(|_, p| {
            let settled = p.stable_since.is_some_and(|s| now - s >= STABLE_S);
            !(settled || now - p.admitted_at >= MAX_WAIT_S)
        });
        self.pending.is_empty()
    }
}

// ---------------------------------------------------------------------------
// Shedding

#[derive(Clone, Debug, PartialEq)]
pub struct ShedState {
    /// 0-3 (§17.5).
    pub stage: u8,
    pub admit_stopped: bool,
    /// Shed one attempt now (then call [`ShedController::record_shed`]).
    pub shed_now: bool,
    pub reasons: Vec<Why>,
    pub rest_until: Option<f64>,
    /// Average workers to hold back on re-admission after a shed, else 0.
    pub readmit_gap_workers: i64,
    /// The reference's word for real pressure: a stage-3 signal or a stage-1 reason other
    /// than the reservation margin alone. [`Self::memory_pressed`] is the §5 rule.
    pub pressured: bool,
}

impl ShedState {
    /// Whether the memory of the place is under real pressure (§5): neither the margin of
    /// the reservations nor a full disk slows or kills what runs.
    #[must_use]
    pub fn memory_pressed(&self) -> bool {
        self.pressured
            && self.reasons.iter().any(|why| {
                !matches!(
                    why,
                    Why::MemoryShort { .. }
                        | Why::MacDiskShort { .. }
                        | Why::LinuxDiskShort { .. }
                        | Why::Resting { .. }
                )
            })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ShedCandidate {
    pub attempt_id: String,
    pub started_at: f64,
    /// Higher is more important.
    pub priority: i64,
    /// Progress in the recent window, in the caller's unit; less is shed first.
    pub recent_progress: f64,
    pub duplicate_suspect: bool,
    pub merging: bool,
    /// A running verifier or breaker.
    pub judge: bool,
    pub broker_action: bool,
    pub commander: bool,
}

/// §17.5 order: duplicate suspects, lower priority, less recent progress, newest. Never
/// merging attempts, running judges or breakers, broker actions or the commander.
#[must_use]
pub fn pick_victim(candidates: &[ShedCandidate]) -> Option<&ShedCandidate> {
    let mut best: Option<&ShedCandidate> = None;
    for c in candidates {
        if c.merging || c.judge || c.broker_action || c.commander {
            continue;
        }
        if best.is_none_or(|b| victim_key_less(c, b)) {
            best = Some(c);
        }
    }
    best
}

/// `(not duplicate, priority, recent progress, -started_at, attempt_id)` of `a` < of `b`.
fn victim_key_less(a: &ShedCandidate, b: &ShedCandidate) -> bool {
    use std::cmp::Ordering::{Equal, Greater, Less};
    let steps = [
        (!a.duplicate_suspect).cmp(&!b.duplicate_suspect),
        a.priority.cmp(&b.priority),
        a.recent_progress
            .partial_cmp(&b.recent_progress)
            .unwrap_or(Equal),
        (-a.started_at).partial_cmp(&-b.started_at).unwrap_or(Equal),
        a.attempt_id.cmp(&b.attempt_id),
    ];
    for o in steps {
        match o {
            Less => return true,
            Greater => return false,
            Equal => {}
        }
    }
    false
}

/// Memory to hold back on admission after a shed: `readmit_gap_workers` times the average
/// expected peak of the running workers and the new one (§17.5).
#[must_use]
pub fn readmit_held_back(state: &ShedState, reservations: &[Reservation], new_peak: i64) -> i64 {
    if state.readmit_gap_workers <= 0 {
        return 0;
    }
    let sum: i64 = reservations.iter().map(|r| r.expected_peak).sum::<i64>() + new_peak;
    let n = reservations.len() + 1;
    ((state.readmit_gap_workers * sum) as f64 / n as f64) as i64
}

/// §17.5 stages for one place, fed one point per measurement period.
///
/// - stage 1: the admission memory test, a pressure or swap rule, or a physical floor
///   fails, judged without a new worker. Admission stops at this place.
/// - stage 2: stage 1 held 3 minutes and worsening (H or `MemAvailable` lower than when
///   stage 1 began, or a higher pressure level or PSI memory some). Sticky while stage 1
///   holds.
/// - stage 3: critical pressure, swap-in above the baseline by > 20 MB/s for 60 s,
///   compressor ratio >= 0.85, Linux PSI memory full >= 5 % for 30 s, or an OOM kill.
///   `shed_now` every 20 s.
/// - Re-admission needs the stage-1 conditions clear for 60 s and, after a shed, a rest
///   of 5, 10, then 20 minutes.
#[derive(Clone, Debug)]
pub struct ShedController {
    pub place: String,
    pub mode: Mode,
    pub baseline: SwapBaseline,
    pub period_s: Option<f64>,
    /// Whether stage 1 sets aside what the running workers are expected to grow into. Off
    /// while the person's own number says how many run (§7.4): then only what is measured
    /// stops admission.
    pub forecast: bool,
    window: VecDeque<Point>,
    stage1_since: Option<f64>,
    stage1_ref: Option<(f64, f64)>,
    stage2: bool,
    clear_since: Option<f64>,
    swapin_high_since: Option<f64>,
    psi_full_since: Option<f64>,
    prev_oom: Option<i64>,
    oom_until: Option<f64>,
    in_stage3: bool,
    episode_counted: bool,
    episodes: usize,
    last_shed: Option<f64>,
    rest_until: Option<f64>,
    last_stage: u8,
    last_update: Option<f64>,
}

impl ShedController {
    #[must_use]
    pub fn new(place: &str, mode: Mode, baseline: SwapBaseline, period_s: Option<f64>) -> Self {
        Self {
            place: place.to_owned(),
            mode,
            baseline,
            period_s,
            forecast: true,
            window: VecDeque::new(),
            stage1_since: None,
            stage1_ref: None,
            stage2: false,
            clear_since: None,
            swapin_high_since: None,
            psi_full_since: None,
            prev_oom: None,
            oom_until: None,
            in_stage3: false,
            episode_counted: false,
            episodes: 0,
            last_shed: None,
            rest_until: None,
            last_stage: 0,
            last_update: None,
        }
    }

    /// The last hour of points.
    #[must_use]
    pub fn window(&self) -> Vec<Point> {
        self.window.iter().cloned().collect()
    }

    /// The Mac points of the window, for [`decide_mac`].
    #[must_use]
    pub fn mac_window(&self) -> Vec<MacPoint> {
        self.window
            .iter()
            .filter_map(|p| match p {
                Point::Mac(m) => Some(m.clone()),
                Point::Linux(_) => None,
            })
            .collect()
    }

    /// The Linux points of the window, for [`decide_linux`].
    #[must_use]
    pub fn linux_window(&self) -> Vec<LinuxPoint> {
        self.window
            .iter()
            .filter_map(|p| match p {
                Point::Linux(l) => Some(l.clone()),
                Point::Mac(_) => None,
            })
            .collect()
    }

    /// (headroom, badness) for "worsening": lower headroom or higher badness is worse.
    fn severity(p: &Point) -> (f64, f64) {
        match p {
            Point::Mac(m) => (
                m.h as f64,
                f64::from(pressure_rank(&m.pressure).unwrap_or(3)),
            ),
            Point::Linux(l) => (
                l.mem_available.unwrap_or(0) as f64,
                l.psi_mem_some.unwrap_or(0.0),
            ),
        }
    }

    fn stage1(&self, point: &Point, now: f64, reservations: &[Reservation]) -> Decision {
        let ask = Ask {
            new_peak: 0,
            held_back: 0,
            new_disk: 0,
            new_cpu: 0.0,
            new_procs: 0,
            full: false,
        };
        let reservations = if self.forecast { reservations } else { &[] };
        match point {
            Point::Mac(_) => evaluate_mac(
                &self.mac_window(),
                reservations,
                self.mode,
                now,
                &self.baseline,
                ask,
            ),
            Point::Linux(_) => evaluate_linux(
                &self.linux_window(),
                reservations,
                now,
                self.period_s.unwrap_or(LINUX_LOCAL_PERIOD_S),
                ask,
            ),
        }
    }

    fn held(cond: bool, since: Option<f64>, now: f64) -> Option<f64> {
        if cond {
            Some(since.unwrap_or(now))
        } else {
            None
        }
    }

    fn stage3_reasons(&mut self, p: &Point, now: f64) -> Vec<Why> {
        let mut reasons = Vec::new();
        match p {
            Point::Mac(m) => {
                if m.pressure == "critical" {
                    reasons.push(Why::PressureCritical);
                }
                if let Some(r) = m.compressor_ratio
                    && r >= COMPRESSOR_SHED
                {
                    reasons.push(Why::Compressor {
                        ratio: r,
                        limit: COMPRESSOR_SHED,
                    });
                }
                let high = m
                    .swapin_bps
                    .is_some_and(|v| v - self.baseline.swapin_bps > SWAPIN_SHED_OVER_BASELINE_BPS);
                self.swapin_high_since = Self::held(high, self.swapin_high_since, now);
                if self
                    .swapin_high_since
                    .is_some_and(|s| now - s >= SWAPIN_SHED_HOLD_S)
                {
                    reasons.push(Why::SwapInHeld);
                }
            }
            Point::Linux(l) => {
                let full = l.psi_mem_full.is_some_and(|v| v >= PSI_MEMORY_FULL_SHED);
                self.psi_full_since = Self::held(full, self.psi_full_since, now);
                if self
                    .psi_full_since
                    .is_some_and(|s| now - s >= PSI_FULL_SHED_HOLD_S)
                {
                    reasons.push(Why::PsiFullHeld);
                }
                if let Some(after) = l.oom_kill {
                    if let Some(before) = self.prev_oom {
                        let rise = if after < before {
                            after
                        } else {
                            after - before
                        };
                        if rise > 0 {
                            self.oom_until = Some(now + OOM_STAGE3_HOLD_S);
                        }
                    }
                    self.prev_oom = Some(after);
                }
                if self.oom_until.is_some_and(|u| now < u) {
                    reasons.push(Why::Oom);
                }
            }
        }
        reasons
    }

    /// Feed the newest point of this place (same kind every time).
    pub fn update(&mut self, point: Point, now: f64, reservations: &[Reservation]) -> ShedState {
        self.window.push_back(point.clone());
        while self
            .window
            .front()
            .is_some_and(|p| p.ts() < now - SWAP_GROWTH_LOOKBACK_S)
        {
            self.window.pop_front();
        }

        let s3 = self.stage3_reasons(&point, now);
        let d1 = self.stage1(&point, now, reservations);
        let s1 = d1.reasons;
        let broken = !s1.is_empty() || !s3.is_empty();
        if broken {
            if self.stage1_since.is_none() {
                self.stage1_since = Some(now);
                self.stage1_ref = Some(Self::severity(&point));
            }
            self.clear_since = None;
            let held = self.stage1_since.is_some_and(|s| now - s >= STAGE2_HOLD_S);
            if held && let Some((room0, bad0)) = self.stage1_ref {
                let (room, bad) = Self::severity(&point);
                if room < room0 || bad > bad0 {
                    self.stage2 = true;
                }
            }
        } else {
            if self.stage1_since.is_some() {
                self.clear_since = Some(now);
            }
            self.stage1_since = None;
            self.stage1_ref = None;
            self.stage2 = false;
        }

        let stage: u8 = if !s3.is_empty() {
            3
        } else if self.stage2 {
            2
        } else if !s1.is_empty() {
            1
        } else {
            0
        };
        if stage == 3 && !self.in_stage3 {
            self.in_stage3 = true;
            self.episode_counted = false;
        } else if stage < 3 {
            self.in_stage3 = false;
        }

        let shed_now = stage == 3 && self.last_shed.is_none_or(|t| now - t >= SHED_INTERVAL_S);
        let clearing = self.clear_since.is_some_and(|c| now - c < READMIT_CLEAR_S);
        let resting = self.rest_until.is_some_and(|r| now < r);
        let mut reasons: Vec<Why> = Vec::new();
        for r in s3.iter().chain(&s1) {
            if !reasons.contains(r) {
                reasons.push(r.clone());
            }
        }
        if !broken
            && clearing
            && let Some(c) = self.clear_since
        {
            reasons.push(Why::Clearing { since_s: now - c });
        }
        if resting && let Some(r) = self.rest_until {
            reasons.push(Why::Resting {
                minutes: ((r - now) / 60.0).ceil() as i64,
            });
        }
        let recovering = self.last_shed.is_some_and(|t| now - t <= SHED_REST_RESET_S);
        let margin_short = matches!(
            (d1.numbers.int("margin"), d1.numbers.int("reserve")),
            (Some(m), Some(r)) if m < r
        );
        self.last_stage = stage;
        self.last_update = Some(now);
        ShedState {
            stage,
            admit_stopped: broken || clearing || resting,
            shed_now,
            reasons,
            rest_until: if resting { self.rest_until } else { None },
            readmit_gap_workers: if recovering { READMIT_GAP_WORKERS } else { 0 },
            pressured: !s3.is_empty() || s1.len() > usize::from(margin_short),
        }
    }

    /// No point could be read this period. `None` (no data, admission closed) unless the
    /// last point read put the place at stage 3: then shedding goes on at the §17.5 pace
    /// for at most [`MISSING_STAGE3_HOLD_S`].
    #[must_use]
    pub fn on_missing(&self, now: f64) -> Option<ShedState> {
        let last = self.last_update?;
        if self.last_stage != 3 || now - last > MISSING_STAGE3_HOLD_S {
            return None;
        }
        let shed_now = self.last_shed.is_none_or(|t| now - t >= SHED_INTERVAL_S);
        let resting = self.rest_until.is_some_and(|r| now < r);
        Some(ShedState {
            stage: 3,
            admit_stopped: true,
            shed_now,
            reasons: vec![Why::MissingStage3],
            rest_until: if resting { self.rest_until } else { None },
            readmit_gap_workers: READMIT_GAP_WORKERS,
            pressured: true,
        })
    }

    /// The caller shed one attempt at `now` (SIGINT, snapshot, requeue; §17.5).
    pub fn record_shed(&mut self, now: f64) {
        if self.last_shed.is_some_and(|t| now - t > SHED_REST_RESET_S) {
            self.episodes = 0;
        }
        if !self.episode_counted {
            self.episodes += 1;
            self.episode_counted = true;
        }
        // An index of -1 in the reference reads the last rest.
        let rest = match self.episodes.min(SHED_REST_S.len()) {
            0 => SHED_REST_S[SHED_REST_S.len() - 1],
            n => SHED_REST_S[n - 1],
        };
        self.last_shed = Some(now);
        self.rest_until = Some(self.rest_until.unwrap_or(0.0).max(now + rest));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_is_nearest_rank() {
        assert_eq!(percentile(&[5, 1, 3], 10.0), Some(1));
        assert_eq!(percentile(&[5, 1, 3], 90.0), Some(5));
        assert_eq!(percentile::<i64>(&[], 50.0), None);
    }

    #[test]
    fn a_shed_rests_longer_each_episode() {
        let mut c = ShedController::new("local", Mode::Max, NO_BASELINE, None);
        c.record_shed(0.0);
        assert_eq!(c.rest_until, Some(300.0));
    }
}
