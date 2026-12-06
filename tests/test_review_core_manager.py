"""Review fixes (cluster "core") driven through the manager with the World fakes.

R41/R109 tick isolation and a failing R2 backend, R44 measured reservations, R47
window models across a restart, R49/R61 VM size and R95 mac flag from hosts.toml,
R54 slow ops answered truthfully, R60 merge back-pressure helper, R88 pause holds
judges and merges, R90 heartbeat at start, R93/R102 remote R2 first.
"""

from __future__ import annotations

import threading
import time
from pathlib import Path

import pytest

from orch.admission import GiB
from orch.classify import Classification
from orch.human.protocol import make_request
from orch.manager import core, watch
from orch.model import CardState
from orch.store import repo as store
from orch.types import Outcome
from test_manager_fakes import HUMAN, World, wait_for
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)

SLEEP = {"do": "sleep", "s": 60}
VM1 = (
    '\n[hosts.vm1]\nkind = "docker_remote"\nenabled = true\n'
    'ssh_target = "orch-mgr@vm.example"\nr2_image = "orch-r2:local"\n'
)


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def _hosts(world: World, text: str) -> None:
    h = world.paths.control_file("hosts.toml")
    h.write_text(text(h.read_text(encoding="utf-8")) if callable(text) else text, encoding="utf-8")


# ---------------------------------------------------------------- R41 / R109


def test_a_raising_phase_does_not_stall_judges_and_merges(world: World) -> None:
    m = world.start()
    world.apply(m)
    called: list[str] = []

    def boom() -> None:
        raise ValueError("bad ssh target")

    m._dispatch_checks = boom  # type: ignore[method-assign]
    m._dispatch_judges = lambda: called.append("judges")  # type: ignore[method-assign]
    m._dispatch_merges = lambda: called.append("merges")  # type: ignore[method-assign]
    for _ in range(3):
        with pytest.raises(ValueError, match="bad ssh target"):
            m.tick()  # the error still surfaces (run_forever logs it) ...
    assert called == ["judges", "merges"] * 3  # ... after the later phases ran


def test_an_r2_backend_that_cannot_be_built_gives_no_plan_and_one_event(world: World) -> None:
    tried: list[str] = []

    def factory(host):
        tried.append(host.id)
        raise ValueError(f"bad ssh target {host.ssh_target!r}")

    m = world.start(r2_factory=factory)
    world.apply(m)
    assert m.r2_plan() is None and tried == ["docker_local"]
    assert m.r2_plan() is None and tried == ["docker_local"]  # not rebuilt on every tick
    world.clock.advance(core.R2_RETRY_S + 1)
    assert m.r2_plan() is None and tried == ["docker_local", "docker_local"]
    evs = world.events(m, "r2_unavailable")
    assert len(evs) == 1 and evs[0]["subjects"] == {"host": "docker_local"}
    assert "bad ssh target" in evs[0]["payload"]["reason"]
    m.tick()  # a CHECKING card would now wait with a reason instead of the tick raising


# ---------------------------------------------------------------- R93 / R102


def test_r2_prefers_the_remote_vm_over_docker_local(world: World) -> None:
    built: list[str] = []
    _hosts(world, lambda t: t + VM1)  # docker_local stays enabled (World) and comes first
    m = world.start(r2_factory=lambda host: built.append(host.id) or world.r2)
    world.apply(m)
    assert [h.id for h in m.config.hosts.values()] == ["mac", "docker_local", "vm1"]
    assert m.r2_plan() is not None and built == ["vm1"]


# ---------------------------------------------------------------- R49 / R61 / R95


def test_hosts_toml_sets_the_mac_vm_size_and_the_mac_switch(world: World) -> None:
    m = world.start()
    world.apply(m)
    assert m.places.vm_size == 2 * GiB and m.places.mac_enabled  # docker_local, memory_gib_hint = 2
    _hosts(
        world,
        lambda t: t.replace(
            'kind = "docker_local"\nenabled = true', 'kind = "docker_local"\nenabled = false'
        ),
    )
    world.apply(m)
    assert m.places.vm_size == 0


