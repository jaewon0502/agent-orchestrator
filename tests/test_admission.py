"""Admission and shedding with fake measurements (DESIGN §14 P1a, §17.3, §17.5).

All numbers are synthetic; the clock is a plain float passed in.
"""

import ast
import re
from pathlib import Path

import pytest

from orch import admission as adm
from orch.admission import (
    GB,
    MB,
    RESERVE_BYTES,
    STABLE_S,
    AdmissionGate,
    GiB,
    LinuxPoint,
    MacPoint,
    Mode,
    Reservation,
    ShedCandidate,
    ShedController,
    SwapBaseline,
    decide_linux,
    decide_mac,
    expected_peak,
    linux_point,
    mac_point,
    percentile,
    pick_victim,
    prior_peak,
    readmit_held_back,
)
from orch.classify import RunFacts, classify
from orch.measure.linux import CgroupSample, LinuxSample
from orch.measure.mac import MacSample, headroom
from orch.model import CardKind
from orch.types import Outcome

SRC = Path(__file__).resolve().parents[1] / "src" / "orch"
IDLE = 300 * MB
PEAK = prior_peak("claude", CardKind.BUILD)


def mp(ts: float, h: int, pressure: str = "normal", **kw) -> MacPoint:
    base = dict(
        swapin_bps=0.0,
        swapout_bps=0.0,
        swap_used=0,
        swap_growth_per_min=0.0,
        compressor_ratio=0.2,
        disk_free=200 * GiB,
        load1=1.0,
        ncpu=8,
        user_procs=300,
        proc_limit=4000,
    )
    base.update(kw)
    return MacPoint(ts=ts, h=h, pressure=pressure, **base)


def series(t0: float, t1: float, h: int, step: float = 2.0, **kw) -> list[MacPoint]:
    out, t = [], t0
    while t <= t1:
        out.append(mp(t, h, **kw))
        t += step
    return out


def lp(ts: float, avail: int, **kw) -> LinuxPoint:
    base = dict(
        mem_total=32 * GiB,
        swap_total=8 * GiB,
        psi_mem_some=0.0,
        psi_mem_full=0.0,
        psi_cpu_some=0.0,
        disk_free=100 * GiB,
        oom_kill=0,
        load1=1.0,
        ncpu=8,
    )
    base.update(kw)
    return LinuxPoint(ts=ts, mem_available=avail, **base)


# ------------------------------------------------------------------ helpers


def test_percentile_nearest_rank():
    vals = list(range(1, 101))
    assert percentile(vals, 10) == 10
    assert percentile(vals, 90) == 90
    assert percentile([5], 10) == 5
    with pytest.raises(ValueError):
        percentile([], 10)


def test_prior_peak_table():
    assert prior_peak("claude", CardKind.PLAN) == GiB
    assert prior_peak("agy", CardKind.TEST) == GiB + GB // 2
    assert prior_peak("claude", CardKind.BUILD) == GiB + GB // 2 + GB
    assert prior_peak("claude", CardKind.BUILD, runs_tests=False, builds=False) == GiB
    assert prior_peak("other", CardKind.PLAN) == GiB


def test_expected_peak_uses_prior_until_20_samples():
    assert expected_peak([2 * GiB] * 19, GiB) == GiB
    learned = expected_peak([2 * GiB] * 20, GiB)
    assert learned == int(2 * GiB * 1.2)
    # Mac: the larger of p90 + 20 % and the p90 of measured H drops.
    assert expected_peak([2 * GiB] * 20, GiB, h_drops=[4 * GiB] * 20) == 4 * GiB
    assert expected_peak([], GiB, h_drops=[4 * GiB] * 19) == GiB


def test_reservation_unreserved_never_negative():
    assert Reservation(attempt_id="A1", expected_peak=GiB, current=2 * GiB).unreserved == 0
    assert Reservation(attempt_id="A1", expected_peak=3 * GiB, current=GiB).unreserved == 2 * GiB


