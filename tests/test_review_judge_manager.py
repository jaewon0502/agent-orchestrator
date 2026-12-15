"""Review fixes, judge cluster, manager side (R7, R8, R14, R37, R40, R48, R65, R69, R84-R87, R89).

World fakes only (tests/test_manager_fakes.py): fake CLIs, a fake judge run, fake measurements.
"""

from __future__ import annotations

import dataclasses
import threading
import time
from pathlib import Path
from typing import Any

import pytest

from orch import acceptance, admission, judge, router
from orch.gitops import RepoLockTimeout
from orch.model import CardState
from orch.proc import RunResult
from orch.router import BundleState
from orch.store import repo as store
from orch.types import Init, Result, Usage
from test_manager_fakes import PASS_OUT, JudgeFake, World, chore, chores_goal
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)

PC_OUT = {
    "verdict": "PASS_CONDITIONAL",
    "findings": [{"text": "rename x", "severity": "low"}],
    "repro_tests": [],
}
FULL = {"sonnet": "claude-sonnet-5", "opus": "claude-opus-5-5"}


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def verdict_rows(m: Any, card_id: str) -> list[tuple[str, str]]:
    rows = m.conn.execute(
        "SELECT verdict, diversity FROM verdicts WHERE card_id = ? ORDER BY rowid", (card_id,)
    )
    return [tuple(r) for r in rows.fetchall()]


def judge_ledger(m: Any) -> list[Any]:
    return m.conn.execute("SELECT * FROM ledger WHERE attempt_id IS NULL ORDER BY id").fetchall()


def tick_for(world: World, m: Any, seconds: float, step: float) -> None:
    end = world.clock() + seconds
    while world.clock() < end:
        m.tick()
        world.clock.advance(step)
        time.sleep(0.01)


# --------------------------------------------------------------------------- R7: aliases end to end


class FullIdJudge(JudgeFake):
    """The Claude CLI reports full model ids, as the real one does."""

    def __call__(self, launch: Any, adapter: Any, **kw: Any) -> RunResult:
        res = super().__call__(launch, adapter, **kw)
        evs = []
        for e in res.events:
            if isinstance(e, Init) and e.model in FULL:
                e = dataclasses.replace(e, model=FULL[e.model])
            if isinstance(e, Result):
                e = dataclasses.replace(e, served_models=tuple(FULL.get(x, x) for x in e.served_models))
            evs.append(e)
        res.events = evs
        return res


def test_helper_first_build_is_not_judged_by_its_own_model_r7(world: World) -> None:
    world.judge = FullIdJudge()
    exe = world.bin / "claude"
    text = exe.read_text(encoding="utf-8")
    old_model, old_usage = 'model = flag("--model") or "m"', '"modelUsage": {model: {'
    assert old_model in text and old_usage in text
    text = text.replace(old_model, f'model = {FULL!r}.get(flag("--model") or "m", "m")')
    helper = '"claude-haiku-4-5": {"inputTokens": 5, "outputTokens": 1, "costUSD": 0.0}, '
    exe.write_text(text.replace(old_usage, '"modelUsage": {' + helper + "model: {"), encoding="utf-8")
    m = world.start()
    # The agy judge is spent (DN-24: a routes.toml without it is refused at apply).
    m.bundles[("google:subscription", None)] = BundleState(exhausted_until=world.clock() + 10 * 86400)
    _, (cid, _e) = world.ready(m, "CH1")
    world.drive(m, lambda: cid in m.judge_waiting, timeout=90)
    tick_for(world, m, 3600, 60.0)
    world.settle(m)
    # The chore was built by "sonnet" (recorded as the helper); the only judge is "sonnet".
    assert world.state(m, cid) is CardState.JUDGING
    assert verdict_rows(m, cid) == []  # no judge of the chore ran (the e2e card's may)


# --------------------------------------------------------------------------- R8: same-model PASS


class DriftedAliasJudge(JudgeFake):
    """Every Claude judge is served "sonnet", whatever alias it was routed to."""

    def __call__(self, launch: Any, adapter: Any, **kw: Any) -> RunResult:
        res = super().__call__(launch, adapter, **kw)
        if adapter.harness == "claude":
            evs = []
            for e in res.events:
                if isinstance(e, Init):
                    e = dataclasses.replace(e, model="sonnet")
                if isinstance(e, Result):
                    e = dataclasses.replace(e, served_models=("sonnet",))
                evs.append(e)
            res.events = evs
        return res