def test_mac_turned_off_starts_nothing_and_says_why(world: World) -> None:
    _hosts(world, lambda t: t.replace('kind = "mac"\nenabled = true', 'kind = "mac"\nenabled = false'))
    m = world.start()
    _, cids = world.ready(m, "Q1")
    for _ in range(4):
        m.tick()
        world.clock.advance(31)
    assert not m.running and not store.list_running_attempts(m.conn)
    assert cids and any("맥이 꺼져" in r for r in m.waiting_reason.values())


# ---------------------------------------------------------------- R44


def test_reservations_use_the_measured_footprint_and_margin_alone_is_not_pressure(world: World) -> None:
    measured: list[list[int]] = []

    def footprint(pgids):
        measured.append(list(pgids))
        return {p: 3 * GiB for p in pgids}

    m = world.start(footprint=footprint)
    world.ready(m, "F1", behave={"C00001": [SLEEP], "C00002": [SLEEP]})
    world.drive(m, lambda: any(ra.pgid for ra in m.running.values()), timeout=60)
    world.clock.advance(5)
    m.tick()
    ra = next(ra for ra in m.running.values() if ra.pgid)
    assert measured and ra.pgid in measured[-1]
    assert ra.current == 3 * GiB
    res = {r.attempt_id: r for r in m.reservations()}
    assert res[ra.attempt_id].current == 3 * GiB

    # The Mac is full by the reservations only (pressure normal): stage 1, not pressure.
    world.meter.h = ra.peak  # margin = H - unreserved ... below the reserve
    m.footprint = None
    ra.current = 0
    before = ra.pressured
    for _ in range(3):
        world.clock.advance(5)
        m.tick()
    assert m.places.mac.state.stage >= 1
    assert ra.pressured == before and ra.samples > 0


# ---------------------------------------------------------------- R47


def test_a_per_model_window_still_blocks_only_its_model_after_a_restart(world: World) -> None:
    m = world.start()
    world.apply(m)
    claude = [o for o in m.config.offerings() if o.harness == "claude"]
    hit = claude[0]
    until = world.clock() + 5 * 86400
    cls = Classification(
        outcome=Outcome.QUOTA_EXHAUSTED,
        reason="limit",
        counts_as_failure=False,
        exhausted_until=until,
        limit_window="seven_day_opus",
    )
    with m.conn:
        m.apply_router_actions(hit, cls, None)
    key = (hit.limit_owner, "seven_day_opus")
    assert m.bundles[key].models == frozenset({hit.model})
    m.shutdown(timeout=10)

    m2 = world.start()
    assert m2.bundles[key].exhausted_until == until
    assert m2.bundles[key].models == frozenset({hit.model})


def test_window_models_from_another_exhaustion_are_not_trusted(world: World) -> None:
    m = world.start()
    world.apply(m)
    owner, window = "anthropic:subscription", "seven_day_opus"
    until = world.clock() + 3600
    with m.conn:
        store.set_exhausted(m.conn, owner, window, until, now=world.clock())
        store.kv_set(m.conn, core.kv_window_models(owner, window), {"until": until - 99, "models": ["x"]})
    m._load_bundles()
    assert m.bundles[(owner, window)].models == frozenset()  # whole bundle: the safe side


# ---------------------------------------------------------------- R54


def test_an_op_already_running_is_not_answered_busy(world: World, monkeypatch: pytest.MonkeyPatch) -> None:
    m = world.start()
    monkeypatch.setattr(core, "HUMAN_TIMEOUT_S", 0.3)
    done = threading.Event()
    real = m.run_op

    def slow(req, ctx):
        time.sleep(0.8)
        done.set()
        return real(req, ctx)

    m.run_op = slow  # type: ignore[method-assign]
    out: dict = {}
    t = threading.Thread(target=lambda: out.setdefault("r", m.handle(make_request("pause", {}), HUMAN)))
    t.start()
    assert wait_for(lambda: not m._human_q.empty(), timeout=5)
    m.tick()  # the main thread runs the slow op while the caller times out
    t.join(5)
    resp = out["r"]
    assert done.is_set() and m.paused()
    assert not resp.ok and resp.error.message_ko == core.MSG_STILL_RUNNING
    assert "다시 하지 말고" in resp.error.message_ko


