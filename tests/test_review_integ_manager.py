"""Review fixes, integration cluster, manager level (R10, R17, R39, R43, R74, R77, R98 and the
cross-cluster requests R0, R14, R18/R26/R45 on the judge path, R22, R41, R48, R60, R72, R86, R111).

World fakes only (tests/test_manager_fakes.py): fake CLIs, a fake judge run, a local R2.
"""

from __future__ import annotations

import contextlib
import dataclasses
import subprocess
import sys
import threading
import time
from collections.abc import Callable
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from orch import acceptance, pipeline
from orch.gitops import RepoLockTimeout
from orch.human import render
from orch.manager import checking, judging, schedule
from orch.model import CardState, GoalState
from orch.proc import RunResult
from orch.runners.base import R2Result
from orch.store import repo as store
from test_manager_admission import sleepers
from test_manager_fakes import RED_TEST, JudgeFake, World, chore, chores_goal, crit, e2e, wait_for
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def verdicts(m: Any, card_id: str) -> list[str]:
    rows = m.conn.execute("SELECT verdict FROM verdicts WHERE card_id = ?", (card_id,)).fetchall()
    return [r[0] for r in rows]


class BlockingJudge(JudgeFake):
    """The judge of prompts holding ``key`` runs until the manager stops it (20 s at most),
    then answers PASS anyway: an answer that comes back under a stop."""

    def __init__(self, key: str = "문서 CH1", *, pgid: int | None = None) -> None:
        super().__init__()
        self.key = key
        self.pgid = pgid
        self.entered = threading.Event()
        self.stopped: list[bool] = []
        self.kws: list[dict[str, Any]] = []

    def __call__(self, launch: Any, adapter: Any, **kw: Any) -> RunResult:
        self.kws.append(kw)
        if self.key in " ".join(launch.argv) and not self.stopped:
            if self.pgid is not None and "on_spawn" in kw:
                kw["on_spawn"](SimpleNamespace(pgid=self.pgid, pid=self.pgid))
            self.entered.set()
            stop = kw.get("stop_event")
            self.stopped.append(bool(stop is not None and stop.wait(20)))
        return super().__call__(launch, adapter, **kw)


def judging_chore(world: World, m: Any, judge: BlockingJudge) -> tuple[str, str]:
    gid, (cid, _e) = world.ready(m, "CH1")
    world.drive(m, judge.entered.is_set, timeout=90)
    return gid, cid


# --------------------------------------------------------------------------- R10/R17/R39/R14


def test_full_stop_ends_the_running_judge_and_drops_its_answer(world: World) -> None:
    world.judge = j = BlockingJudge(pgid=987_654_321)
    m = world.start()
    _gid, cid = judging_chore(world, m, j)
    # R14: a running judge holds its memory reservation for attempt admission and shedding.
    assert f"judge:{cid}" in {r.attempt_id for r in m.reservations()}
    world.drive(m, lambda: isinstance(store.kv_get(m.conn, judging.KV_JUDGE_RUNS), dict), timeout=10, step=0)
    assert store.kv_get(m.conn, judging.KV_JUDGE_RUNS)[cid]["pgid"] == 987_654_321

    world.ok(m, "stop")
    world.drive(m, lambda: cid not in m.busy, timeout=30, step=0)
    assert j.stopped == [True]
    assert world.state(m, cid) is CardState.JUDGING  # the card keeps its state
    assert verdicts(m, cid) == []
    # The card's own drop under the stop, wherever another card's judge ended first.
    assert [
        e
        for e in world.events(m, "verdict")
        if e["subjects"].get("card") == cid and e["payload"].get("reason") == judging.STOP_DROPPED_KO
    ]
    assert not store.kv_get(m.conn, judging.KV_JUDGE_RUNS)  # the record went with the run
    for _ in range(3):  # nothing is judged again while stopped
        m.tick()
        world.clock.advance(31)
    assert cid not in m.busy and verdicts(m, cid) == []


