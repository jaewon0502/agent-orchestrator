"""orch.manager: admission decides how many run, shedding, stop and resume (DESIGN §11.2, §17.3, §17.5)."""

from __future__ import annotations

import os
import threading
import time
from pathlib import Path

import pytest

from orch.human.protocol import ErrorCode
from orch.model import CardState
from orch.store import repo as store
from orch.types import Outcome
from test_manager_fakes import World, wait_for
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)

SLEEP = {"do": "sleep", "s": 60}
ONE_ROUTE = """
[roles.plan]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.test]
offerings = [{ harness = "agy", route = "google_plan", model = "default", effort = "high" }]
[roles.build]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.verify]
offerings = [
  { harness = "agy", route = "google_plan", model = "default", effort = "high" },
  { harness = "claude", route = "claude_plan", model = "alt_tier", effort = "high" },
]
[roles.chore]
offerings = [{ harness = "claude", route = "claude_plan", model = "alt_tier", effort = "medium" }]
"""


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def sleepers(n: int) -> dict:
    return {f"C{i:05d}": [SLEEP] for i in range(1, n + 2)}  # the chores and the e2e card


def running_rows(m) -> list:
    return store.list_running_attempts(m.conn)


def test_eight_attempts_run_at_once_on_one_route_and_stop_counts_nothing(world: World) -> None:
    world.write_routes(ONE_ROUTE)
    m = world.start()
    slugs = [f"N{i}" for i in range(8)]
    _, cids = world.ready(m, *slugs, behave=sleepers(8))
    chores = cids[:8]
    world.drive(m, lambda: sum(1 for ra in m.running.values() if ra.card_id in chores) >= 8, timeout=60)
    rows = [a for a in running_rows(m) if a.card_id in chores]
    assert len(rows) == 8
    assert {a.offering_id for a in rows} == {"claude.claude_plan.alt_tier.medium"}
    assert wait_for(lambda: (m.tick() or True) and all(ra.pgid for ra in m.running.values()))

    res = world.ok(m, "stop")
    assert res["attempts"] >= 8
    world.drive(m, lambda: not m.running, timeout=30, step=0)
    atts = [a for c in chores for a in world.attempts(m, c)]
    assert atts and all(a.outcome is Outcome.SUPERSEDED and not a.counts_as_failure for a in atts)
    assert all(world.state(m, c) is CardState.STOPPED for c in chores)
    for c in chores:
        assert store.get_lineage(m.conn, world.card(m, c).lineage_id).strikes == 0
    # Nothing starts while stopped.
    for _ in range(4):
        m.tick()
        world.clock.advance(31)
    assert not m.running

    denied = world.op(m, "resume")
    assert not denied.ok and denied.error.code == ErrorCode.IDENTITY_REQUIRED.value
    assert world.ok(m, "resume", verified=True)["lifted"] >= 1
    world.behave({})  # default: done
    world.drive(m, lambda: any(ra.card_id in chores for ra in m.running.values()), timeout=30)


def test_urgent_pressure_sheds_the_newest_and_requeues_it(world: World) -> None:
    m = world.start()
    _, cids = world.ready(m, "P1", "P2", "P3", behave=sleepers(3))
    world.drive(m, lambda: len(m.running) >= 3, timeout=60)
    newest = max(m.running.values(), key=lambda ra: ra.started_at)
    before = {a.id for a in store.list_running_attempts(m.conn)}

    world.meter.urgent()
    world.clock.advance(5)
    m.tick()
    assert newest.shed_flag.is_set()
    world.drive(m, lambda: newest.attempt_id not in m.running, timeout=30, step=3)
    att = store.get_attempt(m.conn, newest.attempt_id)
    assert att.outcome is Outcome.RESOURCE_PRESSURE and not att.counts_as_failure
    assert world.state(m, newest.card_id) is CardState.READY
    shed = world.events(m, "shed")
    assert shed and shed[0]["subjects"]["attempt"] == newest.attempt_id
    # Admission stays shut while the pressure lasts: nothing new starts.
    for _ in range(5):
        world.clock.advance(3)
        m.tick()
    started = {a.id for a in store.list_running_attempts(m.conn)} - before
    assert not started
    assert any("메모리" in r for r in m.places.mac.blocked_ko) or m.places.mac.state.admit_stopped