def test_an_op_never_started_is_busy_and_never_runs(world: World, monkeypatch: pytest.MonkeyPatch) -> None:
    m = world.start()
    monkeypatch.setattr(core, "HUMAN_TIMEOUT_S", 0.2)
    out: dict = {}
    t = threading.Thread(target=lambda: out.setdefault("r", m.handle(make_request("pause", {}), HUMAN)))
    t.start()
    t.join(5)
    assert out["r"].error.message_ko == core.MSG_BUSY
    m.tick()
    assert not m.paused()


def test_the_human_timeout_is_shorter_than_the_cli_wait() -> None:
    from orch.cli import backend

    assert core.HUMAN_TIMEOUT_S < backend.CALL_TIMEOUT_S


# ---------------------------------------------------------------- R60


def test_merge_backpressure_helper(world: World) -> None:
    m = world.start()
    _, cids = world.ready(m, "B1", "B2", "B3", "B4")
    t0 = world.clock()

    def row(mid: str, cid: str, status: str, enq: float, merged: float | None = None) -> None:
        m.conn.execute(
            "INSERT INTO merges(id, repo_id, card_id, status, enqueued_at, updated_at, merged_at) "
            "VALUES (?, 'R1', ?, ?, ?, ?, ?)",
            (mid, cid, status, enq, enq, merged),
        )

    with m.conn:
        for i, cid in enumerate(cids[:3]):  # three merges of 30 minutes each, back to back
            row(f"M{i + 1}", cid, "merged", t0, t0 + (i + 1) * 1800)
    assert m.merge_backpressure_ko("R1") is None  # nothing queued
    with m.conn:
        row("M4", cids[3], "queued", t0 + 6000)
        row("M5", cids[4], "queued", t0 + 6000)
    assert m.merge_backpressure_ko("R1") is None  # 2 x 30 min = 60 min, not over
    with m.conn:
        row("M6", cids[0], "queued", t0 + 6000)
    why = m.merge_backpressure_ko("R1")
    assert why is not None and "병합 대기열" in why  # 3 x 30 min > 60 min
    p = world.paths.control_file("policy.toml")
    p.write_text(
        p.read_text(encoding="utf-8").replace("backpressure_enabled = true", "backpressure_enabled = false"),
        encoding="utf-8",
    )
    world.apply(m)
    assert m.merge_backpressure_ko("R1") is None


# ---------------------------------------------------------------- R88


def test_pause_holds_new_judge_runs_and_merges(world: World) -> None:
    m = world.start()
    _, (cid, _eid) = world.ready(m, "CH1")
    world.drive(
        m,
        lambda: (
            world.state(m, cid) is CardState.CHECKING
            and "judge" not in m.busy.values()
            and not world.judge.calls
        ),
        timeout=60,
        step=0,
    )
    world.ok(m, "pause")
    for _ in range(40):
        m.tick()
        world.clock.advance(5)
        time.sleep(0.02)
        if world.state(m, cid) is CardState.JUDGING and m.idle():
            break
    world.settle(m)
    assert world.judge.calls == []
    assert world.state(m, cid) is CardState.JUDGING  # the check of the finished attempt went on
    world.ok(m, "resume")
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=60)
    assert world.judge.calls


# ---------------------------------------------------------------- R90


def test_start_writes_a_fresh_heartbeat_before_the_first_tick(world: World) -> None:
    old = time.time() - 600
    world.paths.heartbeat.parent.mkdir(parents=True, exist_ok=True)
    world.paths.heartbeat.write_text(f"99999 {old:.0f}\n", encoding="utf-8")
    m = world.start()
    hb = watch.read_heartbeat(world.paths.heartbeat)
    assert hb is not None and hb > old + 500
    assert world.paths.heartbeat.read_text(encoding="utf-8").split()[0] == str(m.manager_pid)
    d = watch.decide(now=time.time(), heartbeat_at=hb, started_at=None, pid=m.manager_pid, is_manager=True)
    assert not d.kill
