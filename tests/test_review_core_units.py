"""Review fixes (cluster "core"): admission, places, schema and production wiring units.

R15/R24 identity gate wiring, R25 pinned CLI re-detection, R44 measured reservations
and the §5 pressure share, R49/R61 Mac VM reserve, R50 shedding on a failing sampler,
R94 sample time stamped after the tick, R95 hosts.toml mac off, R109 ssh_target rule.
"""

from __future__ import annotations

import os
import re
import subprocess
import tomllib
from pathlib import Path

import pytest

from orch import admission as adm
from orch.admission import GiB, MacPoint, Mode, Reservation, ShedController, mac_point
from orch.control.schema import parse_hosts
from orch.human.identity import IdentityGate
from orch.human.protocol import Confirm, ErrorCode, make_request
from orch.human.server import HumanServer, PeerContext
from orch.manager import __main__ as main_mod
from orch.manager.places import Places
from orch.measure.mac import MacSample
from orch.paths import Paths
from orch.peercheck import PeerLevel
from orch.runners import remote

CODE_RE = re.compile(r"확인 코드: ([A-Z0-9]{6})")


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


# ---------------------------------------------------------------- R15 / R24


def test_production_build_has_an_identity_gate_that_completes_an_unhold(tmp_path: Path) -> None:
    written: list[tuple[str, str]] = []
    paths = Paths(tmp_path / "c", tmp_path / "s")
    m = main_mod.build(paths, tty_writer=lambda tty, text: written.append((tty, text)))
    assert isinstance(m.identity, IdentityGate)
    m.serve_socket = False
    m.start()
    try:
        # Same wiring as Manager.start(); the socket is never bound.
        srv = HumanServer(
            "/tmp/orch-review-never-bound.sock",
            m.handle,
            identity=m.identity,
            tty_of_pid=lambda pid: "/dev/ttys999",
        )
        ctx = PeerContext(pid=os.getpid(), uid=os.getuid(), level=PeerLevel.OPERATE)
        first = srv.dispatch(make_request("unhold", {"target": "L1"}), ctx)
        assert first.challenge is not None, first.error
        assert written and written[-1][0] == "/dev/ttys999"
        code = CODE_RE.search(written[-1][1]).group(1)
        confirm = Confirm(challenge_id=first.challenge.challenge_id, code=code)
        second = srv.dispatch(make_request("unhold", {"target": "L1"}, confirm=confirm), ctx)
        # Identity passed; the manager itself answered (no such lineage yet).
        assert second.error is not None
        assert second.error.code not in (
            ErrorCode.IDENTITY_UNAVAILABLE,
            ErrorCode.IDENTITY_REQUIRED,
            ErrorCode.CODE_WRONG,
        )
    finally:
        m.shutdown(timeout=5)


# ---------------------------------------------------------------- R25


class _FakeStore:
    """``cliver.CliVersions`` stand-in: hands out what the test sets (owner decision 3)."""

    def __init__(self, pinned) -> None:
        self.pinned = pinned
        self.calls: list[str] = []

    def ensure_pinned(self, capability):
        self.calls.append(capability.harness)
        if isinstance(self.pinned, BaseException):
            raise self.pinned
        return self.pinned


def test_pinned_exe_asks_the_store_each_time_so_a_replaced_copy_is_followed() -> None:
    from orch import cliver

    store = _FakeStore(cliver.Pinned(harness="claude", action="kept", exe="/store/claude/2.1.336/claude"))
    pinned = main_mod.PinnedExe(store)
    assert pinned("claude") == "/store/claude/2.1.336/claude"
    # The store keeps its copy while it is unchanged, pins the PATH CLI or goes back to
    # the previous copy otherwise (orch.cliver); the resolver never caches a dead path.
    store.pinned = cliver.Pinned(harness="claude", action="pinned", exe="/store/claude/2.1.337/claude")
    assert pinned("claude") == "/store/claude/2.1.337/claude"
    assert store.calls == ["claude", "claude"]