def test_mac_point_from_sample():
    def sample(ts, swapins, swap_used):
        return MacSample(
            ts=ts,
            page_size=16384,
            total=16 * GiB,
            wired=2 * GiB,
            active=4 * GiB,
            inactive=2 * GiB,
            free=GiB,
            speculative=0,
            purgeable=0,
            file_backed=GiB,
            anonymous=3 * GiB,
            compressor_occupied=GiB,
            compressor_stored=2 * GiB,
            pressure_level=2,
            pressure_name="warn",
            swapins=swapins,
            swapouts=0,
            swap_total=4 * GiB,
            swap_used=swap_used,
            compressor_segments=70,
            compressor_segment_limit=100,
            disk_free=50 * GiB,
            disk_path="/data",
            load1=3.0,
            ncpu=8,
            user_procs=400,
            maxprocperuid=4000,
            docker_vm_running=False,
        )

    prev, cur = sample(0.0, 0, GiB), sample(2.0, 128, GiB + 120 * MB)
    p = mac_point(cur, prev)
    assert p.h == headroom(cur).h and p.pressure == "warn"
    assert p.swapin_bps == pytest.approx(128 * 16384 / 2.0)
    assert p.swap_growth_per_min == pytest.approx(120 * MB / 2.0 * 60)
    assert p.compressor_ratio == pytest.approx(0.7) and p.proc_limit == 4000
    assert mac_point(cur).swapin_bps is None


def test_linux_point_from_sample():
    prev = LinuxSample(ts=0.0, cgroups={"w1": CgroupSample(events={"high": 1})})
    cur = LinuxSample(
        ts=5.0,
        mem_total=32 * GiB,
        mem_available=20 * GiB,
        mem_available_effective=6 * GiB,
        swap_total=0,
        psi_memory={"some": {"avg10": 1.5}, "full": {"avg10": 0.2}},
        psi_cpu={"some": {"avg10": 7.0}},
        oom_kill=3,
        disk_free=40 * GiB,
        cgroups={"w1": CgroupSample(events={"high": 3}), "w2": CgroupSample(events={"high": 4})},
    )
    p = linux_point(cur, prev)
    assert p.mem_available == 6 * GiB  # the container view wins (§17.2)
    assert (p.psi_mem_some, p.psi_mem_full, p.psi_cpu_some) == (1.5, 0.2, 7.0)
    assert p.cgroup_high_increase == 2 + 4  # a cgroup first seen counts whole
    assert linux_point(cur).cgroup_high_increase == 0


# ------------------------------------------------- (a) eight or more, no fixed cap


def run_admission(h0: int, duration: float, *, reserve_peaks: bool = True, point=mp):
    """Admit one by one through the gate; workers sit at IDLE footprint.

    reserve_peaks=False is the counterfactual where admission only sees current use.
    """
    gate = AdmissionGate()
    ctl = ShedController("mac")
    running: list[Reservation] = []
    admitted_at: dict[str, float] = {}
    times: list[float] = []
    last_refusal = None
    t = 0.0
    while t <= duration:
        h = h0 - sum(r.current for r in running)
        state = ctl.update(point(t, h), t, reservations=running)
        assert state.stage == 0, state
        for aid, at in admitted_at.items():
            if t - at >= 10:
                gate.record_stable(aid, t)
        if not state.admit_stopped and gate.may_decide(t):
            new_peak = PEAK if reserve_peaks else IDLE
            held = readmit_held_back(state, running, new_peak)
            d = decide_mac(ctl.window, running, new_peak, Mode.MAX, t, held_back=held)
            if d.admit:
                aid = f"A{len(running) + 1}"
                peak = PEAK if reserve_peaks else IDLE
                running.append(Reservation(attempt_id=aid, expected_peak=peak, current=IDLE))
                gate.record_admit(aid, t)
                admitted_at[aid] = t
                times.append(t)
            else:
                last_refusal = d
        t += 2.0
    return running, times, last_refusal, ctl, t


