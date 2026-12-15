"""Round-3 review fixes in judging, merging and checking (T3, T12, T17)."""

from __future__ import annotations

import errno
from pathlib import Path
from typing import Any

import pytest

from orch import gitops, proc
from orch.manager.checking import kv_check_infra
from orch.manager.merging import GIT_STOP_KO, INTEGRITY_RECHECK_S
from orch.manager.repos import kv_infra
from orch.manager.schedule import INFRA_HOLD_AFTER
from orch.model import CardState, GoalState
from orch.runners.base import R2Result
from orch.store import repo as store
from orch.types import Outcome
from test_manager_fakes import CALC_WITH_MUL, FAIL_OUT, PASS_OUT, World, e2e, mul_cards
from test_proc import spawned  # noqa: F401


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


# ---------------------------------------------------------------------------
# T3: a FAIL stands only against the same diff bytes, not a whitespace-blind patch-id

MUL_E2E = "def test_flow():\n    from calc import add, mul\n\n    assert mul(add(1, 1), 3) == 6\n"
# The judge's (correct) finding: the assert sits after the loop, so only the last case is checked.
LOOSE = (
    "def test_mul():\n    from calc import mul\n\n"
    "    for a, b, want in [(2, 3, 6), (5, 0, 0)]:\n"
    "        got = mul(a, b)\n"
    "    assert got == want\n"
    "\n\n\ndef test_mul_zero():\n    from calc import mul\n\n    assert mul(5, 0) == 0\n"
)
# The honest fix indents the assert into the loop: only whitespace differs.
INDENTED = LOOSE.replace("    assert got == want\n", "        assert got == want\n")


@pytest.mark.parametrize("verbatim", [True, False])
def test_indentation_fix_of_failed_tests_is_pinned_t3(world: World, monkeypatch: Any, verbatim: bool) -> None:
    """``verbatim=False``: git before 2.40, whose patch-id ignores whitespace (the judging
    filter on diff sha256 decides). ``True``: the patch-ids differ already (REQ-judgemerge-1)."""
    if not verbatim:
        monkeypatch.setattr(gitops, "PATCH_ID_VERBATIM_VERSION", (999, 0, 0))
    m = world.start()
    if verbatim and m.canonicals.git.version < gitops.PATCH_ID_VERBATIM_VERSION:
        pytest.skip("git before 2.40 has no patch-id --verbatim")
    world.apply(m)
    gid = world.goal(m)
    loose = {"do": "done", "files": {"tests/acceptance/test_mul.py": LOOSE}}
    fixed = {"do": "done", "files": {"tests/acceptance/test_mul.py": INDENTED}}
    world.behave(
        {
            "C00001": [loose, fixed, fixed, fixed],
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}],
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": MUL_E2E}}],
        }
    )
    world.judge.verdicts["mul 수락 테스트"] = [FAIL_OUT, PASS_OUT]
    t1, _b1, _e1 = world.add_cards(m, gid, [*mul_cards(), e2e(MUL_E2E)])
    world.drive(
        m,
        lambda: store.get_goal(m.conn, gid).state is GoalState.DONE or world.state(m, t1) is CardState.HELD,
        timeout=240,
    )
    rows = m.conn.execute(
        "SELECT verdict, patch_id, diff_sha256 FROM verdicts WHERE card_id = ? ORDER BY rowid", (t1,)
    ).fetchall()
    # A whitespace-blind patch-id is the same; the diff bytes are not.
    assert [r["verdict"] for r in rows] == ["FAIL", "PASS"], [tuple(r) for r in rows]
    assert (rows[0]["patch_id"] == rows[1]["patch_id"]) is not verbatim
    assert rows[0]["diff_sha256"] != rows[1]["diff_sha256"]
    assert world.state(m, t1) is CardState.MERGED, world.describe(m)
    assert world.main_files(m)["tests/acceptance/test_mul.py"] == INDENTED
    refused = [
        e
        for e in world.events(m, "card_state")
        if e["subjects"].get("card") == t1
        and "FAIL 판정을 받은 내용과 같아" in e["payload"].get("reason", "")
    ]
    assert not refused


# ---------------------------------------------------------------------------
# T17: check retries have their own streak; earlier transient worker runs do not count


class _OneBlip:
    """The chore card's first R2 job fails as an R2 problem (an ssh blip); the rest run.

    The goal's e2e card has two TRANSIENT runs too, so its red check (``<attempt>-red``)
    reaches R2 within a second of the chore card's first check. Whenever it came first,
    the blip landed on it and the chore card never failed a check: it is let through.
    """

    def __init__(self, inner: Any) -> None:
        self.inner = inner
        self.calls = 0

    def describe(self) -> Any:
        return self.inner.describe()

    def run(self, job: Any) -> Any:
        if job.job_id.endswith("-red"):
            return self.inner.run(job)
        self.calls += 1
        if self.calls == 1:
            return R2Result(job_id=job.job_id, results=(), infra_error="ssh blip")
        return self.inner.run(job)