def test_stop_request_file_is_honoured_at_start_and_only_a_verified_resume_lifts_it(world: World) -> None:
    m = world.start()
    world.ready(m, "S1")
    m.shutdown()
    world.paths.stop_request.write_text("stop\n", encoding="utf-8")
    m = world.start()
    assert not world.paths.stop_request.exists()  # recorded in the DB, then removed
    assert any(s.scope is store.StopScope.ALL for s in store.active_stops(m.conn))
    for _ in range(4):
        m.tick()
        world.clock.advance(31)
    assert not m.running and not store.list_running_attempts(m.conn)
    assert not world.op(m, "resume").ok
    world.ok(m, "resume", verified=True)
    world.drive(m, lambda: bool(m.running), timeout=30)


def test_a_symlinked_stop_file_is_ignored(world: World) -> None:
    m = world.start()
    world.ready(m, "S1")
    # The target is a real regular file: a check that follows the link would see a stop request.
    target = world.root / "elsewhere"
    target.write_text("stop\n", encoding="utf-8")
    os.symlink(target, world.paths.stop_request)
    m.tick()
    assert not any(s.scope is store.StopScope.ALL for s in store.active_stops(m.conn))
    assert os.path.islink(world.paths.stop_request) and target.read_text(encoding="utf-8") == "stop\n"
    assert not m.stop_file_present()


def test_pause_blocks_new_attempts_and_resume_needs_no_identity(world: World) -> None:
    m = world.start()
    world.ready(m, "Q1")
    world.ok(m, "pause")
    for _ in range(4):
        m.tick()
        world.clock.advance(31)
    assert not m.running
    assert world.ok(m, "top")["view"]["paused"] is True
    world.ok(m, "resume")  # a pause alone: no identity (§11.2)
    world.drive(m, lambda: bool(m.running), timeout=30)


def test_card_stop_stops_only_that_card(world: World) -> None:
    m = world.start()
    _, cids = world.ready(m, "K1", "K2", behave=sleepers(2))
    world.drive(m, lambda: {ra.card_id for ra in m.running.values()} >= set(cids[:2]), timeout=60)
    world.ok(m, "stop", {"scope": "card", "target": cids[0]})
    world.drive(m, lambda: world.state(m, cids[0]) is CardState.STOPPED, timeout=30, step=0)
    assert world.state(m, cids[1]) is CardState.RUNNING
    assert world.ok(m, "resume", {"scope": "card", "target": cids[0]}, verified=True)["lifted"] == 1
    assert world.state(m, cids[0]) is CardState.WAITING


def test_stop_from_the_socket_thread_answers_while_the_main_loop_is_busy(world: World) -> None:
    """The CLI's budget is 3 s (W3-B): the attempts are told at once; the full stop is made
    durable with the stop-request file and recorded by the next tick."""
    m = world.start()
    world.ready(m, "Z1", behave=sleepers(1))
    world.drive(m, lambda: bool(m.running), timeout=60)
    out: dict = {}

    def call() -> None:
        t0 = time.monotonic()
        out["resp"] = world.op(m, "stop")
        out["s"] = time.monotonic() - t0

    t = threading.Thread(target=call)
    t.start()
    t.join(10)  # the main thread does not tick meanwhile
    assert out["s"] < 3.0 and out["resp"].ok
    assert out["resp"].result["attempts"] == 1 and out["resp"].result.get("pending") is True
    assert world.paths.stop_request.is_file()
    assert all(ra.stop.is_set() for ra in m.running.values())
    world.drive(m, lambda: not m.running, timeout=30, step=0)
    assert not world.paths.stop_request.exists()
    assert any(s.scope is store.StopScope.ALL for s in store.active_stops(m.conn))
