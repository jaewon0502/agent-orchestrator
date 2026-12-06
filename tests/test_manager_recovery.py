"""orch.manager: one manager per user, crash recovery (DESIGN §2.1, §7.3, §9.1).

The crash tests run a manager in a child process (this file run as a script),
SIGKILL it (or let it ``os._exit`` in the middle of a merge), then start a new
manager in the test process on the same state directory.
"""

from __future__ import annotations

import json
import os
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import pytest

TESTS = Path(__file__).resolve().parent
SRC = TESTS.parent / "src"
if __name__ == "__main__":  # child mode: make the test helpers and the package importable
    sys.path[:0] = [str(SRC), str(TESTS)]

from orch import proc  # noqa: E402
from orch.gitops import Canonical  # noqa: E402
from orch.manager.core import ManagerLocked  # noqa: E402
from orch.model import CardState, GoalState, MergeStatus  # noqa: E402
from orch.store import repo as store  # noqa: E402
from orch.types import Outcome  # noqa: E402
from test_manager_fakes import Clock, World, wait_for  # noqa: E402
from test_proc import spawned  # noqa: E402, F401  (autouse: no stray process groups)

DONE = {"do": "done", "files": {"notes/CR/a.txt": "work\n"}}


def child_env() -> dict[str, str]:
    env = dict(os.environ)
    # Keep an inherited PYTHONPATH: where pytest is only importable through it (no install).
    extra = [env["PYTHONPATH"]] if env.get("PYTHONPATH") else []
    env["PYTHONPATH"] = os.pathsep.join([str(SRC), str(TESTS), *extra])
    return env