def test_pinned_exe_raises_with_the_store_codes_when_nothing_is_usable() -> None:
    from orch import cliver
    from orch.types import Problem

    bad = cliver.Pinned(
        harness="agy", action="refused", problems=(Problem(code="version_untested", detail="x"),)
    )
    with pytest.raises(RuntimeError, match="version_untested"):
        main_mod.PinnedExe(_FakeStore(bad))("agy")
    # A store that cannot be written is a passing problem, never a broken CLI.
    with pytest.raises(main_mod.DetectionFailed) as ei:
        main_mod.PinnedExe(_FakeStore(PermissionError("read-only")))("agy")
    assert [p.code for p in ei.value.problems] == ["exe_launch_failed"]


# ---------------------------------------------------------------- R44


def test_attempt_footprints_sum_each_process_tree_with_one_ps_call() -> None:
    ps_calls: list[list[str]] = []
    table = "100 1\n101 100\n102 101\n200 1\n300 1\n"

    def run(argv, **kw):
        ps_calls.append(argv)
        return subprocess.CompletedProcess(argv, 0, stdout=table, stderr="")

    sizes = {100: 10, 101: 20, 102: 30, 200: 5}
    now = [0.0]
    fp = main_mod.AttemptFootprints(run=run, footprint=sizes.get, clock=lambda: now[0])
    assert fp([100, 200]) == {100: 60, 200: 5}
    assert len(ps_calls) == 1 and ps_calls[0][1:] == ["-A", "-o", "pid=,ppid="]
    now[0] = 5.0
    assert fp([100]) == {100: 60}
    assert len(ps_calls) == 1  # tree reused within tree_every_s
    assert fp([300]) == {}  # nothing measurable: no value, the reservation stays whole
    now[0] = 20.0
    fp([100])
    assert len(ps_calls) == 2


def test_margin_only_stage1_is_not_pressure_for_the_timeout_rule() -> None:
    peak = 4 * GiB
    ctl = ShedController("mac", mode=Mode.MAX)
    st = ctl.update(
        mp(0.0, 4 * GiB), 0.0, reservations=[Reservation(attempt_id="A1", expected_peak=peak, current=0)]
    )
    assert st.stage == 1 and st.admit_stopped
    assert not st.pressured  # the Mac is only full by the reservations

    ctl2 = ShedController("mac", mode=Mode.MAX)
    grown = [Reservation(attempt_id="A1", expected_peak=peak, current=2 * GiB)]
    assert ctl2.update(mp(0.0, 4 * GiB), 0.0, reservations=grown).stage == 0

    ctl3 = ShedController("mac", mode=Mode.MAX)
    st3 = ctl3.update(mp(0.0, 4 * GiB, pressure="critical"), 0.0)
    assert st3.stage == 3 and st3.pressured

    ctl4 = ShedController("mac", mode=Mode.MAX)
    st4 = ctl4.update(mp(-100.0, 100 * GiB), 0.0)  # stale data
    assert st4.stage >= 1 and st4.pressured


# ---------------------------------------------------------------- R49 / R61


def _sample(**kw) -> MacSample:
    base = dict(
        ts=0.0,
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
        pressure_level=1,
        pressure_name="normal",
        swapins=0,
        swapouts=0,
        swap_total=4 * GiB,
        swap_used=GiB,
        compressor_segments=10,
        compressor_segment_limit=100,
        disk_free=50 * GiB,
        disk_path="/data",
        load1=1.0,
        ncpu=8,
        user_procs=400,
        maxprocperuid=4000,
        docker_vm_running=True,
        docker_vm_footprint=GiB // 2,
    )
    base.update(kw)
    return MacSample(**base)


def test_mac_point_keeps_the_vm_fields() -> None:
    p = mac_point(_sample())
    assert p.vm_running is True and p.vm_footprint == GiB // 2
    assert adm.mac_vm_held_back(p, 2 * GiB) == 2 * GiB - GiB // 2
    assert adm.mac_vm_held_back(p, 0) == 0
    assert adm.mac_vm_held_back(mac_point(_sample(docker_vm_running=False)), 2 * GiB) == 0


def _places(point_fn) -> Places:
    return Places(point_fn)


