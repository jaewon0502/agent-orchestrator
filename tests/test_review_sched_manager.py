"""Review fixes (cluster sched) in the manager's scheduling and result handling.

R5/R12 (leak drops capped), R9 (resume before the worker exits), R11/R13 (transient and
policy_block: backoff, another offering, cap, infra breaker), R18/R26/R45 (CLI detection
failure turns the harness off and moves on), R19 (attempt end and card state in one
transaction), R59 (handoff after a stop), R68 (one lock wait per repo per tick), R80
(leftovers in the event), R81 (keychain read errors), R91 (dependencies read by id), R110
(admission_blocked dedupe).
"""

from __future__ import annotations

import contextlib
import dataclasses
import threading
import time
from pathlib import Path

import pytest

import orch.manager.schedule as sched
from orch import creds, events, gitops, router
from orch.classify import Classification
from orch.dev.facts import LeakSignals
from orch.gitops import DEFAULT_LOCK_TIMEOUT, Canonical, repo_lock
from orch.manager.repos import kv_handoff
from orch.model import CardState
from orch.store import repo as store
from orch.types import Outcome
from test_manager_admission import ONE_ROUTE, sleepers
from test_manager_fakes import World, chores_goal
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)

EXAMPLE_KEY = "AKIA" + "IOSFODNN7EXAMPLE"  # AWS's documentation key, built at run time
#: Chore offerings only on claude (the other roles as in ONE_ROUTE).
CHORE_CLAUDE_ONLY = ONE_ROUTE


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def outcome_on(monkeypatch, outcome: Outcome, harnesses: tuple[str, ...], reason: str = "HTTP 503", **extra):
    """Real attempts, then their result replaced by ``outcome`` on ``harnesses``."""
    real = sched.run_attempt

    def fake_run(plan, **kw):
        r = real(plan, **kw)
        if plan.offering.harness in harnesses:
            cl = Classification(outcome=outcome, reason=reason, counts_as_failure=False)
            return dataclasses.replace(
                r, outcome=outcome, reason=reason, counts_as_failure=False, classification=cl, **extra
            )
        return r

    monkeypatch.setattr(sched, "run_attempt", fake_run)


def harness_of(m, offering_id: str) -> str:
    return next(o.offering.harness for o in store.list_offerings(m.conn) if o.offering.id == offering_id)


def held_or(world: World, m, cid: str, n: int):
    return lambda: world.state(m, cid) is CardState.HELD or len(world.attempts(m, cid)) >= n


# --------------------------------------------------------------------------- R11 / R13


def test_transient_backs_off_then_moves_to_the_next_offering(world, monkeypatch):
    outcome_on(monkeypatch, Outcome.TRANSIENT, ("claude",))
    m = world.start()
    _, cids = world.ready(m, "CH1")
    c1 = cids[0]
    world.drive(m, lambda: len(world.attempts(m, c1)) >= 2, timeout=60)
    a1, a2 = world.attempts(m, c1)[:2]
    assert a1.outcome is Outcome.TRANSIENT and harness_of(m, a1.offering_id) == "claude"
    assert harness_of(m, a2.offering_id) == "agy"  # before: claude again, at once
    assert a2.started_at - a1.ended_at >= sched.INFRA_BACKOFF_S
    world.drive(m, lambda: world.state(m, c1) not in (CardState.READY, CardState.RUNNING), timeout=60)
    assert world.state(m, c1) is not CardState.HELD


def test_transient_everywhere_holds_the_card_after_three(world, monkeypatch):
    outcome_on(monkeypatch, Outcome.TRANSIENT, ("claude", "agy"))
    m = world.start()
    _, cids = world.ready(m, "CH1")
    c1 = cids[0]
    world.drive(m, held_or(world, m, c1, sched.INFRA_HOLD_AFTER + 2), timeout=120)
    atts = world.attempts(m, c1)
    assert world.state(m, c1) is CardState.HELD and len(atts) == sched.INFRA_HOLD_AFTER
    assert world.card(m, c1).hold_reason.startswith(sched.INFRA_HOLD_PREFIX)
    starts = [a.started_at for a in atts]
    assert starts[1] - starts[0] >= sched.INFRA_BACKOFF_S
    assert starts[2] - starts[1] >= 2 * sched.INFRA_BACKOFF_S
    held = [e for e in world.events(m, "held") if e["subjects"].get("card") == c1]
    assert held and held[-1]["level"] == events.Level.HIGH.value