def run_child(mode: str, root: Path) -> subprocess.Popen:
    return subprocess.Popen(
        [sys.executable, __file__, mode, str(root)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=child_env(),
        start_new_session=True,
    )


def read_line(p: subprocess.Popen, timeout: float = 60.0) -> str:
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        r, _, _ = select.select([p.stdout], [], [], 0.2)
        if r:
            line = p.stdout.readline().decode()
            if line:
                return line.strip()
        if p.poll() is not None:
            break
    p.kill()
    raise AssertionError(f"child gave no line; stderr: {p.stderr.read().decode()[-2000:]}")


@pytest.fixture
def world():
    # Short root: pytest's macOS tmp_path pushes the human socket past 103 bytes (S36).
    root = Path(tempfile.mkdtemp(dir="/tmp", prefix="oc"))
    w = World(root, clock=Clock(time.time() + 1_000_000))
    try:
        yield w
    finally:
        w.close()
        shutil.rmtree(root, ignore_errors=True)


def test_a_second_manager_cannot_start(world: World) -> None:
    m = world.start()
    other = world.manager()
    with pytest.raises(ManagerLocked):
        other.start()
    assert world.paths.manager_lock.read_text().split()[0] == str(os.getpid())
    # The daemon entry point exits at once with a non-zero status (W3-B relies on it).
    env = child_env()
    env.update(ORCH_CONFIG_HOME=str(world.paths.config_root), ORCH_STATE_HOME=str(world.paths.state_root))
    t0 = time.monotonic()
    cp = subprocess.run([sys.executable, "-m", "orch.manager"], env=env, capture_output=True, timeout=30)
    assert cp.returncode == 3 and time.monotonic() - t0 < 10
    assert "이미 실행 중" in cp.stderr.decode()
    m.shutdown()
    again = world.start()  # the lock is free again
    assert again.conn is not None


def crash_with_frozen_wrapper(world: World) -> tuple[str, int]:
    """Run a manager in a child with one sleeping attempt, freeze that attempt's self-deadline
    wrapper (SIGSTOP; it leads the group, pid == pgid), then SIGKILL the manager.

    A frozen wrapper cannot notice that its manager is gone, so the group stays alive until
    someone else kills it: only the restarted manager's recovery can (§7.3). Returns the
    attempt id and its pgid; the caller must SIGKILL the group when done (cleanup)."""
    world.behave({"C00001": [{"do": "sleep", "s": 60}, DONE]})
    child = run_child("attempt", world.root)
    try:
        _, aid, pgid_s = read_line(child).split()
        pgid = int(pgid_s)
        os.kill(pgid, signal.SIGSTOP)
        os.kill(child.pid, signal.SIGKILL)
        child.wait(10)
    finally:
        if child.poll() is None:
            child.kill()
            child.wait(10)
        child.stdout.close()
        child.stderr.close()
    # The group outlives its manager by more than the wrapper's parent poll (about 1 s).
    time.sleep(1.5)
    assert proc.live_pgids([pgid]), "the group ended before recovery ran"
    return aid, pgid


def kill_group(pgid: int) -> None:
    try:
        os.killpg(pgid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        pass


def test_crash_mid_attempt_kills_the_orphan_and_retries_without_a_strike(world: World) -> None:
    aid, pgid = crash_with_frozen_wrapper(world)
    try:
        m = world.start()
        # Recovery itself killed the group (the frozen wrapper could not), before the first tick.
        assert wait_for(lambda: not proc.live_pgids([pgid]), timeout=5), "orphan group still alive"
    finally:
        kill_group(pgid)
    att = store.get_attempt(m.conn, aid)
    assert att.outcome is Outcome.SUPERSEDED and att.reason == "관리 프로그램 재시작"
    assert not att.counts_as_failure
    assert not any("not confirmed as ours" in line for line in world.logs)
    assert not world.paths.worktree(aid).exists()
    card = store.get_card(m.conn, att.card_id)
    assert card.state is CardState.READY
    assert store.get_lineage(m.conn, card.lineage_id).strikes == 0
    world.drive(m, lambda: world.state(m, card.id) is CardState.MERGED, timeout=60)
    assert len(world.attempts(m, card.id)) == 2


@pytest.mark.parametrize("when", ["before_cas", "after_cas"])
def test_crash_mid_merge_is_settled_from_the_two_phase_record(world: World, when: str) -> None:
    world.behave({"C00001": [DONE]})
    child = run_child(f"merge-{when}", world.root)
    try:
        assert child.wait(90) == 9, child.stderr.read().decode()[-2000:]
    finally:
        if child.poll() is None:
            child.kill()
            child.wait(10)
        child.stdout.close()
        child.stderr.close()

    m = world.start()
    rows = m.conn.execute("SELECT id, status FROM merges WHERE card_id = 'C00001' ORDER BY rowid").fetchall()
    assert all(r["status"] != MergeStatus.COMMITTING.value for r in rows)
    if when == "after_cas":
        assert world.state(m, "C00001") is CardState.MERGED
        merged = [e for e in world.events(m, "merged") if e["subjects"]["card"] == "C00001"]
        assert merged and merged[-1]["payload"].get("recovered") is True
    else:
        assert world.state(m, "C00001") is CardState.QUEUED
    world.drive(m, lambda: store.get_goal(m.conn, "G1").state is GoalState.DONE, timeout=90)
    assert world.main_files(m)["notes/CR/a.txt"] == "work\n"
    assert len(world.attempts(m, "C00001")) == 1  # nothing was redone


# --------------------------------------------------------------------------- child mode


def _child(mode: str, root: Path) -> None:
    w = World(root, create=False)
    armed = [False]  # set once the repo is registered: the next main CAS is the merge's
    if mode.startswith("merge-"):
        real_cas = Canonical.update_ref_cas

        def crashing_cas(self, ref, new, old):
            if ref == "refs/heads/main" and armed[0]:
                if mode == "merge-after_cas":
                    real_cas(self, ref, new, old)
                os._exit(9)
            return real_cas(self, ref, new, old)

        Canonical.update_ref_cas = crashing_cas
    m = w.start()
    w.ready(m, "CR", behave=json.loads(w.behave_file.read_text(encoding="utf-8")))  # the parent's plan
    armed[0] = True
    if mode == "attempt":
        # Running, its pgid in the DB, and the fake CLI really started (it counted the attempt).
        w.drive(
            m,
            lambda: (
                any(ra.pgid and ra.card_id == "C00001" for ra in m.running.values())
                and w.attempts_by("C00001") >= 1
            ),
            timeout=60,
        )
        ra = next(ra for ra in m.running.values() if ra.card_id == "C00001")
        m.tick()
        print(f"RUNNING {ra.attempt_id} {ra.pgid}", flush=True)
        while True:
            m.tick()
            time.sleep(0.05)
    w.drive(m, lambda: False, timeout=80)


if __name__ == "__main__":
    _child(sys.argv[1], Path(sys.argv[2]))