def test_offering_stop_reaches_the_judge_of_that_offering(world: World) -> None:
    world.judge = j = BlockingJudge()
    m = world.start()
    _gid, cid = judging_chore(world, m, j)
    side = m.side_jobs[cid]
    assert side.kind == "judge"
    world.ok(m, "stop", {"scope": "offering", "target": side.offering.id})
    world.drive(m, lambda: cid not in m.busy, timeout=30, step=0)
    assert j.stopped == [True] and verdicts(m, cid) == []
    reasons = [e["payload"].get("reason") for e in world.events(m, "verdict")]
    assert judging.STOP_ROUTE_DROPPED_KO in reasons and judging.STOP_DROPPED_KO not in reasons


def test_goal_cancel_ends_the_running_judge(world: World) -> None:
    world.judge = j = BlockingJudge()
    m = world.start()
    gid, cid = judging_chore(world, m, j)
    world.ok(m, "goal_cancel", {"goal_id": gid})
    world.drive(m, lambda: cid not in m.busy, timeout=30, step=0)
    assert j.stopped == [True]
    assert world.state(m, cid) is CardState.CANCELLED and verdicts(m, cid) == []


def test_shutdown_ends_the_running_judge(world: World) -> None:
    world.judge = j = BlockingJudge()
    m = world.start()
    judging_chore(world, m, j)
    t0 = time.monotonic()
    m.shutdown(timeout=30)
    assert j.stopped == [True] and time.monotonic() - t0 < 15


# --------------------------------------------------------------------------- R43/R74: recovery


def test_restart_kills_the_recorded_judge_group_and_its_dir(world: World) -> None:
    m = world.start()
    jdir = m.tmp_dir / "judge-0123abcd"
    jdir.mkdir()
    sleeper = [sys.executable, "-c", "import time; time.sleep(60)"]
    ours = subprocess.Popen([*sleeper, str(jdir)], start_new_session=True)
    other = subprocess.Popen([*sleeper, "/elsewhere/judge-x"], start_new_session=True)
    try:
        runs = {
            "C00001": {"pgid": ours.pid, "dir": str(jdir)},
            "C00002": {"pgid": other.pid, "dir": str(m.tmp_dir / "judge-other")},  # pgid reused
        }
        with m.conn:
            store.kv_set(m.conn, judging.KV_JUDGE_RUNS, runs, now=world.clock())
        m.shutdown()
        m2 = world.start()
        assert ours.wait(timeout=10) is not None  # killed before any judge starts again
        assert other.poll() is None  # not confirmed as ours: left alone
        assert not jdir.exists()
        assert store.kv_get(m2.conn, judging.KV_JUDGE_RUNS) is None
        started = world.events(m2, "manager_started")
        assert any(e["payload"].get("recovered_judges") == ["C00001"] for e in started)
    finally:
        for p in (ours, other):
            p.kill()
            p.wait()


# --------------------------------------------------------------------------- R10/R17/R77: R2


class BlockingR2:
    """Wraps the world's R2: the first job that ``blocks`` picks runs until it is cancelled
    (20 s at most); every other job runs on the inner backend."""

    def __init__(self, inner: Any, blocks: Callable[[Any], bool] = lambda job: True) -> None:
        self.inner = inner
        self.blocks = blocks
        self.entered = threading.Event()
        self.release = threading.Event()
        self.cancelled: list[str] = []
        self.blocked = False
        self.held: str | None = None

    def describe(self) -> dict[str, object]:
        return self.inner.describe()

    def run(self, job: Any) -> R2Result:
        if not self.blocked and self.blocks(job):
            self.blocked = True
            self.held = job.job_id
            self.entered.set()
            self.release.wait(20)
            return R2Result(job_id=job.job_id, results=())
        return self.inner.run(job)

    def cancel(self, job_id: str) -> bool:
        self.cancelled.append(job_id)
        self.release.set()
        return True