SONNET_CHORE_OPUS_VERIFY = """
[roles.plan]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.test]
offerings = [{ harness = "agy", route = "google_plan", model = "default", effort = "high" }]
[roles.build]
offerings = [{ harness = "claude", route = "claude_plan", model = "alt_tier", effort = "high" }]
[roles.verify]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.chore]
offerings = [{ harness = "claude", route = "claude_plan", model = "alt_tier", effort = "medium" }]
"""


def test_same_model_pass_is_not_judged_again_every_15_minutes_r8(world: World) -> None:
    world.judge = DriftedAliasJudge()
    world.write_routes(SONNET_CHORE_OPUS_VERIFY)
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1")
    world.drive(m, lambda: bool(verdict_rows(m, cid)), timeout=90)
    tick_for(world, m, 2 * 3600, 60.0)
    world.settle(m)
    assert verdict_rows(m, cid) == [("PASS", "same_model_fresh")]
    assert world.state(m, cid) is CardState.JUDGING
    assert "구현 모델과 같습니다" in m.judge_waiting[cid]


# --------------------------------------------------------------------------- R14: admission


class GatedJudge(JudgeFake):
    """Holds every judge run until ``go`` is set."""

    def __init__(self) -> None:
        super().__init__()
        self.go = threading.Event()
        self.entered = threading.Event()

    def __call__(self, launch: Any, adapter: Any, **kw: Any) -> RunResult:
        self.entered.set()
        assert self.go.wait(30)
        return super().__call__(launch, adapter, **kw)


def test_judges_wait_for_admission_and_hold_a_reservation_r14(world: World) -> None:
    world.judge = GatedJudge()
    m = world.start()
    _, cids = world.ready(m, "J1", "J2", "J3")
    chores = cids[:3]
    m._dispatch_judges = lambda: None  # hold judges until the pressure is set
    world.drive(m, lambda: all(world.state(m, c) is CardState.JUDGING for c in chores), timeout=120)
    world.settle(m)
    world.meter.urgent()
    world.clock.advance(admission.MAC_PERIOD_S + 1)
    m.tick()
    assert m.places.mac.state is not None and m.places.mac.state.admit_stopped
    del m._dispatch_judges
    for _ in range(5):
        m.tick()
        world.clock.advance(3.0)
        time.sleep(0.02)
    assert world.judge.calls == [] and not world.judge.entered.is_set()
    assert any(m.waiting_reason.get(c, "").startswith("입장 심사") for c in chores)
    # Pressure gone: a judge starts and holds its reservation while it runs.
    world.meter.pressure, world.meter.h = "normal", 200 * (1 << 30)
    world.drive(m, lambda: bool(m.judge_state.running), timeout=60)
    res = {r.attempt_id: r.expected_peak for r in m._admission_reservations()}
    running = next(iter(m.judge_state.running))
    assert res[f"judge:{running}"] == admission.prior_peak(
        "agy", world.card(m, running).spec.kind, False, False
    )
    world.judge.go.set()
    world.drive(m, lambda: all(world.state(m, c) is CardState.MERGED for c in chores), timeout=180)
    assert m.judge_state.running == {} and m.judge_reservations() == []


# --------------------------------------------------------------------------- R40: builder alive


def test_builder_alive_refusal_does_not_blame_the_offering_r40(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    gone = {"at": float("inf")}

    def fake_live(pgids: Any) -> list[int]:
        return list(pgids) if world.clock() < gone["at"] else []

    kw = dict(judge.run_judge.__kwdefaults__)
    kw["live_pgids"] = fake_live
    monkeypatch.setattr(judge.run_judge, "__kwdefaults__", kw)
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1")
    world.drive(m, lambda: "구현 작업자" in m.waiting_reason.get(cid, ""), timeout=60, step=1.0)
    assert m.judge_excluded.get(cid) is None
    gone["at"] = world.clock() + 40.0  # the builder's group lingers 40 s more
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=60, step=10.0)
    # The chore's only verdict is from the cross-vendor judge, not the same-model fallback.
    rows = m.conn.execute("SELECT verifier_offering FROM verdicts WHERE card_id = ?", (cid,)).fetchall()
    assert [r[0].split(".")[0] for r in rows] == ["agy"]


# --------------------------------------------------------------------------- R48: reset pacing

PACE_ROUTES = """
[roles.plan]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.test]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.build]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.verify]
offerings = [
  { harness = "agy", route = "google_plan", model = "default", effort = "high" },
  { harness = "claude", route = "claude_plan", model = "alt_tier", effort = "high" },
]
[roles.chore]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "medium" }]
"""