def test_infra_breaker_trips_on_three_cards_and_turns_the_offering_off(world, monkeypatch):
    outcome_on(monkeypatch, Outcome.TRANSIENT, ("claude",))
    m = world.start()
    _, cids = world.ready(m, "CH1", "CH2", "CH3")
    chores = cids[:3]
    world.drive(
        m, lambda: all(len(world.attempts(m, c)) >= 1 and world.attempts(m, c)[0].ended_at for c in chores)
    )
    world.settle(m)
    off = [
        e for e in world.events(m, "offering_disabled") if e["payload"].get("reason") == sched.BREAKER_REASON
    ]
    assert off and off[0]["payload"]["temporary"] is True
    st = m.offering_statuses(m.stops())
    claude = [s for oid, s in st.items() if harness_of(m, oid) == "claude"]
    assert claude and all(s.disabled and s.disabled_reason == sched.BREAKER_REASON for s in claude)
    # The breaker is not a stored disable: a person has nothing to re-enable.
    assert not any(o.disabled for o in store.list_offerings(m.conn))
    world.clock.advance(router.BREAKER_RETEST_S + 1)
    st = m.offering_statuses(m.stops())
    assert not any(s.disabled for oid, s in st.items() if harness_of(m, oid) == "claude")


def test_policy_block_moves_to_another_vendor(world, monkeypatch):
    outcome_on(monkeypatch, Outcome.POLICY_BLOCK, ("claude",), reason="content refused")
    m = world.start()
    _, cids = world.ready(m, "CH1")
    c1 = cids[0]
    world.drive(m, lambda: len(world.attempts(m, c1)) >= 2, timeout=60)
    a1, a2 = world.attempts(m, c1)[:2]
    assert a1.outcome is Outcome.POLICY_BLOCK and harness_of(m, a2.offering_id) == "agy"


def test_policy_block_with_no_other_vendor_holds_for_a_person(world, monkeypatch):
    world.write_routes(CHORE_CLAUDE_ONLY)
    outcome_on(monkeypatch, Outcome.POLICY_BLOCK, ("claude",), reason="content refused")
    m = world.start()
    _, cids = world.ready(m, "CH1")
    c1 = cids[0]
    world.drive(m, held_or(world, m, c1, 3), timeout=60)
    assert world.state(m, c1) is CardState.HELD and len(world.attempts(m, c1)) == 1
    assert world.card(m, c1).hold_reason.startswith(sched.POLICY_BLOCK_HOLD)


# --------------------------------------------------------------------------- R18 / R26 / R45


def test_cli_detection_failure_turns_the_harness_off_and_falls_back(world):
    def exe_for(harness: str) -> str:
        if harness == "claude":
            raise RuntimeError("claude: version_out_of_range")  # PinnedExe on a failed detect
        return str(world.bin / harness)

    m = world.start(exe_for=exe_for)
    _, cids = world.ready(m, "CH1")
    c1 = cids[0]
    world.drive(m, held_or(world, m, c1, 2), timeout=60)
    a1, a2 = world.attempts(m, c1)[:2]
    assert "CLI를 쓸 수 없어 껐습니다" in a1.reason and "version_out_of_range" in a1.reason
    assert harness_of(m, a2.offering_id) == "agy" and world.state(m, c1) is not CardState.HELD
    offs = {o.offering.harness: o for o in store.list_offerings(m.conn)}
    claude = [o for o in store.list_offerings(m.conn) if o.offering.harness == "claude"]
    assert claude and all(o.disabled and "CLI를 쓸 수 없어" in (o.disabled_reason or "") for o in claude)
    assert not offs["agy"].disabled


# --------------------------------------------------------------------------- R81