def test_card_stop_cancels_the_running_r2_job_and_counts_nothing(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    # CH1's and the e2e card's checks run at once, each on its own thread: block CH1's own
    # R2 job, whichever card reaches R2 first (S46).
    on = threading.local()
    real = pipeline.run_checks

    def tagged(canonical: Any, **kw: Any) -> Any:
        on.slug = kw["card"].spec.slug
        try:
            return real(canonical, **kw)
        finally:
            on.slug = None

    monkeypatch.setattr(pipeline, "run_checks", tagged)
    world.r2 = r2 = BlockingR2(world.r2, blocks=lambda job: getattr(on, "slug", None) == "CH1")
    m = world.start()
    _gid, (cid, _e) = world.ready(m, "CH1")
    world.drive(m, r2.entered.is_set, timeout=90)
    world.ok(m, "stop", {"scope": "card", "target": cid})
    world.drive(m, lambda: cid not in m.busy, timeout=30, step=0)
    assert r2.cancelled == [r2.held]
    assert r2.held is not None and r2.held.split("-")[0] == world.attempts(m, cid)[0].id
    assert world.state(m, cid) is CardState.CHECKING
    assert not [e for e in world.events(m, "check_failed") if e["subjects"].get("card") == cid]
    card = world.card(m, cid)
    assert store.get_lineage(m.conn, card.lineage_id).strikes == 0
    assert not store.kv_get(m.conn, schedule.kv_infra(cid))
    assert len(world.attempts(m, cid)) == 1  # the paid result is kept for the resume


# --------------------------------------------------------------------------- R22, R111


def test_checks_that_meet_a_busy_repo_lock_run_again_for_the_same_attempt(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    real = pipeline.run_checks
    calls: list[str] = []

    def flaky(canonical: Any, **kw: Any) -> Any:
        calls.append(kw["job_id"])
        if len(calls) == 1:
            raise RepoLockTimeout("repository lock busy: test")
        return real(canonical, **kw)

    monkeypatch.setattr(checking.pipeline, "run_checks", flaky)
    m = world.start()
    gid, (cid, _e) = world.ready(m, "CH1")
    world.drive(m, lambda: len(calls) >= 1 and cid not in m.busy, timeout=90, step=0.5)
    assert world.state(m, cid) is CardState.CHECKING
    assert m.waiting_reason.get(cid) == checking.LOCK_WAIT_KO
    world.drive(m, lambda: store.get_goal(m.conn, gid).state is GoalState.DONE, timeout=120)
    assert len(world.attempts(m, cid)) == 1 and calls[0] == calls[1]
    assert not store.kv_get(m.conn, schedule.kv_infra(cid))


class DirtyR2:
    """The world's R2, but every job leaves something it could not remove."""

    def __init__(self, inner: Any) -> None:
        self.inner = inner

    def describe(self) -> dict[str, object]:
        return self.inner.describe()

    def run(self, job: Any) -> R2Result:
        res = self.inner.run(job)
        return dataclasses.replace(res, cleanup_error="R2 컨테이너를 지우지 못했습니다: 시험")


def test_r2_cleanup_problems_become_warn_events(world: World) -> None:
    world.r2 = DirtyR2(world.r2)
    m = world.start()
    gid, (cid, _e) = world.ready(m, "CH1")
    world.drive(m, lambda: store.get_goal(m.conn, gid).state is GoalState.DONE, timeout=120)
    evs = world.events(m, "r2_cleanup")
    assert evs and all(e["level"] == "warn" for e in evs)
    assert any(e["subjects"].get("card") == cid for e in evs)
    assert all("지우지 못했습니다" in e["payload"]["reason"] for e in evs)


# --------------------------------------------------------------------------- R86 (merge side)


def test_merge_records_the_raised_size(world: World) -> None:
    m = world.start()
    cards, plan = chores_goal("CH1")
    cards[0] = chore("CH1", paths=("notes/CH1/**", "auth/**"))
    plan["C00001"] = [{"do": "done", "files": {"notes/CH1/a.txt": "work\n", "auth/login.py": "X = 1\n"}}]
    world.behave(plan)
    world.apply(m)
    gid = world.goal(m)
    cid, _e = world.add_cards(m, gid, cards)
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=120)
    notes = [
        e["payload"].get("size") or ""
        for e in world.events(m, "card_state")
        if e["subjects"].get("card") == cid and e["payload"].get("state") == "merging"
    ]
    assert any(n.startswith("크기 상향") and "auth/login.py" in n for n in notes), notes


# --------------------------------------------------------------------------- R48, R60


class GatePacer:
    """Stands in for router.ReleasePacer: a card may start only when ``allow``."""

    def __init__(self) -> None:
        self.allow = False
        self.started_ids: list[str] = []

    def retain(self, items: Any) -> None:
        list(items)

    def may_start(self, item: str, now: float) -> bool:
        return self.allow

    def wait(self, item: str, reset_at: float | None) -> None:
        pass

    def started(self, item: str) -> None:
        self.started_ids.append(item)


def test_ready_cards_wait_for_their_release_slot(world: World) -> None:
    m = world.start()
    m.__dict__["_attempt_release_pacer"] = pacer = GatePacer()
    _gid, (cid, _e) = world.ready(m, "CH1")
    for _ in range(4):
        m.tick()
        world.clock.advance(31)
    assert not m.running and world.attempts(m, cid) == []
    assert m.waiting_reason.get(cid) == schedule.RELEASE_WAIT_REASON
    pacer.allow = True
    world.drive(m, lambda: bool(world.attempts(m, cid)), timeout=30)
    assert cid in pacer.started_ids


MUL_DIV_E2E = (
    "def test_flow():\n    from calc import mul\n    from ops import div\n\n"
    "    assert div(mul(2, 3), 3) == 2\n"
)
DIV_TEST = "def test_div():\n    from ops import div\n\n    assert div(6, 3) == 2\n"
CALC_WITH_MUL = "def add(a, b):\n    return a + b\n\n\ndef mul(a, b):\n    return a * b\n"


def two_builds_one_test_card() -> tuple[list[dict[str, Any]], dict[str, Any]]:
    cards = [
        {
            "slug": "T1",
            "kind": "test",
            "title": "mul과 div 수락 테스트",
            "instructions": "tests/acceptance 아래에 mul과 div 테스트를 쓴다",
            "owns_paths": ["tests/acceptance/mul/**", "tests/acceptance/div/**"],
            "done_criteria": [crit("pytest", "tests/acceptance", "-q", tests_min=3)],
        },
        {
            "slug": "B1",
            "kind": "build",
            "title": "mul 구현",
            "instructions": "calc.py에 mul을 더한다",
            "owns_paths": ["calc.py"],
            "acceptance": {
                "card": "T1",
                "paths": ["tests/acceptance/mul/**"],
                "test_ids": ["test_mul", "test_mul_zero"],
            },
            "done_criteria": [crit("pytest", "tests/acceptance/mul", "-q", tests_min=2)],
        },
        {
            "slug": "B2",
            "kind": "build",
            "title": "div 구현",
            "instructions": "ops.py에 div를 만든다",
            "owns_paths": ["ops.py"],
            "acceptance": {"card": "T1", "paths": ["tests/acceptance/div/**"], "test_ids": ["test_div"]},
            "done_criteria": [crit("pytest", "tests/acceptance/div", "-q", tests_min=1)],
        },
        e2e(MUL_DIV_E2E),
    ]
    behave = {
        "C00001": [
            {
                "do": "done",
                "files": {
                    "tests/acceptance/mul/test_mul.py": RED_TEST,
                    "tests/acceptance/div/test_div.py": DIV_TEST,
                },
            }
        ],
        "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}],
        "C00003": [{"do": "done", "files": {"ops.py": "def div(a, b):\n    return a / b\n"}}],
        "C00004": [{"do": "done", "files": {"tests/e2e/test_flow.py": MUL_DIV_E2E}}],
    }
    return cards, behave


def test_a_build_starts_with_only_its_own_acceptance_tests(world: World) -> None:
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    cards, behave = two_builds_one_test_card()
    world.behave(behave)
    t1, b1, b2, _e = world.add_cards(m, gid, cards)
    world.drive(m, lambda: store.get_goal(m.conn, gid).state is GoalState.DONE, timeout=180)
    c = m.canonical("R1")
    for card_id, own, other in (
        (b1, "tests/acceptance/mul/test_mul.py", "tests/acceptance/div/test_div.py"),
        (b2, "tests/acceptance/div/test_div.py", "tests/acceptance/mul/test_mul.py"),
    ):
        att = [a for a in world.attempts(m, card_id) if a.result_tree][-1]
        files = c.ls_tree(att.start_tree)
        assert own in files and other not in files, (card_id, sorted(files))
    assert world.state(m, t1) is CardState.MERGED
    main = world.main_files(m)
    assert "tests/acceptance/mul/test_mul.py" in main and "tests/acceptance/div/test_div.py" in main


def test_merge_back_pressure_holds_new_build_attempts(world: World) -> None:
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    cards, behave = two_builds_one_test_card()
    world.behave(behave)
    msg = "병합 대기열이 밀려 새 빌드 시도를 미룹니다"
    m.merge_backpressure_ko = lambda repo_id: msg
    t1, b1, b2, _e = world.add_cards(m, gid, cards)
    world.drive(m, lambda: m.waiting_reason.get(b1) == msg and m.waiting_reason.get(b2) == msg, timeout=90)
    for _ in range(3):
        m.tick()
        world.clock.advance(31)
    assert world.attempts(m, b1) == [] and world.attempts(m, b2) == []
    del m.merge_backpressure_ko  # the queue drained
    world.drive(m, lambda: bool(world.attempts(m, b1)) and bool(world.attempts(m, b2)), timeout=60)


# --------------------------------------------------------------------------- R72


def test_disk_floor_reclaim_drops_what_finished_cards_left(world: World) -> None:
    m = world.start()
    gid, (cid, eid) = world.ready(m, "CH1")
    world.drive(m, lambda: store.get_goal(m.conn, gid).state is GoalState.DONE, timeout=120)
    c = m.canonical("R1")
    main = c.rev_parse("refs/heads/main")
    aid = world.attempts(m, cid)[0].id
    with c.lock():
        c.run(["update-ref", f"refs/orch/wip/{aid}", main])
    m.paths.worktree(aid).mkdir(parents=True)
    (m.paths.worktree(aid) / "left.txt").write_text("x\n", encoding="utf-8")

    assert m.disk_floor_reclaim() is True
    assert m.disk_floor_reclaim() is False  # one at a time, and rate-limited
    world.settle(m)
    assert c.ref_value(f"refs/orch/wip/{aid}") is None
    assert not m.paths.worktree(aid).exists()
    evs = [e for e in world.events(m, "admission_blocked") if "reclaim" in e["payload"]]
    assert evs and evs[-1]["payload"]["reclaim"]["error"] is None
    assert c.rev_parse("refs/heads/main") == main
    assert m.disk_floor_reclaim() is False
    world.clock.advance(schedule.DISK_RECLAIM_EVERY_S + 1)
    assert m.disk_floor_reclaim() is True
    world.settle(m)


# --------------------------------------------------------------------------- R18/R26/R45 judge path, R41


def test_a_slow_cli_detection_for_a_judge_turns_nothing_off(world: World) -> None:
    fails: list[str] = []

    def exe_for(harness: str) -> str:
        if threading.current_thread().name.startswith("orch-judge-") and not fails:
            fails.append(harness)
            raise RuntimeError(f"{harness}: timeout")  # PinnedExe: `--version` was slow
        return str(world.bin / harness)

    m = world.start(exe_for=exe_for)
    gid, (cid, _e) = world.ready(m, "CH1")
    world.drive(m, lambda: store.get_goal(m.conn, gid).state is GoalState.DONE, timeout=120)
    assert fails
    assert not [o.offering.id for o in store.list_offerings(m.conn) if o.disabled]


def test_one_judge_dispatch_that_raises_does_not_block_the_others(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    real = judging.JudgeMixin._dispatch_judge
    boom: list[str] = []

    def dispatch(self: Any, card: Any, *a: Any) -> bool:
        if card.spec.slug == "CH1":
            boom.append(card.id)
            raise RuntimeError("test: dispatch failed")
        if card.spec.slug == "CH2" and not boom:
            # The two cards' workers and checks race (S37): CH2's judge starts only in a
            # pass where CH1 (listed first) is JUDGING and its dispatch has raised.
            return False
        return real(self, card, *a)

    monkeypatch.setattr(judging.JudgeMixin, "_dispatch_judge", dispatch)
    m = world.start()
    _gid, (c1, c2, _e) = world.ready(m, "CH1", "CH2")
    end = time.monotonic() + 120
    while not verdicts(m, c2):
        assert time.monotonic() < end, world.describe(m)
        with contextlib.suppress(RuntimeError):  # the loop logs a phase error and goes on
            m.tick()
        world.clock.advance(31)
        time.sleep(0.02)
    assert boom and verdicts(m, c1) == []
    assert m.waiting_reason.get(c1) == judging.DISPATCH_FAILED_KO


# --------------------------------------------------------------------------- R98


def test_a_shed_attempt_records_what_it_had_spent(world: World) -> None:
    m = world.start()
    world.ready(m, "P1", "P2", "P3", behave=sleepers(3))
    world.drive(m, lambda: len(m.running) >= 3, timeout=60)
    newest = max(m.running.values(), key=lambda ra: ra.started_at)
    calm = (world.meter.pressure, world.meter.h)
    world.meter.urgent()
    world.clock.advance(5)
    world.drive(m, lambda: newest.stop_kind is not None, timeout=30, step=3)
    # One shed is the point here. Lift the pressure before waiting for the shed worker
    # to end: on a busy machine that wait can outlast the 20 s shed interval of the
    # manager clock, and a second attempt would be shed too.
    world.meter.pressure, world.meter.h = calm
    world.drive(m, lambda: newest.attempt_id not in m.running, timeout=30, step=3)
    fin = [
        e for e in world.events(m, "attempt_finished") if e["subjects"].get("attempt") == newest.attempt_id
    ]
    waste = fin[0]["payload"]["shed_waste"]
    assert set(waste) == {"tokens", "usd_est"} and waste["tokens"] >= 0
    total = store.kv_get(m.conn, render.SHED_WASTE_KV)
    assert total["attempts"] == 1 and total["tokens"] == waste["tokens"]
    view = m.top_view()
    assert view.shed_waste_attempts == 1
    assert "덜어내기 낭비 시도 1개" in render.render_top(view, color=False)


# --------------------------------------------------------------------------- R64


def test_an_unrecorded_pin_ref_is_taken_back(world: World) -> None:
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    cards, _plan = chores_goal("CH1")
    cid, _e = world.add_cards(m, gid, cards)
    c = m.canonical("R1")
    main = c.rev_parse("refs/heads/main")
    ref = acceptance.pin_ref(cid)
    with c.lock():
        c.run(["update-ref", ref, main])
    m._discard_pin(cid, SimpleNamespace(ref=ref, commit=main))
    assert m.busy.get(cid) == "unpin"  # the card waits for it
    assert wait_for(lambda: (m._drain_results() or True) and cid not in m.busy)
    assert c.ref_value(ref) is None
    # A ref that moved on is not this pin's: it stays.
    with c.lock():
        c.run(["update-ref", ref, main])
    m._discard_pin(cid, SimpleNamespace(ref=ref, commit="1" * 40))
    assert wait_for(lambda: (m._drain_results() or True) and cid not in m.busy)
    assert c.ref_value(ref) == main
