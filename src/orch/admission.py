"""Admission and shedding per place (DESIGN §17.3, §17.5).

Pure decisions over a window of recent measurement points and the running
workers' reservations; the clock is always passed in. There is no fixed worker
count anywhere (§7.4, §14 P1a): a place takes one more worker when every check
passes, and ``AdmissionGate`` paces the decisions (§17.3 first paragraph).

Inputs are small point records (``MacPoint``, ``LinuxPoint``) so tests can feed
numbers directly; ``mac_point`` / ``linux_point`` convert P0 samples. Memory sizes
are bytes, rates bytes per second, swap growth bytes per minute, PSI percent.

Usage per place (one ``ShedController`` and one ``AdmissionGate`` each)::

    state = ctl.update(point, now, reservations=running)
    if state.shed_now and (victim := pick_victim(candidates)): shed it, ctl.record_shed(now)
    if not state.admit_stopped and gate.may_decide(now):
        extra = readmit_held_back(state, running, new_peak)
        d = decide_mac(ctl.window, running, new_peak, mode, now, held_back=extra)
        if d.admit: start it, gate.record_admit(attempt_id, now)
"""

from __future__ import annotations

import math
from collections import deque
from collections.abc import Iterable, Sequence
from dataclasses import dataclass, field
from enum import StrEnum
from typing import Any

from orch.measure.linux import (
    PSI_CPU_SOME_ADMIT,
    PSI_MEMORY_FULL_ADMIT,
    PSI_MEMORY_FULL_SHED,
    PSI_MEMORY_SOME_ADMIT,
    LinuxSample,
)
from orch.measure.mac import MacSample, headroom, rates
from orch.model import CardKind

GiB = 1 << 30
GB = 10**9  # §17.3 writes priors as GB and the swap start values as MB
MB = 10**6


class Mode(StrEnum):
    """§17.3 모드. ``MAX`` ("메모리 최대한") is the default."""

    MAX = "max"
    NORMAL = "normal"