def test_ample_headroom_reaches_eight_or_more_one_by_one():
    running, times, refusal, _, _ = run_admission(64 * GiB, 1800.0)
    assert len(running) >= 8
    # One at a time: the gate held each next decision until the last worker was stable 30 s.
    assert all(b - a >= STABLE_S for a, b in zip(times, times[1:], strict=False))
    # When it stopped, memory stopped it, not a count.
    assert refusal is not None
    assert all(r.startswith("메모리 여유 부족") for r in refusal.reasons_ko)


def test_no_fixed_count_identifiers_in_router_or_admission():
    banned = re.compile(r"max_?workers|concurren|max_?concurrent|parallelism|slots|max_?running|worker_?cap")
    for name in ("admission.py", "router.py"):
        tree = ast.parse((SRC / name).read_text())
        idents: set[str] = set()
        for node in ast.walk(tree):
            if isinstance(node, ast.Name):
                idents.add(node.id)
            elif isinstance(node, ast.Attribute):
                idents.add(node.attr)
            elif isinstance(node, ast.FunctionDef | ast.ClassDef):
                idents.add(node.name)
            elif isinstance(node, ast.arg):
                idents.add(node.arg)
        assert not [i for i in idents if banned.search(i.lower())], name


# ------------------------------------------- (b) fake urgent pressure: stop and shed


def test_fake_critical_pressure_stops_admission_and_sheds_the_newest():
    ctl = ShedController("mac")
    for p in series(0, 58, 20 * GiB):
        assert ctl.update(p, p.ts).stage == 0
    st = ctl.update(mp(60, 20 * GiB, pressure="critical"), 60)
    assert st.stage == 3 and st.admit_stopped and st.shed_now
    assert "메모리 압박 긴급" in st.reasons_ko

    d = decide_mac(ctl.window, [], GiB, Mode.MAX, 60)
    assert not d.admit and "메모리 압박 긴급" in d.reasons_ko

    cands = [ShedCandidate(attempt_id=f"A{i}", started_at=float(i * 100)) for i in range(1, 4)]
    assert pick_victim(cands).attempt_id == "A3"

    # The shed attempt ends as resource_pressure and does not count (§5, §17.5).
    c = classify([], RunFacts(harness="claude", killed_by_manager=True, shed_by_manager=True), now=60)
    assert c.outcome is Outcome.RESOURCE_PRESSURE and not c.counts_as_failure


def test_pick_victim_order_and_protected_attempts():
    a = ShedCandidate(attempt_id="A1", started_at=0, priority=1, recent_progress=5)
    b = ShedCandidate(attempt_id="A2", started_at=10, priority=0, recent_progress=5)
    c = ShedCandidate(attempt_id="A3", started_at=20, priority=0, recent_progress=1)
    d = ShedCandidate(attempt_id="A4", started_at=5, priority=5, recent_progress=9, duplicate_suspect=True)
    assert pick_victim([a, b, c, d]).attempt_id == "A4"  # duplicate suspect first
    assert pick_victim([a, b, c]).attempt_id == "A3"  # lower priority, then less progress
    assert pick_victim([a, b]).attempt_id == "A2"
    newest_merging = ShedCandidate(attempt_id="A9", started_at=99, merging=True)
    judge = ShedCandidate(attempt_id="A8", started_at=98, judge=True)
    broker = ShedCandidate(attempt_id="A7", started_at=97, broker_action=True)
    cmd = ShedCandidate(attempt_id="A6", started_at=96, commander=True)
    assert pick_victim([newest_merging, judge, broker, cmd]) is None
    assert pick_victim([a, newest_merging]).attempt_id == "A1"


# -------------------------------- (c) everyone jumps to the expected peak at once


def toy_point(h0: int):
    """A toy Mac: pressure and compressor follow H."""

    def point(ts: float, h: int) -> MacPoint:
        if h > GiB:
            pressure, comp = "normal", 0.3
        elif h > 0:
            pressure, comp = "warn", 0.6
        else:
            pressure, comp = "critical", 0.9
        return mp(ts, h, pressure=pressure, compressor_ratio=comp)

    return point