def test_waiting_judges_are_released_at_the_reset_pace_r48(world: World) -> None:
    world.write_routes(PACE_ROUTES)
    m = world.start()
    _, cids = world.ready(m, "W1", "W2", "W3", "W4", "W5")
    chores = cids[:5]
    drive_s = 240.0
    # drive() moves the clock world.step and sleeps at least 0.02 s per pass: the window
    # outlasts all it can move in drive_s, however slow the workers are (S47).
    reset = m.now() + drive_s / 0.02 * world.step + 3600
    m.bundles[("google:subscription", None)] = BundleState(exhausted_until=reset)
    m.bundles[("anthropic:subscription", "seven_day_sonnet")] = BundleState(
        exhausted_until=reset, models=frozenset({"sonnet"})
    )

    def all_wait_on_the_limits() -> bool:
        # Every card, the e2e card too: it is usually still in its red check when the chores
        # wait, reaches JUDGING only after the reset, never waited on it and starts unpaced
        # next to the first paced chore (2 calls whenever that chore's jitter is under 1 s).
        # Not on their build workers: a worker group that outlives JUDGE_BUILDER_HOLD_S of
        # the fast manager clock (a busy machine) also puts its card in judge_waiting, but
        # with no reset to pace it, so it would start unpaced after the reset.
        why = [m.judge_waiting.get(c) for c in cids]
        return all(w is not None and judge.BUILDER_ALIVE_KO not in w for w in why)

    world.drive(m, all_wait_on_the_limits, timeout=drive_s)
    assert world.judge.calls == []
    world.clock.t = reset + 1
    m.tick()
    world.settle(m)
    assert len(world.judge.calls) <= 1  # max(1, 20 % of the waiting set) per minute (§4.4)
    world.drive(m, lambda: all(world.state(m, c) is CardState.MERGED for c in chores), timeout=240, step=20.0)


