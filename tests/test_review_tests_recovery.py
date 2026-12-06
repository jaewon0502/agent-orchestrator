"""Review R58: start-up recovery kills a leftover group only when it is still the attempt's own
(DESIGN §2.1, §7.3: pgids are reused). Uses the crash child of test_manager_recovery.py with
the self-deadline wrapper frozen, so nothing but recovery could end the group."""

from __future__ import annotations

import os
import time
from pathlib import Path

import pytest

from orch import peercheck, proc
from orch.model import CardState
from orch.store import repo as store
from orch.types import Outcome
from test_manager_fakes import Clock, World
from test_manager_recovery import crash_with_frozen_wrapper, kill_group
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path, clock=Clock(time.time() + 1_000_000))
    yield w
    w.close()


@pytest.mark.parametrize("case", ["other_command", "other_user", "no_table"])
def test_recovery_leaves_a_group_it_cannot_confirm_as_its_own(world: World, case: str) -> None:
    aid, pgid = crash_with_frozen_wrapper(world)
    marks = (str(world.paths.attempt_dir(aid)), str(world.paths.worktree(aid)))

    def table() -> dict[int, peercheck.ProcRow]:
        # The group's pgid as another program (or user) would hold it after reuse.
        if case == "no_table":
            raise peercheck.ProcessTableError("ps exited 1")
        args = "/usr/bin/python3 -m someone.else" if case == "other_command" else f"python3 x {marks[0]}"
        uid = os.getuid() + (1 if case == "other_user" else 0)
        row = peercheck.ProcRow(pid=pgid, ppid=1, pgid=pgid, uid=uid, tty=None, comm="python3", args=args)
        return {pgid: row}

    try:
        m = world.manager()
        m.process_table = table
        m.start()
        time.sleep(1.0)
        assert proc.live_pgids([pgid]), "recovery killed a group it could not confirm as its own"
        assert any("not confirmed as ours" in line for line in world.logs), world.logs
        # The attempt still ends (not counted) and the card can run again.
        att = store.get_attempt(m.conn, aid)
        assert att.outcome is Outcome.SUPERSEDED and not att.counts_as_failure
        assert world.state(m, att.card_id) is CardState.READY
    finally:
        kill_group(pgid)