def test_keychain_read_failure_retries_without_turning_the_offering_off(world, monkeypatch):
    calls = [0]
    real = world.creds.read

    def read(account: str):
        calls[0] += 1
        if calls[0] == 1:
            raise creds.CredentialReadError("키체인을 읽지 못했습니다 (security 종료 코드 36)")
        return real(account)

    monkeypatch.setattr(world.creds, "read", read)
    m = world.start()
    _, cids = world.ready(m, "CH1")
    c1 = cids[0]
    world.drive(m, lambda: len(world.attempts(m, c1)) >= 2, timeout=60)
    a1 = world.attempts(m, c1)[0]
    assert a1.outcome is Outcome.TRANSIENT and "키체인" in a1.reason
    assert not any(o.disabled for o in store.list_offerings(m.conn))  # before: claude turned off


# --------------------------------------------------------------------------- R5 / R12


def test_repeated_leak_drops_hold_the_card(world):
    m = world.start()
    _, cids = world.ready(
        m, "CH1", behave={"C00001": [{"do": "done", "files": {"notes/CH1/a.txt": f"key {EXAMPLE_KEY}\n"}}]}
    )
    c1 = cids[0]
    world.drive(m, held_or(world, m, c1, sched.INFRA_HOLD_AFTER + 2), timeout=120)
    assert world.state(m, c1) is CardState.HELD and len(world.attempts(m, c1)) == sched.INFRA_HOLD_AFTER
    assert world.card(m, c1).hold_reason.startswith(sched.LEAK_HOLD_PREFIX)
    ho = store.kv_get(m.conn, kv_handoff(c1))
    assert ho and ho["last_outcome"]["reason"] == sched.LEAK_HANDOFF_REASON
    # A pattern-only finding is not the offering's credential: nothing is turned off.
    assert not any(o.disabled for o in store.list_offerings(m.conn))


# --------------------------------------------------------------------------- R9 / R59


@pytest.mark.parametrize("scope", ["card", "all"])
def test_resume_before_the_worker_exits_wakes_the_card(world, scope):
    m = world.start()
    _, cids = world.ready(m, "K1", behave=sleepers(1))
    cid = cids[0]
    world.drive(m, lambda: cid in {ra.card_id for ra in m.running.values()}, timeout=60)
    args = {"scope": "card", "target": cid} if scope == "card" else {"scope": "all"}
    world.ok(m, "stop", args)
    assert world.state(m, cid) is CardState.RUNNING
    world.ok(m, "resume", args, verified=True)
    world.drive(m, lambda: world.attempts(m, cid)[0].ended_at is not None, timeout=30, step=0)
    # Before: STOPPED with no stop in force, never scheduled again.
    assert world.state(m, cid) in (CardState.READY, CardState.RUNNING)
    assert store.active_stops(m.conn) == []


def test_stop_still_in_force_keeps_the_card_stopped_with_a_handoff(world):
    m = world.start()
    _, cids = world.ready(m, "K1", behave=sleepers(1))
    cid = cids[0]
    world.drive(m, lambda: cid in {ra.card_id for ra in m.running.values()}, timeout=60)
    with m.conn:
        store.kv_set(m.conn, kv_handoff(cid), {"checks": [{"criterion": 0, "status": "fail"}]}, now=m.now())
    world.ok(m, "stop", {"scope": "card", "target": cid})
    world.drive(m, lambda: world.state(m, cid) is not CardState.RUNNING, timeout=30, step=0)
    assert world.state(m, cid) is CardState.STOPPED
    ho = store.kv_get(m.conn, kv_handoff(cid))
    # Before: no handoff at all; the resumed worker started over without a word.
    assert ho and ho["last_outcome"]["outcome"] == Outcome.SUPERSEDED.value
    assert "멈춤" in ho["last_outcome"]["reason"] and ho["head_sha"]  # where the snapshot is
    assert ho.get("checks") == [{"criterion": 0, "status": "fail"}]  # earlier facts carried over


