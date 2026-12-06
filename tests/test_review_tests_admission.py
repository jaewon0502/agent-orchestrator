"""Review R100: memory pressure by itself stops admission at flow level, before any shed
(so the post-shed rest cannot be what holds it shut), and admission reopens only after the
pressure has been clear for the clear period (DESIGN §17.3, §17.5)."""

from __future__ import annotations

from pathlib import Path

import pytest

from orch import admission
from orch.store import repo as store
from test_manager_fakes import GiB, World
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def test_urgent_pressure_alone_keeps_admission_shut_until_it_has_cleared(world: World) -> None:
    m = world.start()
    world.meter.urgent()  # before the first admission: nothing runs, so nothing can be shed
    _, (cid, _eid) = world.ready(m, "U1")
    for _ in range(8):
        m.tick()
        world.clock.advance(3)
    m.tick()
    assert not m.running and not store.list_running_attempts(m.conn) and not world.attempts(m, cid)
    assert not world.events(m, "shed")
    st = m.places.mac.state
    assert st is not None and st.admit_stopped and st.rest_until is None, st
    reasons = m.places.mac.blocked_ko
    assert any("메모리 압박" in r for r in reasons), reasons
    assert not any("쉬는 중" in r for r in reasons), reasons  # not the rest after a shed

    # The pressure ends: admission still waits for the clear period, then the chore starts.
    world.meter.pressure, world.meter.h = "normal", 200 * GiB
    cleared_at = world.clock()
    for _ in range(10):
        world.clock.advance(3)
        m.tick()
    assert world.clock() - cleared_at < admission.READMIT_CLEAR_S
    assert not m.running and not world.attempts(m, cid)
    assert m.places.mac.state.admit_stopped
    world.drive(m, lambda: bool(world.attempts(m, cid)), timeout=30, step=3)
    assert world.attempts(m, cid)[0].started_at - cleared_at >= admission.READMIT_CLEAR_S