def test_one_r2_blip_after_transient_runs_is_retried_t17(world: World, monkeypatch: Any) -> None:
    real = proc.spawn
    workers = [0]

    def flaky(launch: Any, **kw: Any) -> Any:
        if "--version" not in list(launch.argv):
            workers[0] += 1
            if workers[0] <= 4:  # two TRANSIENT attempts (S12: a fork EAGAIN, spawned twice each)
                raise BlockingIOError(errno.EAGAIN, "Resource temporarily unavailable")
        return real(launch, **kw)

    monkeypatch.setattr(proc, "spawn", flaky)
    blip = _OneBlip(world.r2)
    m = world.start(r2_factory=lambda host: blip)
    _gid, (c1, _e1) = world.ready(m, "CH1")
    world.drive(m, lambda: world.state(m, c1) in (CardState.MERGED, CardState.HELD), timeout=180)
    card = world.card(m, c1)
    assert card.state is CardState.MERGED, (card.state, card.hold_reason)
    outcomes = [a.outcome for a in world.attempts(m, c1)]
    assert outcomes == [Outcome.TRANSIENT, Outcome.TRANSIENT, Outcome.SUCCEEDED]
    fails = [e for e in world.events(m, "check_failed") if e["subjects"].get("card") == c1]
    assert len(fails) == 1 and fails[0]["payload"]["infra"]
    assert store.kv_get(m.conn, kv_check_infra(c1)) is None  # R2 answered: streak cleared


def test_check_streak_is_per_attempt_t17(world: World) -> None:
    """A streak left by another attempt's checks does not count for this attempt."""
    m = world.start()
    _gid, (c1, _e1) = world.ready(m, "CH1")
    card = world.card(m, c1)
    with m.conn:
        store.kv_set(
            m.conn, kv_check_infra(c1), {"attempt": "A99999", "n": INFRA_HOLD_AFTER - 1}, now=m.now()
        )
    m._retry_checks(card, "검사 장소 문제: ssh blip", "A00001")
    assert store.kv_get(m.conn, kv_check_infra(c1)) == {"attempt": "A00001", "n": 1}
    assert world.card(m, c1).state is not CardState.HELD


# ---------------------------------------------------------------------------
# T12: a stale refs/heads/main.lock stops the repo's merge queue, not each card


def test_stale_main_lock_stops_the_repo_queue_not_the_cards_t12(world: World) -> None:
    r2_jobs: list[object] = []
    real = world.r2.run
    world.r2.run = lambda job: (r2_jobs.append(job), real(job))[1]  # type: ignore[method-assign]
    m = world.start()
    _gid, (c1, c2, _e1) = world.ready(m, "CH1", "CH2")
    queued = (CardState.QUEUED, CardState.MERGING)
    # The lock goes in as soon as the first card is queued, before its merge can commit:
    # the two cards need not sit in the queue together (an unchanged merge recheck reuses
    # the attempt's PASS, DN-13, and agy judges take turns on their login home, DN-20).
    world.drive(m, lambda: world.state(m, c1) in queued or world.state(m, c2) in queued, timeout=120)
    lock = m.canonical("R1").path / "refs" / "heads" / "main.lock"
    lock.write_text("")
    before = len(r2_jobs)

    def stops() -> list[dict[str, Any]]:
        return [e for e in world.events(m, "integrity") if e["payload"].get("ok") is False]

    world.drive(
        m,
        lambda: bool(stops()) and world.state(m, c1) in queued and world.state(m, c2) in queued,
        timeout=120,
    )
    t0 = m.now()
    world.drive(m, lambda: m.now() - t0 > 20 * INTEGRITY_RECHECK_S, timeout=120)
    # Nobody's card is held or counted; the queue waits, and the probe costs no R2 run.
    assert world.state(m, c1) is CardState.QUEUED and world.state(m, c2) is CardState.QUEUED
    assert not world.events(m, "held")
    merge_jobs = {str(j.job_id).rsplit("-", 1)[0] for j in r2_jobs[before:] if str(j.job_id).startswith("M")}
    assert len(merge_jobs) <= 1, [j.job_id for j in r2_jobs]  # the one recheck before the stop
    stop = stops()
    assert len(stop) == 1 and stop[0]["level"] == "high"
    assert "main.lock" in stop[0]["payload"]["problems"][0] and stop[0]["payload"]["note"] == GIT_STOP_KO
    assert store.kv_get(m.conn, kv_infra(c1), 0) in (0, None)
    attempts = {c: len(world.attempts(m, c)) for c in (c1, c2)}
    lock.unlink()
    world.drive(m, lambda: world.state(m, c1) is CardState.MERGED and world.state(m, c2) is CardState.MERGED)
    assert {c: len(world.attempts(m, c)) for c in (c1, c2)} == attempts  # no paid rerun
    assert world.main_files(m)["notes/CH1/a.txt"] == "work\n"
    assert not lock.exists()  # the probe never leaves a lock behind


def test_git_probe_writes_nothing_t12(world: World) -> None:
    m = world.start()
    world.apply(m)
    world.goal(m)
    canonical = m.canonical("R1")
    main = canonical.ref_value("refs/heads/main")
    assert m._git_probe("R1", "refs/heads/main") is None
    lock = canonical.path / "refs" / "heads" / "main.lock"
    lock.write_text("")
    assert "main.lock" in (m._git_probe("R1", "refs/heads/main") or "")
    lock.unlink()
    assert canonical.ref_value("refs/heads/main") == main and not lock.exists()
