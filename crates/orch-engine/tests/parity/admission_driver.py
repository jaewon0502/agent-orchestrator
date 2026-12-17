"""Python side of the admission parity test (crates/orch-engine/tests/admission_parity.rs).

Builds seeded cases and prints, as JSON, each with the frozen reference's answer:
- the constants, ``percentile``, ``prior_peak``, ``expected_peak``, ``mac_vm_held_back``,
  ``pick_victim`` and ``readmit_held_back``;
- ``decide_mac`` and ``decide_linux`` on generated windows of points;
- ``AdmissionGate`` and ``ShedController`` driven through generated sequences of calls,
  with every answer they give.

Usage: python3 -I admission_driver.py <repository>/src
"""

from __future__ import annotations

import json
import random
import sys
from typing import Any

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 2:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

from orch import admission as a  # noqa: E402
from orch.model import CardKind  # noqa: E402

rng = random.Random(20261214)
GiB, MB = a.GiB, a.MB
PRESSURES = ["normal", "normal", "normal", "warn", "warn", "critical", "unknown"]


def maybe(v: Any, p: float = 0.15) -> Any:
    return None if rng.random() < p else v


def money(lo: float, hi: float) -> int:
    """A byte size between lo and hi GiB, sometimes a round number of quarter GiB."""
    if rng.random() < 0.2:
        return int(rng.randrange(int(lo * 4), int(hi * 4) + 1) * GiB // 4)
    return rng.randrange(int(lo * GiB), int(hi * GiB) + 1)


def mac_point(ts: float, base: dict[str, Any]) -> a.MacPoint:
    return a.MacPoint(
        ts=ts,
        h=max(0, base["h"] + rng.randrange(-GiB // 2, GiB // 2)),
        pressure=base["pressure"] if rng.random() < 0.9 else rng.choice(PRESSURES),
        swapin_bps=maybe(max(0.0, base["swapin"] + rng.uniform(-2, 2) * MB)),
        swapout_bps=maybe(max(0.0, base["swapout"] + rng.uniform(-1, 1) * MB)),
        swap_used=maybe(base["swap_used"] + rng.randrange(0, 200) * MB),
        swap_growth_per_min=maybe(rng.choice([0.0, 10.0 * MB, 49.0 * MB, 60.0 * MB, 51.5 * MB])),
        compressor_ratio=maybe(round(min(1.0, max(0.0, base["comp"] + rng.uniform(-0.05, 0.05))), 3)),
        disk_free=maybe(base["disk"]),
        load1=maybe(round(rng.uniform(0, base.get("load", 3.0)) * base["ncpu"], 2)),
        ncpu=maybe(base["ncpu"]),
        user_procs=maybe(rng.randrange(0, 3000)),
        proc_limit=maybe(rng.choice([0, 2666, 4000])),
        vm_running=maybe(rng.random() < 0.5),
        vm_footprint=maybe(money(0, 4)),
    )


def linux_point(ts: float, base: dict[str, Any]) -> a.LinuxPoint:
    return a.LinuxPoint(
        ts=ts,
        mem_available=maybe(max(0, base["avail"] + rng.randrange(-GiB // 2, GiB // 2)), 0.1),
        mem_total=maybe(base["total"]),
        swap_total=rng.choice([None, 0, 0, 2 * GiB]) if rng.random() < 0.1 else base["swap"],
        psi_mem_some=maybe(round(max(0.0, base["some"] + rng.uniform(-2, 2)), 2)),
        psi_mem_full=maybe(round(max(0.0, base["full"] + rng.uniform(-0.5, 0.5)), 2)),
        psi_cpu_some=maybe(round(rng.uniform(0, 40), 2)),
        disk_free=maybe(base["disk"]),
        oom_kill=maybe(base["oom"]),
        cgroup_high_increase=rng.choice([0] * 12 + [1, 3]),
        load1=maybe(round(rng.uniform(0, base.get("load", 2.5)) * base["ncpu"], 2)),
        ncpu=maybe(base["ncpu"]),
        user_procs=maybe(rng.randrange(0, 3000)),
        proc_limit=maybe(rng.choice([0, 2666, 4000])),
    )


def mac_base() -> dict[str, Any]:
    if rng.random() < 0.35:  # a calm place, so admissions happen too
        return {
            "h": money(6, 16),
            "pressure": "normal",
            "swapin": 0.0,
            "swapout": 0.0,
            "swap_used": money(0, 1),
            "comp": 0.2,
            "disk": money(30, 60),
            "ncpu": 16,
            "load": 1.4,
        }
    return {
        "h": money(0, 12),
        "pressure": rng.choice(PRESSURES),
        "swapin": rng.choice([0.0, 1.0, 3.0, 25.0, 40.0]) * MB,
        "swapout": rng.choice([0.0, 1.0, 3.0]) * MB,
        "swap_used": money(0, 8),
        "comp": rng.choice([0.2, 0.5, 0.69, 0.7, 0.75, 0.86, 0.9]),
        "disk": money(4, 40),
        "ncpu": rng.choice([1, 8, 10, 16]),
    }


def linux_base() -> dict[str, Any]:
    if rng.random() < 0.35:
        return {
            "avail": money(12, 30),
            "total": 64 * GiB,
            "swap": 2 * GiB,
            "some": 0.0,
            "full": 0.0,
            "disk": money(30, 60),
            "oom": 0,
            "ncpu": 32,
            "load": 1.4,
        }
    return {
        "avail": money(0, 24),
        "total": rng.choice([8, 16, 64, 128]) * GiB,
        "swap": rng.choice([0, 0, 2 * GiB, None]),
        "some": rng.choice([0.0, 2.0, 4.9, 5.0, 8.0]),
        "full": rng.choice([0.0, 0.3, 0.5, 4.0, 5.0, 7.0]),
        "disk": money(4, 40),
        "oom": rng.randrange(0, 5),
        "ncpu": rng.choice([1, 4, 32]),
    }


def window(kind: str) -> tuple[list[Any], float]:
    n = rng.choice([0, 1, 2, 5, 20, 60, 120])
    period = 2.0 if kind == "mac" else rng.choice([2.0, 5.0])
    ts = rng.uniform(1_000, 2_000)
    pts = []
    base = mac_base() if kind == "mac" else linux_base()
    for _ in range(n):
        ts += period + rng.choice([0.0, 0.0, 0.25, -0.5, 30.0]) if rng.random() < 0.95 else 0.0
        pts.append(mac_point(round(ts, 3), base) if kind == "mac" else linux_point(round(ts, 3), base))
        if rng.random() < 0.05:
            base = mac_base() if kind == "mac" else linux_base()
    if rng.random() < 0.1:
        rng.shuffle(pts)
    last = max((p.ts for p in pts), default=1_000.0)
    now = last + rng.choice([0.0, 0.5, 2.0, 5.9, 6.0, 6.1, 15.0, 16.0, -3.0])
    return pts, round(now, 3)


def reservations(linux: bool) -> list[a.Reservation]:
    out = []
    for i in range(rng.choice([0, 0, 1, 2, 4])):
        peak = money(0.5, 4)
        out.append(
            a.Reservation(
                attempt_id=f"r{i}",
                expected_peak=peak,
                current=rng.choice([0, peak // 2, peak, peak + GiB]),
                memory_max=rng.choice([None, peak, 2 * peak]) if linux else None,
            )
        )
    return out


def jpoint(p: Any) -> dict[str, Any]:
    return dict(p.__dict__)


def jres(rs: list[a.Reservation]) -> list[list[Any]]:
    return [[r.attempt_id, r.expected_peak, r.current, r.memory_max] for r in rs]


def jdecision(d: a.Decision) -> dict[str, Any]:
    return {"admit": d.admit, "reasons": list(d.reasons_ko), "numbers": list(d.numbers.items())}


def jbase(b: a.SwapBaseline) -> list[float]:
    return [b.swapin_bps, b.swapout_bps, b.growth_per_min]


BASELINES = [
    a.NO_BASELINE,
    a.SwapBaseline(swapin_bps=1.0 * MB, swapout_bps=0.5 * MB, growth_per_min=20.0 * MB),
]

mac_cases = []
for _ in range(1500):
    pts, now = window("mac")
    rs = reservations(False)
    new_peak = rng.choice([0, money(0.5, 3)])
    mode = rng.choice(list(a.Mode))
    held = rng.choice([0, 0, money(0, 2)])
    base = rng.choice(BASELINES)
    procs = rng.choice([0, a.NEW_WORKER_PROCS, 500])
    d = a.decide_mac(pts, rs, new_peak, mode, now, held_back=held, baseline=base, new_procs=procs)
    mac_cases.append(
        {
            "points": [jpoint(p) for p in pts],
            "reservations": jres(rs),
            "new_peak": new_peak,
            "mode": mode.value,
            "now": now,
            "held_back": held,
            "baseline": jbase(base),
            "new_procs": procs,
            "got": jdecision(d),
        }
    )

linux_cases = []
for _ in range(1500):
    pts, now = window("linux")
    rs = reservations(True)
    new_peak = rng.choice([0, money(0.5, 3)])
    ask = {
        "period_s": rng.choice([a.LINUX_LOCAL_PERIOD_S, a.LINUX_REMOTE_PERIOD_S]),
        "held_back": rng.choice([0, 0, money(0, 2)]),
        "new_disk": rng.choice([0, a.NEW_WORKER_DISK_PRIOR]),
        "new_cpu": rng.choice([0.0, a.NEW_WORKER_CPU_PRIOR, 2.5]),
        "new_procs": rng.choice([0, a.NEW_WORKER_PROCS]),
    }
    d = a.decide_linux(pts, rs, new_peak, now, **ask)
    linux_cases.append(
        {
            "points": [jpoint(p) for p in pts],
            "reservations": jres(rs),
            "new_peak": new_peak,
            "now": now,
            "ask": ask,
            "got": jdecision(d),
        }
    )

percentiles = []
for _ in range(1000):
    vals = [rng.randrange(0, 50) for _ in range(rng.randrange(1, 30))]
    p = rng.choice([0, 1, 10, 50, 89.9, 90, 99, 100, 150])
    percentiles.append([vals, p, a.percentile(vals, p)])

priors = []
for harness in ["claude", "agy", "codex", ""]:
    for kind in CardKind:
        for tests in [None, True, False]:
            for builds in [None, True, False]:
                priors.append(
                    [harness, kind.value, tests, builds, a.prior_peak(harness, kind, tests, builds)]
                )

peaks = []
for _ in range(1000):
    obs = [money(0, 4) for _ in range(rng.choice([0, 5, 19, 20, 21, 50]))]
    drops = [money(0, 6) for _ in range(rng.choice([0, 19, 20, 40]))]
    prior = money(1, 3)
    peaks.append([obs, prior, drops, a.expected_peak(obs, prior, h_drops=drops)])

vm = []
for _ in range(300):
    p = a.MacPoint(
        ts=0.0,
        h=0,
        pressure="normal",
        vm_running=rng.choice([None, True, False]),
        vm_footprint=maybe(money(0, 6)),
    )
    size = rng.choice([0, -1, 4 * GiB, money(0, 8)])
    vm.append([p.vm_running, p.vm_footprint, size, a.mac_vm_held_back(p, size)])

victims = []
for _ in range(2000):
    cands = []
    for i in range(rng.choice([0, 1, 2, 3, 6])):
        cands.append(
            a.ShedCandidate(
                attempt_id=rng.choice(["a", "b", "c", f"x{i}"]),
                started_at=rng.choice([10.0, 20.0, 20.0, 30.5]),
                priority=rng.choice([0, 0, 1, -1]),
                recent_progress=rng.choice([0.0, 1.0, 1.0, 2.5]),
                duplicate_suspect=rng.random() < 0.2,
                merging=rng.random() < 0.1,
                judge=rng.random() < 0.1,
                broker_action=rng.random() < 0.05,
                commander=rng.random() < 0.05,
            )
        )
    got = a.pick_victim(cands)
    victims.append([[dict(c.__dict__) for c in cands], None if got is None else cands.index(got)])

held_backs = []
for _ in range(500):
    rs = reservations(False)
    gap = rng.choice([0, -1, 1, 2])
    state = a.ShedState(stage=0, admit_stopped=False, shed_now=False, readmit_gap_workers=gap)
    new_peak = money(0, 3)
    held_backs.append([jres(rs), gap, new_peak, a.readmit_held_back(state, rs, new_peak)])

gates = []
for _ in range(300):
    g = a.AdmissionGate()
    now = 0.0
    ops = []
    for _ in range(rng.randrange(1, 40)):
        now += rng.choice([0.0, 1.0, 5.0, 29.0, 30.0, 31.0, 90.0])
        aid = rng.choice(["a", "b", "c"])
        op = rng.choice(["admit", "stable", "stable", "unstable", "ended", "may", "may", "may"])
        if op == "admit":
            g.record_admit(aid, now)
            ops.append([op, aid, now, None])
        elif op == "stable":
            g.record_stable(aid, now)
            ops.append([op, aid, now, None])
        elif op == "unstable":
            g.record_unstable(aid)
            ops.append([op, aid, now, None])
        elif op == "ended":
            g.record_ended(aid)
            ops.append([op, aid, now, None])
        else:
            ops.append([op, aid, now, g.may_decide(now)])
    gates.append(ops)


def jstate(s: a.ShedState | None) -> dict[str, Any] | None:
    if s is None:
        return None
    return {
        "stage": s.stage,
        "admit_stopped": s.admit_stopped,
        "shed_now": s.shed_now,
        "reasons": list(s.reasons_ko),
        "rest_until": s.rest_until,
        "readmit_gap_workers": s.readmit_gap_workers,
        "pressured": s.pressured,
    }


sheds = []
for _ in range(250):
    kind = rng.choice(["mac", "linux"])
    mode = rng.choice(list(a.Mode))
    base = rng.choice(BASELINES)
    period = None if kind == "mac" else rng.choice([None, 2.0, 5.0])
    ctl = a.ShedController("p", mode=mode, baseline=base, period_s=period)
    step = 2.0 if kind == "mac" else (period or 2.0)
    now = rng.uniform(0, 100)
    state = mac_base() if kind == "mac" else linux_base()
    rs = reservations(kind == "linux")
    ops = []
    for _ in range(rng.choice([20, 60, 200, 300])):
        now = round(now + step + rng.choice([0.0, 0.0, 0.0, 0.5, 40.0, 700.0]) * (rng.random() < 0.1), 3)
        if rng.random() < 0.08:
            state = mac_base() if kind == "mac" else linux_base()
        if rng.random() < 0.03 and kind == "linux":
            state["oom"] += rng.choice([1, -state["oom"]])
        r = rng.random()
        if r < 0.06:
            ops.append(["missing", now, None, None, jstate(ctl.on_missing(now))])
            continue
        if r < 0.09:
            ctl.record_shed(now)
            ops.append(["shed", now, None, None, None])
            continue
        p = mac_point(now, state) if kind == "mac" else linux_point(now, state)
        got = ctl.update(p, now, reservations=rs)
        ops.append(["update", now, jpoint(p), jres(rs), jstate(got)])
        if got.shed_now and rng.random() < 0.7:
            ctl.record_shed(now)
            ops.append(["shed", now, None, None, None])
    sheds.append({"kind": kind, "mode": mode.value, "baseline": jbase(base), "period_s": period, "ops": ops})

json.dump(
    {
        "constants": {
            "reserve": {m.value: a.RESERVE_BYTES[m] for m in a.Mode},
            "admit_pressure": {m.value: sorted(a.ADMIT_PRESSURE[m]) for m in a.Mode},
            "numbers": [
                a.SWAP_RATE_ADMIT_BPS,
                a.SWAP_GROWTH_ADMIT_PER_MIN,
                a.COMPRESSOR_ADMIT_STOP,
                a.COMPRESSOR_SHED,
                a.MAC_DISK_FLOOR,
                a.DISK_SWAP_GROWTH_FACTOR,
                a.SWAP_GROWTH_LOOKBACK_S,
                a.LOAD_PER_CPU_ADMIT,
                a.PROC_LIMIT_SHARE,
                a.NEW_WORKER_PROCS,
                a.H_WINDOW_S,
                a.H_PERCENTILE,
                a.RATE_WINDOW_S,
                a.STALE_PERIODS,
                a.MAC_PERIOD_S,
                a.LINUX_LOCAL_PERIOD_S,
                a.LINUX_REMOTE_PERIOD_S,
                a.LINUX_RESERVE_MIN,
                a.LINUX_RESERVE_RAM_SHARE,
                a.LINUX_DISK_FLOOR,
                a.NEW_WORKER_DISK_PRIOR,
                a.NEW_WORKER_CPU_PRIOR,
                a.CGROUP_HIGH_LOOKBACK_S,
                a.PSI_MEMORY_SOME_ADMIT,
                a.PSI_MEMORY_FULL_ADMIT,
                a.PSI_MEMORY_FULL_SHED,
                a.PSI_CPU_SOME_ADMIT,
                a.LEARN_MIN_SAMPLES,
                a.LEARN_PERCENTILE,
                a.LEARN_MARGIN,
                a.PRIOR_UNKNOWN_HARNESS,
                a.PRIOR_TEST_EXTRA,
                a.PRIOR_BUILD_EXTRA,
                a.STABLE_S,
                a.MAX_WAIT_S,
                a.STAGE2_HOLD_S,
                a.SWAPIN_SHED_OVER_BASELINE_BPS,
                a.SWAPIN_SHED_HOLD_S,
                a.PSI_FULL_SHED_HOLD_S,
                a.OOM_STAGE3_HOLD_S,
                a.SHED_INTERVAL_S,
                a.READMIT_CLEAR_S,
                *a.SHED_REST_S,
                a.SHED_REST_RESET_S,
                a.READMIT_GAP_WORKERS,
                a.MISSING_STAGE3_HOLD_S,
            ],
            "prior_headless": sorted(a.PRIOR_HEADLESS_BYTES.items()),
        },
        "percentiles": percentiles,
        "priors": priors,
        "peaks": peaks,
        "vm": vm,
        "victims": victims,
        "held_backs": held_backs,
        "mac": mac_cases,
        "linux": linux_cases,
        "gates": gates,
        "sheds": sheds,
    },
    sys.stdout,
)