def test_simultaneous_jump_to_expected_peak_does_not_overcommit():
    h0 = 12 * GiB
    point = toy_point(h0)
    running, _, _, ctl, t = run_admission(h0, 1800.0, point=point)
    n = len(running)
    assert n >= 2
    # Two idle minutes, then every worker grows to its expected peak at once.
    for k in range(60):
        st = ctl.update(point(t + 2 * k, h0 - n * IDLE), t + 2 * k, reservations=running)
        assert st.stage == 0
    t += 120
    grown = [
        Reservation(attempt_id=r.attempt_id, expected_peak=r.expected_peak, current=PEAK) for r in running
    ]
    h_after = h0 - n * PEAK
    assert h_after >= RESERVE_BYTES[Mode.MAX] > 0
    for k in range(60):
        st = ctl.update(point(t + 2 * k, h_after), t + 2 * k, reservations=grown)
        assert st.stage < 3 and not st.shed_now


def test_without_reservations_the_same_jump_would_overcommit():
    # Counterfactual for the test above: admission that sees only current use admits
    # more workers, and their joint growth drives H below zero (stage 3).
    h0 = 12 * GiB
    point = toy_point(h0)
    reserved, _, _, _, _ = run_admission(h0, 1800.0, point=point)
    naive, _, _, ctl, t = run_admission(h0, 1800.0, reserve_peaks=False, point=point)
    assert len(naive) > len(reserved)
    h_after = h0 - len(naive) * PEAK
    assert h_after < 0
    st = ctl.update(point(t, h_after), t)
    assert st.stage == 3


# ------------------------------------------------------------- (d) normal vs max


def test_warn_pressure_admits_in_max_mode_only():
    w = series(0, 60, 20 * GiB, pressure="warn")
    assert decide_mac(w, [], GiB, Mode.MAX, 60).admit
    d = decide_mac(w, [], GiB, Mode.NORMAL, 60)
    assert not d.admit and any("경고" in r for r in d.reasons_ko)