# --- §17.3 모드 table
RESERVE_BYTES = {Mode.MAX: GiB // 2, Mode.NORMAL: GiB}  # 예비분
#: Pressure levels that admit: max mode also at warn (macOS stays at warn a long time).
ADMIT_PRESSURE = {Mode.MAX: frozenset({"normal", "warn"}), Mode.NORMAL: frozenset({"normal"})}
SWAP_RATE_ADMIT_BPS = 2 * MB  # 스왑 인·아웃 속도 시작값, above the baseline
SWAP_GROWTH_ADMIT_PER_MIN = 50 * MB  # 스왑 사용량 증가 시작값, above the baseline

# --- §17.3 물리적 바닥 (all modes)
COMPRESSOR_ADMIT_STOP = 0.7  # 압축 세그먼트 사용률: stop admission
COMPRESSOR_SHED = 0.85  # ... shed (§17.5 stage 3)
MAC_DISK_FLOOR = 16 * GiB  # disk < max(16 GiB, 2 x last-hour swap growth)
DISK_SWAP_GROWTH_FACTOR = 2
SWAP_GROWTH_LOOKBACK_S = 3600.0

# --- §17.3 CPU and process count
LOAD_PER_CPU_ADMIT = 1.5  # 1분 부하 / 코어 수 < 1.5
PROC_LIMIT_SHARE = 0.8  # user processes + expected growth < 80 % of the limit
#: P1a-DEFAULT: expected process growth of one new worker (CLI + MCP helpers + test
#: subprocesses); §17.3 names the rule but no number.
NEW_WORKER_PROCS = 64

# --- §17.2 decision window and staleness
#: P1a-DEFAULT: §17.2 says the lowest 10 % of H over the last 3-5 minutes; 3 minutes.
H_WINDOW_S = 180.0
H_PERCENTILE = 10
#: P1a-DEFAULT: swap rates are averaged over this span (one 2 s sample is too noisy).
RATE_WINDOW_S = 30.0
STALE_PERIODS = 3  # §17.1: no admission when the data is older than three periods
MAC_PERIOD_S = 2.0  # §17.2
LINUX_LOCAL_PERIOD_S = 2.0  # §17.2
LINUX_REMOTE_PERIOD_S = 5.0  # §17.2

# --- §17.3 Linux
LINUX_RESERVE_MIN = GiB // 2  # max(0.5 GiB, 3 % of RAM)
LINUX_RESERVE_RAM_SHARE = 0.03
LINUX_DISK_FLOOR = 10 * GiB
NEW_WORKER_DISK_PRIOR = 5 * GiB  # per attempt until 20 runs are measured
NEW_WORKER_CPU_PRIOR = 1.0  # cores per attempt until 20 runs are measured
#: P1a-DEFAULT: a cgroup memory.high rise within this span blocks admission on a
#: swapless place (§17.3 early stop signal, "P0에서 확인").
CGROUP_HIGH_LOOKBACK_S = 60.0

# --- §17.3 expected peak
LEARN_MIN_SAMPLES = 20
LEARN_PERCENTILE = 90
LEARN_MARGIN = 1.2  # p90 + 20 %
#: Priors before 20 measured runs (§17.3 table): headless CLI per harness.
PRIOR_HEADLESS_BYTES = {"claude": GiB, "agy": GiB}
#: P1a-DEFAULT: an unknown harness gets the headless Claude prior.
PRIOR_UNKNOWN_HARNESS = GiB
PRIOR_TEST_EXTRA = GB // 2  # 테스트 +0.5GB
PRIOR_BUILD_EXTRA = GB  # 빌드 +1GB

# --- §17.3 pacing between admissions
STABLE_S = 30.0  # the new worker stable for 30 s ...
MAX_WAIT_S = 120.0  # ... or 2 minutes passed

# --- §17.5 shedding
STAGE2_HOLD_S = 180.0  # stage 1 held 3 minutes and worsening
SWAPIN_SHED_OVER_BASELINE_BPS = 20 * MB  # swap-in above baseline by > 20 MB/s ...
SWAPIN_SHED_HOLD_S = 60.0  # ... for 60 s
PSI_FULL_SHED_HOLD_S = 30.0  # Linux PSI memory full >= 5 % for 30 s
#: P1a-DEFAULT: an OOM kill keeps stage 3 for one shed interval (one shed per OOM).
OOM_STAGE3_HOLD_S = 20.0
SHED_INTERVAL_S = 20.0  # one attempt every 20 s
READMIT_CLEAR_S = 60.0  # stage-1 conditions clear for 60 s before admitting again
SHED_REST_S = (300.0, 600.0, 1200.0)  # rest 5, 10, 20 minutes after shedding
#: P1a-DEFAULT: the rest ladder starts over after an hour without shedding.
SHED_REST_RESET_S = 3600.0
#: Gap of at least two average workers between the admit and shed thresholds (§17.5).
READMIT_GAP_WORKERS = 2
#: P1a-DEFAULT: when the sampler fails right after a stage-3 point, shedding goes on
#: at the §17.5 pace this long without data, then stops (admission stays closed).
MISSING_STAGE3_HOLD_S = 120.0
_MISSING_STAGE3_KO = "측정 실패: 마지막 측정이 긴급 단계라 계속 덜어냄"

_PRESSURE_RANK = {"normal": 0, "warn": 1, "critical": 2}


# ------------------------------------------------------------------ input points


@dataclass(frozen=True, kw_only=True)
class MacPoint:
    """One Mac measurement as admission sees it (§17.2). None = not measured."""

    ts: float
    h: int  # headroom H (orch.measure.mac.headroom)
    pressure: str  # "normal" | "warn" | "critical" | "unknown"
    swapin_bps: float | None = None
    swapout_bps: float | None = None
    swap_used: int | None = None
    swap_growth_per_min: float | None = None
    compressor_ratio: float | None = None
    disk_free: int | None = None
    load1: float | None = None
    ncpu: int | None = None
    user_procs: int | None = None
    proc_limit: int | None = None
    #: A Mac-hosted VM process is running (§17.4); None when ps was not read.
    vm_running: bool | None = None
    #: Summed phys_footprint of the VM processes: what the VMs touched so far (§17.4).
    vm_footprint: int | None = None


@dataclass(frozen=True, kw_only=True)
class LinuxPoint:
    """One Linux measurement as admission sees it (§17.2). None = not measured."""

    ts: float
    mem_available: int | None  # cgroup-based inside a container (§17.2)
    mem_total: int | None = None
    swap_total: int | None = None  # 0 or None: treated as no swap (P1a-DEFAULT for None)
    psi_mem_some: float | None = None  # avg10, percent
    psi_mem_full: float | None = None
    psi_cpu_some: float | None = None
    disk_free: int | None = None
    oom_kill: int | None = None  # cumulative host counter
    cgroup_high_increase: int = 0  # worker cgroups' memory.events high rise since the previous point
    load1: float | None = None
    ncpu: int | None = None
    user_procs: int | None = None
    proc_limit: int | None = None


Point = MacPoint | LinuxPoint


def mac_point(sample: MacSample, prev: MacSample | None = None) -> MacPoint:
    """Convert a P0 Mac sample; rates need the previous sample."""
    r = rates(prev, sample) if prev is not None else None
    return MacPoint(
        ts=sample.ts,
        h=headroom(sample).h,
        pressure=sample.pressure_name,
        swapin_bps=r.swapin_bps if r else None,
        swapout_bps=r.swapout_bps if r else None,
        swap_used=sample.swap_used,
        swap_growth_per_min=r.swap_used_growth_per_min if r else None,
        compressor_ratio=sample.compressor_segment_ratio,
        disk_free=sample.disk_free,
        load1=sample.load1,
        ncpu=sample.ncpu,
        user_procs=sample.user_procs,
        proc_limit=sample.maxprocperuid,
        vm_running=sample.docker_vm_running,
        vm_footprint=sample.docker_vm_footprint,
    )


def mac_vm_held_back(point: MacPoint, vm_size: int) -> int:
    """§17.4: while a Mac VM process runs, hold back (configured size - touched).

    ``vm_size`` is the configured memory of the Mac-hosted VMs the orchestrator uses
    (0: none). Nothing is held back when no VM process runs, or when ps was not read.
    """
    if vm_size <= 0 or not point.vm_running:
        return 0
    return max(0, vm_size - (point.vm_footprint or 0))


def _avg10(psi: Any, line: str) -> float | None:
    return (psi or {}).get(line, {}).get("avg10")


def linux_point(sample: LinuxSample, prev: LinuxSample | None = None) -> LinuxPoint:
    """Convert a P0 Linux sample. The memory.high rise needs the previous sample; a
    counter that went down was reset and a cgroup first seen counts whole, as in
    ``orch.measure.linux.early_stop_signals``."""
    high = 0
    if prev is not None:
        for name, cg in sample.cgroups.items():
            after = cg.events.get("high")
            if after is None:
                continue
            before_cg = prev.cgroups.get(name)
            before = before_cg.events.get("high", 0) if before_cg is not None else 0
            high += after if after < before else after - before
    avail = sample.mem_available_effective
    return LinuxPoint(
        ts=sample.ts,
        mem_available=avail if avail is not None else sample.mem_available,
        mem_total=sample.mem_total,
        swap_total=sample.swap_total,
        psi_mem_some=_avg10(sample.psi_memory, "some"),
        psi_mem_full=_avg10(sample.psi_memory, "full"),
        psi_cpu_some=_avg10(sample.psi_cpu, "some"),
        disk_free=sample.disk_free,
        oom_kill=sample.oom_kill,
        cgroup_high_increase=high,
        load1=sample.load1,
        ncpu=sample.ncpu,
    )


@dataclass(frozen=True)
class SwapBaseline:
    """Swap activity without orchestrator workers (§17.2 "기준값").

    P1a-DEFAULT: zeros until the per-hour baseline is learned; the start values of
    §17.3 then apply as absolute limits.
    """

    swapin_bps: float = 0.0
    swapout_bps: float = 0.0
    growth_per_min: float = 0.0


#: No learned baseline yet (P1a).
NO_BASELINE = SwapBaseline()


# ------------------------------------------------------------------ reservations


@dataclass(frozen=True, kw_only=True)
class Reservation:
    """A running worker's memory claim (§17.3 예약). Released only when the attempt ends."""

    attempt_id: str
    expected_peak: int
    current: int  # phys_footprint on macOS, cgroup memory.current on Linux
    memory_max: int | None = None  # Linux cgroup MemoryMax (§17.3)

    @property
    def unreserved(self) -> int:
        """The part of the peak not grown into yet."""
        return max(0, self.expected_peak - self.current)


def unreserved_total(reservations: Iterable[Reservation]) -> int:
    return sum(r.unreserved for r in reservations)


def percentile(values: Iterable[float], p: float) -> float:
    """Nearest-rank percentile (the lowest value for small p on few samples)."""
    vals = sorted(values)
    if not vals:
        raise ValueError("percentile of no values")
    k = max(0, math.ceil(p / 100.0 * len(vals)) - 1)
    return vals[min(k, len(vals) - 1)]


def prior_peak(
    harness: str, card_kind: CardKind, runs_tests: bool | None = None, builds: bool | None = None
) -> int:
    """Expected peak before 20 measured runs (§17.3 table).

    P1a-DEFAULT when not given: build and chore cards run tests and build, test cards
    run tests, plan cards do neither (conservative until learned).
    """
    if runs_tests is None:
        runs_tests = card_kind in (CardKind.BUILD, CardKind.TEST, CardKind.CHORE)
    if builds is None:
        builds = card_kind in (CardKind.BUILD, CardKind.CHORE)
    peak = PRIOR_HEADLESS_BYTES.get(harness, PRIOR_UNKNOWN_HARNESS)
    if runs_tests:
        peak += PRIOR_TEST_EXTRA
    if builds:
        peak += PRIOR_BUILD_EXTRA
    return peak


def expected_peak(observed_peaks: Sequence[int], prior: int, *, h_drops: Sequence[int] = ()) -> int:
    """§17.3: p90 of measured peaks + 20 % once 20 runs exist, else the prior.

    On the Mac, ``h_drops`` are the measured falls of the 10th-percentile H right after
    admission; their p90 wins when larger. P1a-DEFAULT: h_drops also need 20 values.
    """
    peak = prior
    if len(observed_peaks) >= LEARN_MIN_SAMPLES:
        peak = int(percentile(observed_peaks, LEARN_PERCENTILE) * LEARN_MARGIN)
    if len(h_drops) >= LEARN_MIN_SAMPLES:
        peak = max(peak, int(percentile(h_drops, LEARN_PERCENTILE)))
    return peak


# ---------------------------------------------------------------------- decisions


@dataclass(frozen=True, kw_only=True)
class Decision:
    admit: bool
    reasons_ko: tuple[str, ...]  # why not (empty when admitted), for `orch top`
    numbers: dict[str, Any] = field(default_factory=dict)


def _gib(n: float) -> str:
    return f"{n / GiB:.1f}GiB"


def _mbps(n: float) -> str:
    return f"{n / MB:.1f}MB/s"


def _within(points: Sequence[Point], start: float, now: float) -> list[Point]:
    return [p for p in points if start <= p.ts <= now]


def _mean(values: Iterable[float | None]) -> float | None:
    vals = [v for v in values if v is not None]
    return sum(vals) / len(vals) if vals else None


def _latest(points: Sequence[Point], now: float) -> Point | None:
    usable = [p for p in points if p.ts <= now]
    return max(usable, key=lambda p: p.ts) if usable else None


def _stale(latest: Point | None, now: float, period_s: float, nums: dict[str, Any]) -> Decision | None:
    if latest is None:
        return Decision(admit=False, reasons_ko=("측정값 없음",), numbers=nums)
    age = now - latest.ts
    nums["sample_age_s"] = age
    if age > STALE_PERIODS * period_s:
        return Decision(admit=False, reasons_ko=(f"측정값이 오래됨({age:.0f}초 전)",), numbers=nums)
    return None


def _check_cpu_procs(
    latest: Point, reasons: list[str], nums: dict[str, Any], *, new_cpu: float, new_procs: int
) -> None:
    if latest.load1 is not None and latest.ncpu:
        per_cpu = (latest.load1 + new_cpu) / latest.ncpu
        nums["load_per_cpu"] = per_cpu
        if per_cpu >= LOAD_PER_CPU_ADMIT:
            reasons.append(f"CPU 바쁨: 부하/코어 {per_cpu:.2f} ≥ {LOAD_PER_CPU_ADMIT}")
    if latest.user_procs is not None and latest.proc_limit:
        nums["user_procs"] = latest.user_procs
        nums["proc_limit"] = latest.proc_limit
        if latest.user_procs + new_procs >= PROC_LIMIT_SHARE * latest.proc_limit:
            reasons.append(f"프로세스 수 한도 근접: {latest.user_procs}+{new_procs} / {latest.proc_limit}")


def _evaluate_mac(
    window: Sequence[MacPoint],
    reservations: Sequence[Reservation],
    *,
    new_peak: int,
    mode: Mode,
    now: float,
    held_back: int,
    baseline: SwapBaseline,
    new_procs: int,
    full: bool,
) -> Decision:
    """``full=False`` is the §17.5 stage-1 test: memory, mode and floors only, no new worker."""
    nums: dict[str, Any] = {"mode": mode.value}
    latest = _latest(window, now)
    stale = _stale(latest, now, MAC_PERIOD_S, nums)
    if stale is not None:
        return stale
    assert isinstance(latest, MacPoint)
    reasons: list[str] = []

    # Memory by reservation (§17.3): p10 H - Σ unreserved - new peak >= 예비분.
    recent = _within(window, now - H_WINDOW_S, now)
    h10 = int(percentile((p.h for p in recent), H_PERCENTILE))
    unreserved = unreserved_total(reservations)
    reserve = RESERVE_BYTES[mode]
    margin = h10 - unreserved - new_peak - held_back
    nums.update(h_p10=h10, unreserved=unreserved, new_peak=new_peak, held_back=held_back)
    nums.update(reserve=reserve, margin=margin)
    if margin < reserve:
        reasons.append(f"메모리 여유 부족: 남는 양 {_gib(margin)} < 예비분 {_gib(reserve)}")

    # Pressure level (§17.3 mode table, floor: never at critical).
    nums["pressure"] = latest.pressure
    if latest.pressure == "critical":
        reasons.append("메모리 압박 긴급")
    elif latest.pressure not in _PRESSURE_RANK:
        reasons.append("메모리 압박 단계를 읽지 못함")
    elif latest.pressure not in ADMIT_PRESSURE[mode]:
        reasons.append("메모리 압박 경고(일반 모드는 보통일 때만 받음)")

    # Swap activity above the baseline (§17.3 mode table, same in both modes).
    rate_pts = _within(window, now - RATE_WINDOW_S, now)
    sin = _mean(p.swapin_bps for p in rate_pts)
    sout = _mean(p.swapout_bps for p in rate_pts)
    growth = _mean(p.swap_growth_per_min for p in rate_pts)
    nums.update(swapin_bps=sin, swapout_bps=sout, swap_growth_per_min=growth)
    if sin is not None and sin - baseline.swapin_bps > SWAP_RATE_ADMIT_BPS:
        reasons.append(f"스왑 읽기 빠름: {_mbps(sin)}")
    if sout is not None and sout - baseline.swapout_bps > SWAP_RATE_ADMIT_BPS:
        reasons.append(f"스왑 쓰기 빠름: {_mbps(sout)}")
    if growth is not None and growth - baseline.growth_per_min > SWAP_GROWTH_ADMIT_PER_MIN:
        reasons.append(f"스왑 사용량 증가: 분당 {growth / MB:.0f}MB")

    # Physical floors (§17.3).
    nums["compressor_ratio"] = latest.compressor_ratio
    if latest.compressor_ratio is not None and latest.compressor_ratio >= COMPRESSOR_ADMIT_STOP:
        reasons.append(f"압축 공간 사용률 {latest.compressor_ratio:.0%} ≥ {COMPRESSOR_ADMIT_STOP:.0%}")
    hour_pts = _within(window, now - SWAP_GROWTH_LOOKBACK_S, now)
    hour = [p.swap_used for p in hour_pts if p.swap_used is not None]
    growth_1h = max(0, latest.swap_used - min(hour)) if latest.swap_used is not None and hour else 0
    disk_floor = max(MAC_DISK_FLOOR, DISK_SWAP_GROWTH_FACTOR * growth_1h)
    nums.update(disk_free=latest.disk_free, disk_floor=disk_floor, swap_growth_1h=growth_1h)
    if latest.disk_free is not None and latest.disk_free < disk_floor:
        reasons.append(f"디스크 부족: {_gib(latest.disk_free)} < {_gib(disk_floor)}")

    if full:
        # §17.3 CPU: 1-minute load / cores < 1.5 on the Mac (no new-worker share there).
        _check_cpu_procs(latest, reasons, nums, new_cpu=0.0, new_procs=new_procs)
    return Decision(admit=not reasons, reasons_ko=tuple(reasons), numbers=nums)


def decide_mac(
    window: Sequence[MacPoint],
    reservations: Sequence[Reservation],
    new_peak: int,
    mode: Mode,
    now: float,
    *,
    held_back: int = 0,
    baseline: SwapBaseline = NO_BASELINE,
    new_procs: int = NEW_WORKER_PROCS,
) -> Decision:
    """May this Mac start one more worker now (§17.3)?

    ``window``: the place's recent points, up to an hour (H uses the last
    ``H_WINDOW_S``, the disk floor the last hour of swap growth, swap rates the last
    ``RATE_WINDOW_S``). ``held_back``: memory to keep aside besides the reservations:
    the §17.5 re-admission gap (``readmit_held_back``) and, when a Mac VM runs, its
    (configured size - touched) (§17.4).

    P1a-DEFAULT: a measurement that is missing (None) skips its check, except H and
    the pressure level; data older than three periods blocks everything (§17.1).
    """
    return _evaluate_mac(
        window,
        reservations,
        new_peak=new_peak,
        mode=mode,
        now=now,
        held_back=held_back,
        baseline=baseline,
        new_procs=new_procs,
        full=True,
    )


def _linux_reserve(latest: LinuxPoint, reservations: Sequence[Reservation]) -> tuple[int, bool]:
    reserve = LINUX_RESERVE_MIN
    if latest.mem_total:
        reserve = max(reserve, int(LINUX_RESERVE_RAM_SHARE * latest.mem_total))
    no_swap = not latest.swap_total
    if no_swap:
        # §17.3: without swap the reserve covers the largest (MemoryMax - current) of a running worker.
        heads = [r.memory_max - r.current for r in reservations if r.memory_max is not None]
        reserve = max([reserve, *heads])
    return reserve, no_swap


def _evaluate_linux(
    window: Sequence[LinuxPoint],
    reservations: Sequence[Reservation],
    *,
    new_peak: int,
    now: float,
    period_s: float,
    held_back: int,
    new_disk: int,
    new_cpu: float,
    new_procs: int,
    full: bool,
) -> Decision:
    nums: dict[str, Any] = {}
    latest = _latest(window, now)
    stale = _stale(latest, now, period_s, nums)
    if stale is not None:
        return stale
    assert isinstance(latest, LinuxPoint)
    reasons: list[str] = []

    # Memory (§17.3 Linux): MemAvailable - Σ unreserved - new >= max(0.5 GiB, 3 % RAM),
    # P1a-DEFAULT: the 10th percentile over H_WINDOW_S as on the Mac.
    recent = [p.mem_available for p in _within(window, now - H_WINDOW_S, now) if p.mem_available is not None]
    reserve, no_swap = _linux_reserve(latest, reservations)
    nums.update(reserve=reserve, no_swap=no_swap, new_peak=new_peak, held_back=held_back)
    if not recent:
        reasons.append("MemAvailable을 읽지 못함")
    else:
        avail10 = int(percentile(recent, H_PERCENTILE))
        unreserved = unreserved_total(reservations)
        margin = avail10 - unreserved - new_peak - held_back
        nums.update(mem_available_p10=avail10, unreserved=unreserved, margin=margin)
        if margin < reserve:
            reasons.append(f"메모리 여유 부족: 남는 양 {_gib(margin)} < 예비분 {_gib(reserve)}")

    # PSI memory (§17.3): some < 5 %, full < 0.5 %.
    nums.update(psi_mem_some=latest.psi_mem_some, psi_mem_full=latest.psi_mem_full)
    if latest.psi_mem_some is not None and latest.psi_mem_some >= PSI_MEMORY_SOME_ADMIT:
        reasons.append(f"메모리 PSI some {latest.psi_mem_some:.1f}% ≥ {PSI_MEMORY_SOME_ADMIT:g}%")
    if latest.psi_mem_full is not None and latest.psi_mem_full >= PSI_MEMORY_FULL_ADMIT:
        reasons.append(f"메모리 PSI full {latest.psi_mem_full:.1f}% ≥ {PSI_MEMORY_FULL_ADMIT:g}%")

    # Swapless early stop: a worker cgroup hit memory.high (§17.3).
    if no_swap:
        highs = sum(p.cgroup_high_increase for p in _within(window, now - CGROUP_HIGH_LOOKBACK_S, now))
        nums["cgroup_high_recent"] = highs
        if highs > 0:
            reasons.append("스왑 없는 장소에서 작업자가 memory.high에 닿음")

    # Disk floor 10 GiB after the new attempt's prior disk use (§17.3 Linux).
    need_disk = new_disk if full else 0
    nums.update(disk_free=latest.disk_free, disk_floor=LINUX_DISK_FLOOR, new_disk=need_disk)
    if latest.disk_free is not None and latest.disk_free - need_disk < LINUX_DISK_FLOOR:
        left = latest.disk_free - need_disk
        reasons.append(f"디스크 부족: 남는 양 {_gib(left)} < {_gib(LINUX_DISK_FLOOR)}")

    if full:
        nums["psi_cpu_some"] = latest.psi_cpu_some
        if latest.psi_cpu_some is not None and latest.psi_cpu_some >= PSI_CPU_SOME_ADMIT:
            reasons.append(f"CPU PSI some {latest.psi_cpu_some:.1f}% ≥ {PSI_CPU_SOME_ADMIT:g}%")
        # §17.3 Linux: the CPU test adds the new worker's share.
        _check_cpu_procs(latest, reasons, nums, new_cpu=new_cpu, new_procs=new_procs)
    return Decision(admit=not reasons, reasons_ko=tuple(reasons), numbers=nums)


def decide_linux(
    window: Sequence[LinuxPoint],
    reservations: Sequence[Reservation],
    new_peak: int,
    now: float,
    *,
    period_s: float = LINUX_LOCAL_PERIOD_S,
    held_back: int = 0,
    new_disk: int = NEW_WORKER_DISK_PRIOR,
    new_cpu: float = NEW_WORKER_CPU_PRIOR,
    new_procs: int = NEW_WORKER_PROCS,
) -> Decision:
    """May this Linux place start one more worker now (§17.3 Linux bullets)?

    ``period_s``: 2 s locally, 5 s on a remote VM (§17.2), for the staleness rule.
    Missing measurements skip their check except MemAvailable (P1a-DEFAULT).
    """
    return _evaluate_linux(
        window,
        reservations,
        new_peak=new_peak,
        now=now,
        period_s=period_s,
        held_back=held_back,
        new_disk=new_disk,
        new_cpu=new_cpu,
        new_procs=new_procs,
        full=True,
    )


# ------------------------------------------------------------------------ pacing


@dataclass
class _Pending:
    admitted_at: float
    stable_since: float | None = None


class AdmissionGate:
    """§17.3: after an admission the next decision waits until the new worker has been
    stable for 30 s, or 2 minutes passed. One gate per place.

    "Stable" is the caller's observation (e.g. its footprint stopped growing);
    ``record_stable`` marks when it started, ``record_unstable`` undoes it.
    """

    def __init__(self) -> None:
        self._pending: dict[str, _Pending] = {}

    def record_admit(self, attempt_id: str, now: float) -> None:
        self._pending[attempt_id] = _Pending(admitted_at=now)

    def record_stable(self, attempt_id: str, now: float) -> None:
        p = self._pending.get(attempt_id)
        if p is not None and p.stable_since is None:
            p.stable_since = now

    def record_unstable(self, attempt_id: str) -> None:
        p = self._pending.get(attempt_id)
        if p is not None:
            p.stable_since = None

    def record_ended(self, attempt_id: str) -> None:
        self._pending.pop(attempt_id, None)

    def may_decide(self, now: float) -> bool:
        for aid, p in list(self._pending.items()):
            settled = p.stable_since is not None and now - p.stable_since >= STABLE_S
            if settled or now - p.admitted_at >= MAX_WAIT_S:
                del self._pending[aid]
        return not self._pending


# --------------------------------------------------------------------- shedding


@dataclass(frozen=True, kw_only=True)
class ShedState:
    stage: int  # 0-3 (§17.5)
    admit_stopped: bool
    shed_now: bool  # shed one attempt now (then call record_shed)
    reasons_ko: tuple[str, ...] = ()
    rest_until: float | None = None
    #: Average workers to hold back on re-admission after a shed (§17.5 gap), else 0.
    readmit_gap_workers: int = 0
    #: The place is under real pressure for the §5 timeout rule: a stage-3 signal or a
    #: stage-1 reason other than the reservation margin alone. A Mac that is merely
    #: full by the reservations (stage 1 on the margin only) does not count.
    pressured: bool = False


@dataclass(frozen=True, kw_only=True)
class ShedCandidate:
    attempt_id: str
    started_at: float
    priority: int = 0  # higher is more important
    #: Progress in the recent window, in the caller's unit (e.g. tool calls or changed
    #: files in the last minutes). Less progress is shed first.
    recent_progress: float = 0.0
    duplicate_suspect: bool = False
    merging: bool = False
    judge: bool = False  # running verifier or breaker
    broker_action: bool = False
    commander: bool = False


def pick_victim(candidates: Iterable[ShedCandidate]) -> ShedCandidate | None:
    """§17.5 order: duplicate suspects, lower priority, less recent progress, newest.

    Never merging attempts, running judges or breakers, broker actions or the
    commander. None when nothing may be shed.
    """
    eligible = [c for c in candidates if not (c.merging or c.judge or c.broker_action or c.commander)]
    if not eligible:
        return None
    return min(
        eligible,
        key=lambda c: (not c.duplicate_suspect, c.priority, c.recent_progress, -c.started_at, c.attempt_id),
    )


def readmit_held_back(state: ShedState, reservations: Sequence[Reservation], new_peak: int) -> int:
    """Memory to hold back on admission after a shed: ``readmit_gap_workers`` times the
    average expected peak of the running workers and the new one (§17.5).

    P1a-DEFAULT reading of "입장 기준과 덜어내기 기준 사이에 평균 작업자 2개분 이상의
    간격": the shed triggers are physical signals, not an H threshold, so the gap is
    applied as extra margin on the admission side while the place recovers from a
    shed (until the rest ladder resets).
    """
    if state.readmit_gap_workers <= 0:
        return 0
    peaks = [r.expected_peak for r in reservations] + [new_peak]
    return int(state.readmit_gap_workers * sum(peaks) / len(peaks))


class ShedController:
    """§17.5 stages for one place, fed one point per measurement period.

    - stage 1: the admission memory test, a pressure/swap mode rule or a physical
      floor fails, judged without a new worker. Admission stops at this place.
    - stage 2: stage 1 held 3 minutes and worsening (P1a-DEFAULT: H on the Mac /
      MemAvailable on Linux lower than when stage 1 began, or a higher Mac pressure
      level / Linux PSI memory some). New work goes elsewhere. Sticky while stage 1 holds.
    - stage 3: critical pressure, swap-in above the baseline by > 20 MB/s for 60 s,
      compressor ratio >= 0.85, Linux PSI memory full >= 5 % for 30 s, or an OOM kill.
      ``shed_now`` every 20 s; the caller sheds one (``pick_victim``) and calls
      ``record_shed``.
    - Re-admission needs the stage-1 conditions clear for 60 s, and after a shed a rest
      of 5, 10, then 20 minutes; the extra margin of ``readmit_held_back`` applies too.
    """

    def __init__(
        self,
        place: str,
        *,
        mode: Mode = Mode.MAX,
        baseline: SwapBaseline = NO_BASELINE,
        period_s: float | None = None,
    ) -> None:
        self.place = place
        self.mode = mode
        self.baseline = baseline
        self.period_s = period_s
        self._window: deque[Point] = deque()
        self._stage1_since: float | None = None
        self._stage1_ref: tuple[float, float] | None = None
        self._stage2 = False
        self._clear_since: float | None = None
        self._swapin_high_since: float | None = None
        self._psi_full_since: float | None = None
        self._prev_oom: int | None = None
        self._oom_until: float | None = None
        self._in_stage3 = False
        self._episode_counted = False
        self._episodes = 0
        self._last_shed: float | None = None
        self._rest_until: float | None = None
        self._last_stage = 0
        self._last_update: float | None = None

    @property
    def window(self) -> tuple[Point, ...]:
        """The last hour of points, to pass to ``decide_mac`` / ``decide_linux``."""
        return tuple(self._window)

    def _severity(self, p: Point) -> tuple[float, float]:
        """(headroom, badness) used for "worsening"; lower headroom or higher badness is worse."""
        if isinstance(p, MacPoint):
            return float(p.h), float(_PRESSURE_RANK.get(p.pressure, 3))
        return float(p.mem_available or 0), float(p.psi_mem_some or 0.0)

    def _stage1(self, point: Point, now: float, reservations: Sequence[Reservation]) -> Decision:
        pts = list(self._window)
        if isinstance(point, MacPoint):
            macs = [p for p in pts if isinstance(p, MacPoint)]
            return _evaluate_mac(
                macs,
                reservations,
                new_peak=0,
                mode=self.mode,
                now=now,
                held_back=0,
                baseline=self.baseline,
                new_procs=0,
                full=False,
            )
        linux = [p for p in pts if isinstance(p, LinuxPoint)]
        return _evaluate_linux(
            linux,
            reservations,
            new_peak=0,
            now=now,
            period_s=self.period_s or LINUX_LOCAL_PERIOD_S,
            held_back=0,
            new_disk=0,
            new_cpu=0.0,
            new_procs=0,
            full=False,
        )

    def _held(self, cond: bool, since: float | None, now: float) -> float | None:
        if not cond:
            return None
        return now if since is None else since

    def _stage3_reasons(self, p: Point, now: float) -> list[str]:
        reasons: list[str] = []
        if isinstance(p, MacPoint):
            if p.pressure == "critical":
                reasons.append("메모리 압박 긴급")
            if p.compressor_ratio is not None and p.compressor_ratio >= COMPRESSOR_SHED:
                reasons.append(f"압축 공간 사용률 {p.compressor_ratio:.0%} ≥ {COMPRESSOR_SHED:.0%}")
            high = (
                p.swapin_bps is not None
                and p.swapin_bps - self.baseline.swapin_bps > SWAPIN_SHED_OVER_BASELINE_BPS
            )
            self._swapin_high_since = self._held(high, self._swapin_high_since, now)
            if self._swapin_high_since is not None and now - self._swapin_high_since >= SWAPIN_SHED_HOLD_S:
                reasons.append(f"스왑 읽기가 {SWAPIN_SHED_HOLD_S:.0f}초 넘게 빠름")
        else:
            full = p.psi_mem_full is not None and p.psi_mem_full >= PSI_MEMORY_FULL_SHED
            self._psi_full_since = self._held(full, self._psi_full_since, now)
            if self._psi_full_since is not None and now - self._psi_full_since >= PSI_FULL_SHED_HOLD_S:
                reasons.append(f"메모리 PSI full ≥ {PSI_MEMORY_FULL_SHED:g}%가 {PSI_FULL_SHED_HOLD_S:.0f}초")
            if p.oom_kill is not None:
                if self._prev_oom is not None:
                    before, after = self._prev_oom, p.oom_kill
                    if (after if after < before else after - before) > 0:
                        self._oom_until = now + OOM_STAGE3_HOLD_S
                self._prev_oom = p.oom_kill
            if self._oom_until is not None and now < self._oom_until:
                reasons.append("OOM 발생")
        return reasons

    def update(self, point: Point, now: float, *, reservations: Sequence[Reservation] = ()) -> ShedState:
        """Feed the newest point of this place (same kind every time)."""
        self._window.append(point)
        while self._window and self._window[0].ts < now - SWAP_GROWTH_LOOKBACK_S:
            self._window.popleft()

        s3 = self._stage3_reasons(point, now)
        d1 = self._stage1(point, now, reservations)
        s1 = d1.reasons_ko
        broken = bool(s1 or s3)
        if broken:
            if self._stage1_since is None:
                self._stage1_since = now
                self._stage1_ref = self._severity(point)
            self._clear_since = None
            held = now - self._stage1_since >= STAGE2_HOLD_S
            if held and self._stage1_ref is not None:
                room, bad = self._severity(point)
                if room < self._stage1_ref[0] or bad > self._stage1_ref[1]:
                    self._stage2 = True
        else:
            if self._stage1_since is not None:
                self._clear_since = now
            self._stage1_since = None
            self._stage1_ref = None
            self._stage2 = False

        stage = 3 if s3 else 2 if self._stage2 else 1 if s1 else 0
        if stage == 3 and not self._in_stage3:
            self._in_stage3 = True
            self._episode_counted = False
        elif stage < 3:
            self._in_stage3 = False

        shed_now = stage == 3 and (self._last_shed is None or now - self._last_shed >= SHED_INTERVAL_S)
        clearing = self._clear_since is not None and now - self._clear_since < READMIT_CLEAR_S
        resting = self._rest_until is not None and now < self._rest_until
        reasons = list(dict.fromkeys([*s3, *s1]))
        if not broken and clearing:
            reasons.append(f"압박이 풀린 지 {now - self._clear_since:.0f}초: {READMIT_CLEAR_S:.0f}초 기다림")
        if resting:
            reasons.append(f"덜어낸 뒤 쉬는 중: {math.ceil((self._rest_until - now) / 60)}분 남음")
        recovering = self._last_shed is not None and now - self._last_shed <= SHED_REST_RESET_S
        margin, reserve = d1.numbers.get("margin"), d1.numbers.get("reserve")
        margin_short = margin is not None and reserve is not None and margin < reserve
        self._last_stage, self._last_update = stage, now
        return ShedState(
            stage=stage,
            admit_stopped=broken or clearing or resting,
            shed_now=shed_now,
            reasons_ko=tuple(reasons),
            rest_until=self._rest_until if resting else None,
            readmit_gap_workers=READMIT_GAP_WORKERS if recovering else 0,
            pressured=bool(s3) or len(s1) > int(margin_short),
        )

    def on_missing(self, now: float) -> ShedState | None:
        """No point could be read this period. None (no data, admission closed) unless
        the last point read put the place at stage 3: then shedding goes on at the §17.5
        pace for at most ``MISSING_STAGE3_HOLD_S``, since a sampler that times out is most
        likely while the place thrashes."""
        if self._last_stage != 3 or self._last_update is None:
            return None
        if now - self._last_update > MISSING_STAGE3_HOLD_S:
            return None
        shed_now = self._last_shed is None or now - self._last_shed >= SHED_INTERVAL_S
        resting = self._rest_until is not None and now < self._rest_until
        return ShedState(
            stage=3,
            admit_stopped=True,
            shed_now=shed_now,
            reasons_ko=(_MISSING_STAGE3_KO,),
            rest_until=self._rest_until if resting else None,
            readmit_gap_workers=READMIT_GAP_WORKERS,
            pressured=True,
        )

    def record_shed(self, now: float) -> None:
        """The caller shed one attempt at ``now`` (SIGINT -> snapshot -> requeue, §17.5)."""
        if self._last_shed is not None and now - self._last_shed > SHED_REST_RESET_S:
            self._episodes = 0
        if not self._episode_counted:
            self._episodes += 1
            self._episode_counted = True
        rest = SHED_REST_S[min(self._episodes, len(SHED_REST_S)) - 1]
        self._last_shed = now
        self._rest_until = max(self._rest_until or 0.0, now + rest)
