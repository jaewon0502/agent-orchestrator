"""A stop the socket thread sends (``Manager._stop_off_main``) tells the running attempts at
once, then waits for the main loop to record it. The main loop drains the workers' results
before the human requests, so a worker that exits at once can be finished before its stop is
recorded. Either way its card stays STOPPED until a verified resume; a resume that comes
before the worker's result still wakes it (Team B, #186)."""

from __future__ import annotations

import threading
import time
from collections.abc import Callable
from pathlib import Path

import pytest

import orch.manager.core as core
from orch.model import CardState
from orch.store import repo as store
from test_manager_admission import sleepers
from test_manager_fakes import World
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)


@pytest.fixture
def world(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    # The socket thread waits for the record long enough for each test to choose the order;
    # a full stop not recorded within 2 seconds would leave the stop-request file instead.
    monkeypatch.setattr(core, "STOP_ANSWER_S", 60.0)
    w = World(tmp_path)
    yield w
    w.close()


def until(pred: Callable[[], bool], timeout: float = 30.0) -> None:
    end = time.monotonic() + timeout
    while not pred():
        assert time.monotonic() < end, "timed out"
        time.sleep(0.01)


def running_card(world: World, m: core.Manager) -> tuple[str, str]:
    _, cids = world.ready(m, "K1", behave=sleepers(1))
    cid = cids[0]
    world.drive(m, lambda: cid in {ra.card_id for ra in m.running.values()}, timeout=60)
    aid = next(a for a, ra in m.running.items() if ra.card_id == cid)
    return cid, aid


def op_from_the_socket(
    world: World, m: core.Manager, op: str, args: dict, *, expect_qsize: int = 1, verified: bool = False
) -> tuple[threading.Thread, dict]:
    """Send a socket op from a worker thread and wait until it sits in the human queue."""
    out: dict = {}
    t = threading.Thread(target=lambda: out.update(resp=world.op(m, op, args, verified=verified)))
    t.start()
    until(lambda: m._human_q.qsize() >= expect_qsize)
    return t, out


def stop_from_the_socket(
    world: World, m: core.Manager, args: dict, *, expect_qsize: int = 1
) -> tuple[threading.Thread, dict]:
    """``orch stop`` as a socket thread sends it; returns once the request waits for the main
    loop, the attempts already told."""
    return op_from_the_socket(world, m, "stop", args, expect_qsize=expect_qsize)


def finished(m: core.Manager, aid: str) -> bool:
    """The attempt's worker thread ended and its result waits for the main loop."""
    with m._threads_lock:
        alive = any(t.name == f"orch-attempt-{aid}" and t.is_alive() for t in m._threads)
    return not alive and not m._q.empty()


def scope_args(scope: str, cid: str) -> dict:
    return {"scope": "all"} if scope == "all" else {"scope": "card", "target": cid}


@pytest.mark.parametrize("scope", ["all", "card"])
def test_a_worker_that_exits_before_its_stop_is_recorded_keeps_the_card_stopped(world, scope):
    m = world.start()
    cid, aid = running_card(world, m)
    args = scope_args(scope, cid)
    t, out = stop_from_the_socket(world, m, args)
    until(lambda: finished(m, aid))
    m.tick()  # the worker's result, then the stop's record
    t.join(10)
    assert out["resp"].ok, out["resp"].error
    # Before: READY, with the stop recorded right after (the e2e stop test saw READY).
    assert world.state(m, cid) is CardState.STOPPED
    assert [s.scope.value for s in store.active_stops(m.conn)] == [scope]
    assert m._stops_waiting == {}
    world.ok(m, "resume", args, verified=True)
    assert world.state(m, cid) is CardState.WAITING
    assert store.active_stops(m.conn) == []


@pytest.mark.parametrize("scope", ["all", "card"])
def test_a_stop_recorded_before_the_worker_exits_keeps_the_card_stopped(world, scope):
    m = world.start()
    cid, aid = running_card(world, m)
    t, out = stop_from_the_socket(world, m, scope_args(scope, cid))
    m._drain_human()  # the stop's record before the worker's result
    t.join(10)
    assert out["resp"].ok, out["resp"].error
    assert m._stops_waiting == {}
    world.drive(m, lambda: world.attempts(m, cid)[0].ended_at is not None, timeout=30, step=0)
    assert world.state(m, cid) is CardState.STOPPED


@pytest.mark.parametrize("scope", ["all", "card"])
def test_a_resume_before_the_workers_result_still_wakes_the_card(world, scope):
    m = world.start()
    cid, aid = running_card(world, m)
    args = scope_args(scope, cid)
    t, out = stop_from_the_socket(world, m, args)
    m._drain_human()
    t.join(10)
    assert out["resp"].ok, out["resp"].error
    world.ok(m, "resume", args, verified=True)
    world.drive(m, lambda: world.attempts(m, cid)[0].ended_at is not None, timeout=30, step=0)
    assert world.state(m, cid) in (CardState.READY, CardState.RUNNING)
    assert store.active_stops(m.conn) == []


@pytest.mark.parametrize(("first", "second"), [("card", "all"), ("all", "card")])
@pytest.mark.parametrize("drain_first", [False, True])
def test_a_second_stop_of_another_scope_still_holds_the_card_stopped(world, first, second, drain_first):
    m = world.start()
    cid, aid = running_card(world, m)
    first_args = scope_args(first, cid)
    second_args = scope_args(second, cid)
    t1, out1 = stop_from_the_socket(world, m, first_args)
    m._drain_human()
    t1.join(10)
    assert out1["resp"].ok, out1["resp"].error
    world.ok(m, "resume", first_args, verified=True)
    t2, out2 = stop_from_the_socket(world, m, second_args)
    if drain_first:
        m._drain_human()
    until(lambda: finished(m, aid))
    m.tick()
    t2.join(10)
    assert out2["resp"].ok, out2["resp"].error
    assert world.state(m, cid) is CardState.STOPPED
    assert [s.scope.value for s in store.active_stops(m.conn)] == [second]
    assert m._stops_waiting == {}


@pytest.mark.parametrize("scope", ["all", "card"])
@pytest.mark.parametrize("drain_first", [False, True])
def test_an_earlier_queued_resume_does_not_wake_a_card_covered_by_a_queued_stop(world, scope, drain_first):
    m = world.start()
    cid, aid = running_card(world, m)
    args = scope_args(scope, cid)
    t_res, out_res = op_from_the_socket(world, m, "resume", args, expect_qsize=1, verified=True)
    t_stop, out_stop = stop_from_the_socket(world, m, args, expect_qsize=2)
    if drain_first:
        m._drain_human()
    until(lambda: finished(m, aid))
    m.tick()
    t_res.join(10)
    t_stop.join(10)
    assert out_res["resp"].ok, out_res["resp"].error
    assert out_res["resp"].result["lifted"] == 0
    assert out_res["resp"].result["cards"] == 0
    assert out_stop["resp"].ok, out_stop["resp"].error
    assert world.state(m, cid) is CardState.STOPPED
    assert [s.scope.value for s in store.active_stops(m.conn)] == [scope]
    assert m._stops_waiting == {}


def test_a_waiting_stop_covers_human_scopes_for_this_card_only(world):
    m = world.start()
    m._stops_waiting[1] = ("card", "C00001")
    m._stops_waiting[2] = ("offering", "claude.claude_plan.opus.max")
    m._stops_waiting[3] = ("vendor", "anthropic")
    assert m.stop_waiting(core.STOP_CARD, "C00001")
    assert m.stop_waiting(core.STOP_ALL, "C00001")
    assert not m.stop_waiting(core.STOP_CARD, "C00002")
    assert not m.stop_waiting(core.STOP_ALL, "C00002")
    assert not m.stop_waiting(core.STOP_ROUTE, "C00001")
    m._stops_waiting[4] = ("all", None)
    assert m.stop_waiting(core.STOP_ALL, "C00002")
    assert m.stop_waiting(core.STOP_CARD, "C00002")
    assert not m.stop_waiting(core.STOP_ROUTE, "C00002")
    m._stops_waiting.clear()