def test_places_hold_back_the_untouched_part_of_a_running_mac_vm() -> None:
    # H 2 GiB, new worker 1 GiB, reserve 0.5 GiB: room without the VM term.
    vm = {"running": True, "t": 0.0}

    def measure() -> MacPoint:
        return mp(vm["t"], 2 * GiB, vm_running=vm["running"], vm_footprint=GiB // 2)

    places = _places(measure)
    places.sample(0.0, [])
    assert places.admit(0.0, [], GiB).admit  # no VM configured: nothing held back

    places.vm_size = 2 * GiB  # docker_local memory_gib_hint = 2
    dec = places.admit(0.0, [], GiB)
    assert not dec.admit and dec.numbers["held_back"] == 2 * GiB - GiB // 2

    vm["running"], vm["t"] = False, 10.0
    places.sample(10.0, [])
    assert places.admit(10.0, [], GiB).admit  # VM not running: nothing held back


# ---------------------------------------------------------------- R50


def test_shedding_goes_on_for_a_while_when_the_sampler_fails_after_stage3() -> None:
    state = {"fail": False}

    def measure() -> MacPoint | None:
        if state["fail"]:
            return None
        return mp(0.0, 0, pressure="critical")

    places = _places(measure)
    sheds: list[float] = []
    for i in range(16):
        t = i * 10.0
        if t == 10.0:
            state["fail"] = True
        st = places.sample(t, [])
        if st is not None and st.shed_now:
            sheds.append(t)
            places.record_shed(t)
    assert sheds == [0.0, 20.0, 40.0, 60.0, 80.0, 100.0, 120.0]
    assert places.mac.state is None  # capped: no data and no shedding after the hold
    assert not places.admit(150.0, [], GiB).admit


def test_a_failing_sampler_without_stage3_gives_no_state() -> None:
    places = _places(lambda: None)
    assert places.sample(0.0, []) is None
    assert not places.admit(0.0, [], GiB).admit


# ---------------------------------------------------------------- R94


def test_a_point_stamped_after_the_tick_time_still_admits() -> None:
    now = 1000.0
    places = _places(lambda: mp(now + 0.003, 100 * GiB))
    places.sample(now, [])
    dec = places.admit(now, [], GiB)
    assert dec.admit, dec.reasons_ko
    assert places.mac.point.ts == now


# ---------------------------------------------------------------- R95


def test_mac_turned_off_in_hosts_closes_admission_with_a_reason() -> None:
    places = _places(lambda: mp(0.0, 100 * GiB))
    places.sample(0.0, [])
    places.mac_enabled = False
    dec = places.admit(0.0, [], GiB)
    assert not dec.admit and "맥이 꺼져" in dec.reasons_ko[0]
    assert "맥이 꺼져" in places.views()[0].blocked_reasons_ko[0]


# ---------------------------------------------------------------- R109

TARGETS_OK = ("orch-mgr@vm.example", "vm2", "u@10.0.0.1", "u@[::1]", "a_b@h-1.example")
TARGETS_BAD = ("u@host%eth0", "u@fe80::1%en0", "[::1]", "-oProxyCommand=x", "u@" + "h" * 300)


def _hosts(target: str) -> tuple[dict, list[str]]:
    errors: list[str] = []
    doc = tomllib.loads(f'[hosts.v]\nkind = "docker_remote"\nr2_image = "img"\nssh_target = "{target}"\n')
    return parse_hosts(doc, errors), errors


@pytest.mark.parametrize("target", TARGETS_BAD)
def test_ssh_targets_the_r2_runner_refuses_are_refused_by_the_schema(target: str) -> None:
    hosts, errors = _hosts(target)
    assert "v" not in hosts and any("hosts.v.ssh_target" in e for e in errors)


@pytest.mark.parametrize("target", TARGETS_OK + TARGETS_BAD)
def test_every_ssh_target_the_schema_accepts_the_runner_accepts(target: str) -> None:
    hosts, _ = _hosts(target)
    if "v" in hosts:
        assert remote._TARGET.match(target), target
    if target in TARGETS_OK:
        assert "v" in hosts