def test_reserve_differs_by_mode():
    new = GiB
    w = series(0, 60, new + 3 * GiB // 4)  # 0.75 GiB left after the new worker
    assert decide_mac(w, [], new, Mode.MAX, 60).admit
    d = decide_mac(w, [], new, Mode.NORMAL, 60)
    assert not d.admit and any("예비분" in r for r in d.reasons_ko)
    assert d.numbers["margin"] == 3 * GiB // 4 and d.numbers["reserve"] == GiB


def test_reservations_and_held_back_are_subtracted():
    w = series(0, 60, 10 * GiB)
    running = [Reservation(attempt_id="A1", expected_peak=5 * GiB, current=GiB)]
    assert decide_mac(w, running, 5 * GiB, Mode.MAX, 60).admit  # 10 - 4 - 5 = 1 >= 0.5
    assert not decide_mac(w, running, 5 * GiB, Mode.MAX, 60, held_back=GiB).admit


def test_critical_never_admits():
    w = series(0, 60, 40 * GiB, pressure="critical")
    for mode in Mode:
        assert not decide_mac(w, [], GiB, mode, 60).admit


def test_unknown_pressure_blocks():
    w = series(0, 60, 40 * GiB, pressure="unknown")
    assert not decide_mac(w, [], GiB, Mode.MAX, 60).admit


def test_h_uses_lowest_ten_percent_of_last_three_minutes():
    w = series(0, 600, 20 * GiB)
    dip = [mp(t, GiB) for t in range(556, 580, 2)]  # 12 of 103 points in the last 3 minutes
    d = decide_mac(w + dip, [], GiB, Mode.MAX, 600)
    assert not d.admit and d.numbers["h_p10"] == GiB
    old_dip = [mp(t, GiB) for t in range(100, 120, 2)]
    assert decide_mac(w + old_dip, [], GiB, Mode.MAX, 600).admit


def test_swap_rates_and_growth_above_baseline_block():
    ok = series(0, 60, 20 * GiB)
    assert decide_mac(ok, [], GiB, Mode.MAX, 60).admit
    fast_in = series(0, 60, 20 * GiB, swapin_bps=3.0 * MB)
    d = decide_mac(fast_in, [], GiB, Mode.MAX, 60)
    assert not d.admit and any("스왑 읽기" in r for r in d.reasons_ko)
    assert decide_mac(fast_in, [], GiB, Mode.MAX, 60, baseline=SwapBaseline(swapin_bps=2.0 * MB)).admit
    fast_out = series(0, 60, 20 * GiB, swapout_bps=2.5 * MB)
    assert not decide_mac(fast_out, [], GiB, Mode.NORMAL, 60).admit
    growth = series(0, 60, 20 * GiB, swap_growth_per_min=60.0 * MB)
    assert not decide_mac(growth, [], GiB, Mode.MAX, 60).admit
    # Rates average over the last 30 s: one old burst does not block.
    burst = [mp(0, 20 * GiB, swapin_bps=50.0 * MB)] + series(2, 60, 20 * GiB)
    assert decide_mac(burst, [], GiB, Mode.MAX, 60).admit


def test_compressor_floor():
    assert decide_mac(series(0, 60, 20 * GiB, compressor_ratio=0.69), [], GiB, Mode.MAX, 60).admit
    d = decide_mac(series(0, 60, 20 * GiB, compressor_ratio=0.7), [], GiB, Mode.MAX, 60)
    assert not d.admit and any("압축" in r for r in d.reasons_ko)


def test_disk_floor_with_last_hour_swap_growth():
    assert decide_mac(series(0, 60, 20 * GiB, disk_free=17 * GiB), [], GiB, Mode.MAX, 60).admit
    assert not decide_mac(series(0, 60, 20 * GiB, disk_free=15 * GiB), [], GiB, Mode.MAX, 60).admit
    # Swap grew 10 GiB over the last hour: the floor becomes 20 GiB.
    w = [mp(0, 20 * GiB, disk_free=17 * GiB, swap_used=GiB)] + series(
        3000, 3600, 20 * GiB, disk_free=17 * GiB, swap_used=11 * GiB
    )
    d = decide_mac(w, [], GiB, Mode.MAX, 3600)
    assert not d.admit and d.numbers["disk_floor"] == 20 * GiB


def test_cpu_load_per_core():
    assert decide_mac(series(0, 60, 20 * GiB, load1=11.9), [], GiB, Mode.MAX, 60).admit
    d = decide_mac(series(0, 60, 20 * GiB, load1=12.0), [], GiB, Mode.MAX, 60)
    assert not d.admit and any("CPU" in r for r in d.reasons_ko)


def test_process_count_below_80_percent_of_limit():
    assert decide_mac(series(0, 60, 20 * GiB, user_procs=3000), [], GiB, Mode.MAX, 60).admit
    d = decide_mac(series(0, 60, 20 * GiB, user_procs=3150), [], GiB, Mode.MAX, 60)
    assert not d.admit and any("프로세스" in r for r in d.reasons_ko)


def test_missing_optional_measurements_skip_their_checks():
    w = series(
        0,
        60,
        20 * GiB,
        compressor_ratio=None,
        disk_free=None,
        load1=None,
        user_procs=None,
        swapin_bps=None,
        swapout_bps=None,
        swap_used=None,
        swap_growth_per_min=None,
    )
    assert decide_mac(w, [], GiB, Mode.MAX, 60).admit


# --------------------------------------------------------------- (e) stale data


def test_stale_mac_data_blocks():
    w = series(0, 60, 40 * GiB)
    assert decide_mac(w, [], GiB, Mode.MAX, 66).admit  # three periods of 2 s
    d = decide_mac(w, [], GiB, Mode.MAX, 66.5)
    assert not d.admit and d.reasons_ko[0].startswith("측정값이 오래됨")
    d = decide_mac([], [], GiB, Mode.MAX, 0)
    assert not d.admit and d.reasons_ko == ("측정값 없음",)


def test_stale_linux_data_uses_the_place_period():
    w = [lp(t, 20 * GiB) for t in range(0, 61, 5)]
    assert decide_linux(w, [], GiB, 75, period_s=adm.LINUX_REMOTE_PERIOD_S).admit
    assert not decide_linux(w, [], GiB, 76, period_s=adm.LINUX_REMOTE_PERIOD_S).admit
    assert not decide_linux(w, [], GiB, 67).admit  # local 2 s period


def test_stale_data_stops_admission_in_the_controller():
    ctl = ShedController("mac")
    st = ctl.update(mp(0, 40 * GiB), 10)
    assert st.admit_stopped and st.stage == 1 and not st.shed_now


# ------------------------------------------------------- (f) Linux and no swap


def test_linux_no_swap_reserve_covers_largest_memory_max_headroom():
    running = [Reservation(attempt_id="A1", expected_peak=2 * GiB, current=GiB, memory_max=3 * GiB)]
    with_swap = [lp(t, 5 * GiB) for t in range(0, 61, 2)]
    d = decide_linux(with_swap, running, 2 * GiB, 60)
    assert d.admit and d.numbers["reserve"] == int(0.03 * 32 * GiB)  # max(0.5 GiB, 3 % RAM)
    no_swap = [lp(t, 5 * GiB, swap_total=0) for t in range(0, 61, 2)]
    d = decide_linux(no_swap, running, 2 * GiB, 60)
    assert d.admit and d.numbers["reserve"] == 2 * GiB  # MemoryMax - current
    bigger = [Reservation(attempt_id="A1", expected_peak=2 * GiB, current=GiB, memory_max=3 * GiB + GiB // 2)]
    d = decide_linux(no_swap, bigger, 2 * GiB, 60)
    assert not d.admit and d.numbers["reserve"] == 2 * GiB + GiB // 2
    assert decide_linux(with_swap, bigger, 2 * GiB, 60).admit


def test_linux_reserve_floor_is_half_gib_on_small_ram():
    w = [lp(t, 2 * GiB, mem_total=4 * GiB) for t in range(0, 61, 2)]
    d = decide_linux(w, [], GiB, 60)
    assert d.numbers["reserve"] == GiB // 2 and d.admit


def test_linux_cgroup_high_is_an_early_stop_only_without_swap():
    no_swap = [lp(t, 20 * GiB, swap_total=0) for t in range(0, 61, 2)]
    no_swap[-5] = lp(52, 20 * GiB, swap_total=0, cgroup_high_increase=1)
    d = decide_linux(no_swap, [], GiB, 60)
    assert not d.admit and any("memory.high" in r for r in d.reasons_ko)
    fresh = no_swap + [lp(t, 20 * GiB, swap_total=0) for t in range(62, 121, 2)]
    assert decide_linux(fresh, [], GiB, 120).admit  # the rise is older than 60 s
    with_swap = [lp(t, 20 * GiB, cgroup_high_increase=1) for t in range(0, 61, 2)]
    assert decide_linux(with_swap, [], GiB, 60).admit


@pytest.mark.parametrize(
    ("field", "ok", "bad"),
    [("psi_mem_some", 4.9, 5.0), ("psi_mem_full", 0.4, 0.5), ("psi_cpu_some", 19.9, 20.0)],
)
def test_linux_psi_thresholds(field, ok, bad):
    good = [lp(t, 20 * GiB, **{field: ok}) for t in range(0, 61, 2)]
    worse = [lp(t, 20 * GiB, **{field: bad}) for t in range(0, 61, 2)]
    assert decide_linux(good, [], GiB, 60).admit
    d = decide_linux(worse, [], GiB, 60)
    assert not d.admit and any("PSI" in r for r in d.reasons_ko)


def test_linux_disk_floor_after_new_attempt_and_cpu_with_new_share():
    assert decide_linux([lp(60, 20 * GiB, disk_free=15 * GiB)], [], GiB, 60).admit
    assert not decide_linux([lp(60, 20 * GiB, disk_free=14 * GiB)], [], GiB, 60).admit
    # (load1 + 1 core for the new attempt) / cores < 1.5
    assert decide_linux([lp(60, 20 * GiB, load1=10.9)], [], GiB, 60).admit
    assert not decide_linux([lp(60, 20 * GiB, load1=11.0)], [], GiB, 60).admit


def test_linux_memory_by_reservation():
    w = [lp(t, 8 * GiB) for t in range(0, 61, 2)]
    running = [Reservation(attempt_id="A1", expected_peak=4 * GiB, current=GiB)]
    assert decide_linux(w, running, 4 * GiB, 60).admit  # 8 - 3 - 4 = 1 >= 0.96
    assert not decide_linux(w, running, 5 * GiB, 60).admit
    missing = [LinuxPoint(ts=60, mem_available=None)]
    assert not decide_linux(missing, [], GiB, 60).admit


# --------------------------------------------------- pacing between admissions


def test_gate_waits_for_stability_or_two_minutes():
    g = AdmissionGate()
    assert g.may_decide(0)
    g.record_admit("A1", 0)
    assert not g.may_decide(10)
    g.record_stable("A1", 10)
    assert not g.may_decide(39)
    assert g.may_decide(40)
    g.record_admit("A2", 100)
    g.record_stable("A2", 110)
    g.record_unstable("A2")
    assert not g.may_decide(150)
    assert not g.may_decide(219)
    assert g.may_decide(220)  # 2 minutes passed
    g.record_admit("A3", 300)
    g.record_ended("A3")
    assert g.may_decide(301)


# ---------------------------------------------------------- shedding stages


def test_stage_one_then_stage_two_only_when_worsening():
    running = [Reservation(attempt_id="A1", expected_peak=4 * GiB, current=GiB)]
    # H 3.2 GiB - 3 GiB unreserved = 0.2 GiB < 0.5 GiB reserve: stage 1.
    flat = ShedController("mac")
    for t in range(0, 400, 2):
        st = flat.update(mp(t, 3 * GiB + GiB // 5), t, reservations=running)
    assert st.stage == 1 and st.admit_stopped and not st.shed_now
    worse = ShedController("mac")
    for t in range(0, 400, 2):
        h = 3 * GiB + GiB // 5 - (t // 100) * (GiB // 50)
        st = worse.update(mp(t, h), t, reservations=running)
        if t < 180:
            assert st.stage == 1
    assert st.stage == 2


def test_swapin_above_baseline_held_60s_is_stage_three():
    ctl = ShedController("mac", baseline=SwapBaseline(swapin_bps=5 * MB))
    for t in range(0, 59, 2):
        st = ctl.update(mp(t, 20 * GiB, swapin_bps=26.0 * MB), t)
        assert st.stage < 3
    st = ctl.update(mp(60, 20 * GiB, swapin_bps=26.0 * MB), 60)
    assert st.stage == 3 and st.shed_now
    # 24 MB/s is only 19 MB/s above the baseline: never stage 3.
    calm = ShedController("mac", baseline=SwapBaseline(swapin_bps=5 * MB))
    for t in range(0, 200, 2):
        assert calm.update(mp(t, 20 * GiB, swapin_bps=24.0 * MB), t).stage < 3


def test_compressor_at_085_is_stage_three():
    ctl = ShedController("mac")
    assert ctl.update(mp(0, 20 * GiB, compressor_ratio=0.84), 0).stage == 1
    assert ctl.update(mp(2, 20 * GiB, compressor_ratio=0.85), 2).stage == 3


def test_linux_psi_full_held_30s_and_oom_are_stage_three():
    ctl = ShedController("vm1", period_s=adm.LINUX_REMOTE_PERIOD_S)
    for t in range(0, 30, 5):
        st = ctl.update(lp(t, 20 * GiB, psi_mem_full=6.0), t)
        assert st.stage == 1
    assert ctl.update(lp(30, 20 * GiB, psi_mem_full=6.0), 30).stage == 3

    oom = ShedController("vm2", period_s=adm.LINUX_REMOTE_PERIOD_S)
    assert oom.update(lp(0, 20 * GiB, oom_kill=4), 0).stage == 0
    st = oom.update(lp(5, 20 * GiB, oom_kill=5), 5)
    assert st.stage == 3 and st.shed_now and "OOM 발생" in st.reasons_ko
    oom.record_shed(5)
    assert oom.update(lp(10, 20 * GiB, oom_kill=5), 10).shed_now is False
    assert oom.update(lp(25, 20 * GiB, oom_kill=5), 25).stage == 0


# --------------------------------------------- (g) shed pacing, rest and re-admission


def test_shed_one_every_20s_then_rest_5_10_20_minutes():
    ctl = ShedController("mac")
    crit = dict(pressure="critical")

    def episode(t0: float) -> float:
        st = ctl.update(mp(t0, 20 * GiB, **crit), t0)
        assert st.stage == 3 and st.shed_now
        ctl.record_shed(t0)
        assert not ctl.update(mp(t0 + 10, 20 * GiB, **crit), t0 + 10).shed_now
        st = ctl.update(mp(t0 + 20, 20 * GiB, **crit), t0 + 20)
        assert st.shed_now
        ctl.record_shed(t0 + 20)
        return t0 + 20

    last = episode(0)
    for t in (22, 82, last + 299):
        st = ctl.update(mp(t, 20 * GiB), t)
        assert st.stage == 0 and st.admit_stopped
    st = ctl.update(mp(last + 300, 20 * GiB), last + 300)
    assert not st.admit_stopped and st.readmit_gap_workers == 2

    last = episode(400)
    ctl.update(mp(last + 2, 20 * GiB), last + 2)  # pressure clears right after
    assert ctl.update(mp(last + 599, 20 * GiB), last + 599).admit_stopped
    assert not ctl.update(mp(last + 600, 20 * GiB), last + 600).admit_stopped

    last = episode(1100)
    ctl.update(mp(last + 2, 20 * GiB), last + 2)
    assert ctl.update(mp(last + 1199, 20 * GiB), last + 1199).admit_stopped
    assert not ctl.update(mp(last + 1200, 20 * GiB), last + 1200).admit_stopped

    last = episode(2400)  # capped at 20 minutes
    ctl.update(mp(last + 2, 20 * GiB), last + 2)
    assert not ctl.update(mp(last + 1200, 20 * GiB), last + 1200).admit_stopped

    # An hour without shedding: the rest ladder starts over at 5 minutes.
    t0 = last + 3601
    last = episode(t0)
    ctl.update(mp(last + 2, 20 * GiB), last + 2)
    assert ctl.update(mp(last + 299, 20 * GiB), last + 299).admit_stopped
    assert not ctl.update(mp(last + 300, 20 * GiB), last + 300).admit_stopped


def test_readmission_needs_60s_clear_even_without_shedding():
    ctl = ShedController("mac", mode=Mode.NORMAL)
    for t in range(0, 31, 2):
        st = ctl.update(mp(t, 20 * GiB, pressure="warn"), t)
        assert st.stage == 1 and st.admit_stopped
    assert ctl.update(mp(32, 20 * GiB), 32).admit_stopped
    st = ctl.update(mp(91, 20 * GiB), 91)
    assert st.stage == 0 and st.admit_stopped and st.rest_until is None
    st = ctl.update(mp(92, 20 * GiB), 92)
    assert not st.admit_stopped and st.readmit_gap_workers == 0


def test_readmit_gap_holds_back_two_average_workers():
    ctl = ShedController("mac")
    ctl.update(mp(0, 20 * GiB, pressure="critical"), 0)
    ctl.record_shed(0)
    ctl.update(mp(2, 20 * GiB), 2)
    st = ctl.update(mp(400, 20 * GiB), 400)
    assert not st.admit_stopped and st.readmit_gap_workers == 2
    running = [Reservation(attempt_id="A1", expected_peak=3 * GiB, current=GiB)]
    held = readmit_held_back(st, running, GiB)
    assert held == 2 * (3 * GiB + GiB) // 2
    # The gap makes the same headroom refuse during recovery.
    w = [mp(400, 6 * GiB)]
    assert decide_mac(w, running, GiB, Mode.MAX, 400).admit
    assert not decide_mac(w, running, GiB, Mode.MAX, 400, held_back=held).admit
    quiet = ctl.update(mp(400 + 3700, 20 * GiB), 400 + 3700)
    assert readmit_held_back(quiet, running, GiB) == 0