def test_resume_continues_from_the_stopped_snapshot(world):
    m = world.start()
    sleep_then_done = [{"do": "sleep", "s": 60}, {"do": "done", "files": {"notes/K1/b.txt": "b\n"}}]
    _, cids = world.ready(m, "K1", behave={"C00001": sleep_then_done})
    cid = cids[0]
    world.drive(m, lambda: cid in {ra.card_id for ra in m.running.values()}, timeout=60)
    aid = next(a for a, ra in m.running.items() if ra.card_id == cid)
    world.drive(m, lambda: world.attempts_by(cid) >= 1, timeout=30, step=0)  # the fake CLI is up
    wt = world.paths.worktree(aid)
    (wt / "notes" / "K1").mkdir(parents=True, exist_ok=True)
    (wt / "notes" / "K1" / "a.txt").write_text("half done\n", encoding="utf-8")  # the worker's work so far
    world.ok(m, "stop", {"scope": "card", "target": cid})
    world.drive(m, lambda: world.state(m, cid) is CardState.STOPPED, timeout=30, step=0)
    world.ok(m, "resume", {"scope": "card", "target": cid}, verified=True)
    world.drive(
        m, lambda: len(world.attempts(m, cid)) >= 2 and world.attempts(m, cid)[1].ended_at, timeout=60
    )
    a1, a2 = world.attempts(m, cid)[:2]
    assert a2.start_tree == a1.start_tree  # the diff base stays main: checks see the whole change
    c = m.canonical("R1")
    files = set(c.ls_tree(a2.result_tree))
    # Before: the second attempt started from main and the stopped work was lost.
    assert {"notes/K1/a.txt", "notes/K1/b.txt"} <= files


# --------------------------------------------------------------------------- R19


class Crash(BaseException):
    pass


def test_crash_between_attempt_end_and_card_state_leaves_nothing_stuck(tmp_path):
    w = World(tmp_path)
    m = w.start()
    try:
        _, cids = w.ready(m, "CH1")
        c1 = cids[0]
        orig = m.set_card_state

        def boom(card, state, **kw):
            if card.id == c1 and state is CardState.CHECKING:
                raise Crash()
            return orig(card, state, **kw)

        m.set_card_state = boom
        with pytest.raises(Crash):
            w.drive(m, lambda: False, timeout=60)
        # One transaction: the attempt's end rolled back with the card's move.
        assert w.state(m, c1) is CardState.RUNNING
        assert any(a.ended_at is None for a in w.attempts(m, c1))
    finally:
        m._close_resources()  # simulated death: no shutdown handlers
    # A real death also ends the manager's threads; here the e2e card's attempt thread
    # still runs for a moment. A git or CLI child it forks just before the close shares
    # the old lock fd until it execs, so the new manager's flock fails (ManagerLocked),
    # and the thread still changes the worktree the new manager's recovery removes.
    # Let it end first.
    end = time.monotonic() + 60
    while m.live_threads() and time.monotonic() < end:
        time.sleep(0.01)
    assert m.live_threads() == 0
    m2 = w.start()
    try:
        w.drive(m2, lambda: w.state(m2, c1) is not CardState.RUNNING, timeout=60)
        assert w.state(m2, c1) is not CardState.RUNNING
    finally:
        m2.shutdown(timeout=30)


# --------------------------------------------------------------------------- R80


def test_leftover_processes_are_in_the_attempt_event(world, monkeypatch):
    outcome_on(monkeypatch, Outcome.TRANSIENT, ("claude",), leak_signals=LeakSignals(leftovers_killed=True))
    m = world.start()
    _, cids = world.ready(m, "CH1")
    c1 = cids[0]
    world.drive(m, lambda: len(world.attempts(m, c1)) >= 1 and world.attempts(m, c1)[0].ended_at, timeout=60)
    fin = [e for e in world.events(m, "attempt_finished") if e["subjects"].get("card") == c1]
    assert fin[0]["payload"]["leftovers"]["killed"] is True and fin[0]["level"] == events.Level.WARN.value


# --------------------------------------------------------------------------- R68


def test_a_locked_repo_costs_one_lock_wait_per_tick(world, monkeypatch):
    monkeypatch.setattr(sched, "START_LOCK_TIMEOUT_S", 0.4)
    m = world.start()
    _, cids = world.ready(m, "CH1", "CH2", "CH3")
    chores = cids[:3]
    # The waits are counted, not timed: a tick also commits to SQLite (an fsync each) and
    # rewrites the heartbeat file, so on a busy disk a tick with one wait took over 0.8 s.
    waits: list[int] = []
    timeouts: list[float] = []
    real_lock = Canonical.lock

    def counted(self, timeout=DEFAULT_LOCK_TIMEOUT):
        waits[-1] += 1
        timeouts.append(timeout)
        return real_lock(self, timeout)

    monkeypatch.setattr(Canonical, "lock", counted)
    durations = []
    with contextlib.ExitStack() as stack:
        stack.enter_context(repo_lock(m.canonical("R1").path, timeout=5))
        for _ in range(4):
            waits.append(0)
            t0 = time.monotonic()
            m.tick()
            durations.append(time.monotonic() - t0)
        assert all(m.waiting_reason.get(c) == sched.REPO_LOCKED_REASON for c in chores)
        assert not m.running
    assert waits == [1, 1, 1, 1], durations  # before: one wait per READY card
    assert timeouts == [sched.START_LOCK_TIMEOUT_S] * 4
    world.drive(m, lambda: all(len(world.attempts(m, c)) >= 1 for c in chores), timeout=60)