def test_reset_pace_test_holds_when_the_first_slot_is_the_reset(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    # Before: the first chore's slot came at the reset (a jitter under 1 s, about one run
    # in 120; every run with none) and the e2e card started next to it: 2 calls.
    monkeypatch.setattr(router, "RELEASE_JITTER_MAX_S", 0.0)
    test_waiting_judges_are_released_at_the_reset_pace_r48(world)


# --------------------------------------------------------------------------- R65: atomic verdict


def test_verdict_and_card_move_commit_together_r65(world: World) -> None:
    m = world.start()
    _, cids = world.ready(m, "CH1")
    crashed_on: list[str] = []

    def crash(card: Any, *a: Any, **k: Any) -> None:
        crashed_on.append(card.id)
        raise RuntimeError("manager died here")

    m._on_pass = crash
    try:
        end = time.monotonic() + 60
        while not crashed_on and time.monotonic() < end:
            try:
                m.tick()
            except RuntimeError as e:
                assert "manager died here" in str(e)
            world.clock.advance(world.step)
            time.sleep(0.02)
    finally:
        del m._on_pass
    assert crashed_on
    cid = crashed_on[0]  # the chore or the e2e card, whichever was judged first
    assert verdict_rows(m, cid) == []  # rolled back with the card's move
    assert world.state(m, cid) is CardState.JUDGING
    world.drive(m, lambda: all(world.state(m, c) is CardState.MERGED for c in cids), timeout=90)
    assert [v for v, _ in verdict_rows(m, cid)] == ["PASS"]


# --------------------------------------------------------------------------- R69, R87: pin errors


def test_busy_lock_at_pin_keeps_the_paid_pass_r69_r87(world: World, monkeypatch: pytest.MonkeyPatch) -> None:
    real_pin = acceptance.pin
    calls = {"n": 0}

    def flaky_pin(*a: Any, **k: Any) -> Any:
        calls["n"] += 1
        if calls["n"] == 1:
            raise RepoLockTimeout("repository lock busy: R1.git.lock")
        return real_pin(*a, **k)

    monkeypatch.setattr(acceptance, "pin", flaky_pin)
    world.judge.verdicts["종단 수락"] = [PASS_OUT]
    m = world.start()
    _, (cid, eid) = world.ready(m, "CH1")
    world.drive(m, lambda: bool(verdict_rows(m, eid)), timeout=90)
    assert calls["n"] == 1 and [v for v, _ in verdict_rows(m, eid)] == ["PASS"]
    assert m.judge_excluded.get(eid) is None
    assert world.state(m, eid) is CardState.JUDGING  # the PASS waits for its pin
    world.drive(m, lambda: world.state(m, eid) in (CardState.PINNED, CardState.MERGED), timeout=90)
    assert world.judge._used["종단 수락"] == 1  # pinned again, not judged again
    assert [v for v, _ in verdict_rows(m, eid)] == ["PASS"]


# --------------------------------------------------------------------------- R84: conditional fix


def test_pass_conditional_after_a_failed_fix_is_a_first_one_again_r84(world: World) -> None:
    m = world.start()
    world.judge.verdicts["문서 CH1"] = [PC_OUT, PC_OUT]
    done = {"do": "done", "files": {"notes/CH1/a.txt": "work\n"}}
    done2 = {"do": "done", "files": {"notes/CH1/a.txt": "work v3\n"}}
    _, (cid, _e) = world.ready(m, "CH1", behave={"C00001": [done, "nochange", done2]})
    world.drive(m, lambda: [v for v, _ in verdict_rows(m, cid)].count("PASS_CONDITIONAL") >= 2, timeout=120)
    lin = store.get_lineage(m.conn, world.card(m, cid).lineage_id)
    # Attempt 2 (the fix) failed and counted; attempt 3's PASS_CONDITIONAL is a first one.
    assert lin.strikes == 1
    reasons = [e["payload"].get("reason") for e in world.events(m, "card_state")]
    assert "조건부 통과가 두 번 이어짐" not in reasons


# --------------------------------------------------------------------------- R85, R89: ledger


class TimedOutJudge(JudgeFake):
    def __call__(self, launch: Any, adapter: Any, **kw: Any) -> RunResult:
        self.calls.append((adapter.harness, "timeout"))
        evs = [Init(harness=adapter.harness, model="m", permission_mode="plan")]
        return RunResult(exit_code=None, timed_out=True, events=evs, duration_s=1200.0, pid=4242, pgid=4242)


def test_timed_out_judge_still_has_a_ledger_row_with_duration_r85(world: World) -> None:
    world.judge = TimedOutJudge()
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1")
    world.drive(m, lambda: len(world.judge.calls) >= 1 and m.idle(), timeout=90)
    m.tick()
    rows = judge_ledger(m)
    assert rows and rows[0]["duration_s"] == 1200.0


class UsageGatedJudge(GatedJudge):
    """Every judge reports usage (the agy fake reports none)."""

    def __call__(self, launch: Any, adapter: Any, **kw: Any) -> RunResult:
        res = super().__call__(launch, adapter, **kw)
        usage = Usage(input_tokens=1000, output_tokens=50)
        res.events = [dataclasses.replace(e, usage=usage) if isinstance(e, Result) else e for e in res.events]
        return res


def test_judge_of_a_cancelled_goal_keeps_its_ledger_row_r89(world: World) -> None:
    world.judge = UsageGatedJudge()
    m = world.start()
    gid, (cid, _e) = world.ready(m, "CH1")
    world.drive(m, lambda: world.judge.entered.is_set(), timeout=90)
    world.ok(m, "goal_cancel", {"goal_id": gid})
    world.judge.go.set()
    world.settle(m)
    assert world.state(m, cid) is CardState.CANCELLED
    rows = judge_ledger(m)
    assert len(rows) == len(world.judge.calls) >= 1
    assert all(r["tokens_in"] == 1000 for r in rows)


# --------------------------------------------------------------------------- R86: size note


def test_raised_size_is_recorded_on_the_verdict_r86(world: World) -> None:
    m = world.start()
    cards, plan = chores_goal("CH1")
    cards[0] = chore("CH1", paths=("notes/CH1/**", "auth/**"))
    plan["C00001"] = [{"do": "done", "files": {"notes/CH1/a.txt": "work\n", "auth/login.py": "X = 1\n"}}]
    world.behave(plan)
    world.apply(m)
    gid = world.goal(m)
    cid, _e = world.add_cards(m, gid, cards)
    world.drive(m, lambda: bool(verdict_rows(m, cid)), timeout=90)
    evs = [
        e
        for e in world.events(m, "verdict")
        if e["subjects"].get("card") == cid and e["payload"].get("verdict")
    ]
    note = evs[0]["payload"].get("size") or ""
    assert note.startswith("크기 상향") and "auth/login.py" in note


# --------------------------------------------------------------------------- R37: judge dir


class CwdJudge(JudgeFake):
    def __init__(self) -> None:
        super().__init__()
        self.cwds: list[str] = []

    def __call__(self, launch: Any, adapter: Any, **kw: Any) -> RunResult:
        self.cwds.append(str(launch.cwd))
        return super().__call__(launch, adapter, **kw)


def test_judge_snapshot_is_not_inside_the_build_attempt_dir_r37(world: World) -> None:
    world.judge = CwdJudge()
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1")
    world.drive(m, lambda: bool(world.judge.cwds), timeout=90)
    attempts_root = str(world.paths.attempt_dir("A1").parent)
    assert world.judge.cwds and not any(c.startswith(attempts_root) for c in world.judge.cwds)