def test_a_locked_repo_waits_no_longer_than_the_start_lock_timeout(world, monkeypatch):
    monkeypatch.setattr(sched, "START_LOCK_TIMEOUT_S", 0.4)
    m = world.start()
    _, cids = world.ready(m, "CH1", "CH2", "CH3")
    chores = cids[:3]
    # The real repo_lock loop runs, but on a clock that only its own sleeps move: a sleep
    # returns at once and adds to the tick's total. No wall time is read, so load cannot
    # move the result. Only the test thread's calls (the tick's) get this clock.
    slept: list[float] = []
    real_repo_lock = gitops.repo_lock
    tick_thread = threading.get_ident()

    def clocked(path, **kw):
        if threading.get_ident() != tick_thread:
            return real_repo_lock(path, **kw)
        now = 0.0
        reads = 0

        def clock() -> float:
            # A loop that stopped sleeping would never move this clock: fail, do not hang.
            nonlocal reads
            reads += 1
            assert reads < 10_000, "repo_lock kept reading the clock without sleeping"
            return now

        def sleep(s: float) -> None:
            nonlocal now
            now += s
            slept[-1] += s

        return real_repo_lock(path, clock=clock, sleep=sleep, **kw)

    limit = sched.START_LOCK_TIMEOUT_S
    with repo_lock(m.canonical("R1").path, timeout=5), monkeypatch.context() as mp:
        mp.setattr(gitops, "repo_lock", clocked)
        for _ in range(2):
            slept.append(0.0)
            m.tick()
        assert all(m.waiting_reason.get(c) == sched.REPO_LOCKED_REASON for c in chores)
        assert not m.running
    # repo_lock reads the clock between 0.05 s polls, so it may pass the limit by up to one
    # poll; 0.1 s keeps float sums off that edge and still fails a wait raised to 1 s.
    assert all(limit <= s < limit + 0.1 for s in slept), slept


# --------------------------------------------------------------------------- R91


def test_waiting_cards_read_only_their_dependencies(world, monkeypatch):
    m = world.start()
    cards, plan = chores_goal("CH1", "CH2")
    cards[1]["depends_on"] = ["CH1"]
    world.behave({**plan, **sleepers(2)})
    world.apply(m)
    cids = world.add_cards(m, world.goal(m), cards)
    c1, c2 = cids[:2]
    world.drive(m, lambda: world.state(m, c1) is CardState.RUNNING, timeout=60)
    assert world.state(m, c2) is CardState.WAITING
    calls = []
    real = store.list_cards

    def spy(conn, *a, **kw):
        calls.append(kw)
        return real(conn, *a, **kw)

    monkeypatch.setattr(store, "list_cards", spy)
    m._promote_waiting()
    assert not any("repo_id" in kw for kw in calls)  # before: the repo's whole card history
    assert world.state(m, c2) is CardState.WAITING  # its dependency is not merged yet


# --------------------------------------------------------------------------- R110


def test_admission_block_with_moving_numbers_is_one_event(world):
    m = world.start()
    m._note_admission_block(("메모리 압박: 사용 81.5%, 여유 1200MB",))
    m._note_admission_block(("메모리 압박: 사용 82.0%, 여유 1100MB",))
    m._note_admission_block(("메모리 압박: 사용 83.1%, 여유 900MB",))
    assert len(world.events(m, events.Kind.ADMISSION_BLOCKED.value)) == 1
    m._note_admission_block(("동시 작업 상한",))
    assert len(world.events(m, events.Kind.ADMISSION_BLOCKED.value)) == 2
