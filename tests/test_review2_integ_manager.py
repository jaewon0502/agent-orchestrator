"""Review round 2, integration fixer: manager-level regressions (S38, ...)."""

from __future__ import annotations

import time
from pathlib import Path
from typing import Any

import pytest

from orch import judge, pipeline
from orch.classify import Classification
from orch.manager.schedule import INFRA_HOLD_PREFIX
from orch.model import CardState, Diversity
from orch.store import repo as store
from orch.types import Outcome
from test_manager_fakes import CALC_WITH_MUL, World, chores_goal, crit
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)
from test_review2_sched_manager import E2E_BODY, MUL_TEST_DATA, helper_cards


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


# --------------------------------------------------------------------------- S38


def test_a_ready_backlog_does_not_delay_a_waiting_judge_s38(world: World) -> None:
    """S38: judges are dispatched before new attempts take the Mac admission gate, so a
    JUDGING card's judge starts at the first gate opening, not after the backlog drains."""
    m = world.start()
    cards1, plan1 = chores_goal("J1")
    world.behave(plan1)
    world.apply(m)
    g1 = world.goal(m)
    c1 = world.add_cards(m, g1, cards1)
    j1 = c1[0]
    m._dispatch_judges = lambda: None  # hold judges until the backlog exists
    world.drive(m, lambda: world.state(m, j1) is CardState.JUDGING, timeout=120)
    world.settle(m)
    slugs = [f"K{i}" for i in range(8)]
    cards2, plan2 = chores_goal(*slugs, where="tests/e2e2", first=len(c1) + 1)
    world.behave({**plan1, **plan2})
    g2 = world.goal(m, "다른 목표")
    c2 = world.add_cards(m, g2, cards2)
    m.tick()
    assert len(store.list_cards(m.conn, states=[CardState.READY])) >= 4

    def backlog_attempts() -> int:
        return sum(len(store.list_attempts_for_card(m.conn, cid)) for cid in c2)

    # Counted in backlog attempts, not ticks: the gate opens 30 s (manager clock) after
    # the newest worker's init, and on a busy machine that init comes later in real time.
    held = backlog_attempts()
    del m._dispatch_judges
    before_judge = None
    end = time.monotonic() + 60
    while time.monotonic() < end:
        before = backlog_attempts()
        m.tick()
        if m.judge_state.running or world.judge.calls or world.state(m, j1) is not CardState.JUDGING:
            before_judge = before
            break
        world.clock.advance(31.0)
        time.sleep(0.3)
    # The judge took the first gate opening: no backlog attempt started ahead of it.
    assert before_judge == held, (held, before_judge, m.waiting_reason.get(j1))


# --------------------------------------------------------------------------- S10 (merge side)


def test_the_merge_carries_the_test_cards_own_files_to_main_s10(world: World) -> None:
    """S10, merge side: the merge candidate and its recheck use the same pin as the start
    tree, so the test card's own helper files reach main with the build card."""
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    helper = "tests/acceptance/helpers/cases.json"
    world.behave(
        {
            "C00001": [
                {
                    "do": "done",
                    "files": {
                        "tests/acceptance/a/test_mul.py": MUL_TEST_DATA,
                        helper: "[[2, 3, 6], [4, 4, 16]]\n",
                    },
                }
            ],
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}],
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": E2E_BODY}}],
        }
    )
    _t1, b1, _e = world.add_cards(m, gid, helper_cards())
    world.drive(m, lambda: world.state(m, b1) in (CardState.MERGED, CardState.HELD), timeout=300)
    assert world.state(m, b1) is CardState.MERGED, world.describe(m)
    canonical = m.canonical("R1")
    main = canonical.rev_parse("refs/heads/main")
    files = canonical.ls_tree(main)
    assert helper in files and "tests/acceptance/a/test_mul.py" in files


# --------------------------------------------------------------------------- S21 (judge path)


def _unavailable_judge_run() -> judge.JudgeResult:
    cls = Classification(outcome=Outcome.MODEL_UNAVAILABLE, reason="no model", counts_as_failure=False)
    return judge.JudgeResult(
        verdict=None,
        outcome=Outcome.MODEL_UNAVAILABLE,
        reason="no model",
        reason_ko="모델 없음",
        counts_as_failure=False,
        diversity=Diversity.CROSS_VENDOR,
        satisfies_decision3=False,
        served_model=None,
        usage=None,
        cost_usd=None,
        problems=(),
        started=True,
        classification=cls,
        diff_cut=False,
    )


def test_a_judge_run_older_than_the_offering_row_does_not_disable_it_s21(world: World) -> None:
    """S21, judge path: the judge's own start time reaches the stale-disable check."""
    m = world.start()
    world.apply(m)
    st = store.list_offerings(m.conn)[0]
    world.clock.advance(5.0)
    now = m.now()
    m._record_judge_run(st.offering, _unavailable_judge_run(), started_at=now - 60.0)
    assert not store.get_offering(m.conn, st.offering.id).disabled
    m._record_judge_run(st.offering, _unavailable_judge_run(), started_at=now)
    assert store.get_offering(m.conn, st.offering.id).disabled


def test_the_judge_job_passes_its_start_time_to_the_router_s21(world: World) -> None:
    seen: list[Any] = []
    m = world.start()
    real = m._record_judge_run

    def spy(offering: Any, jr: Any, **kw: Any) -> None:
        seen.append(kw.get("started_at"))
        real(offering, jr, **kw)

    m._record_judge_run = spy
    cards, plan = chores_goal("J1")
    world.behave(plan)
    world.apply(m)
    gid = world.goal(m)
    cid = world.add_cards(m, gid, cards)[0]
    t0 = m.now()
    world.drive(m, lambda: bool(seen), timeout=120)
    assert seen[0] is not None and t0 <= seen[0] <= m.now(), (seen, world.state(m, cid))


# --------------------------------------------------------------------------- S15


def _unreachable_cards() -> list[dict[str, Any]]:
    cards = helper_cards()
    # The build's criterion names a test file it may not add (nonexec test_added).
    cards[1]["done_criteria"] = [crit("pytest", "tests/test_mul_extra.py", "-q", tests_min=1)]
    return cards


def _behave_unreachable(world: World) -> None:
    world.behave(
        {
            "C00001": [
                {
                    "do": "done",
                    "files": {
                        "tests/acceptance/a/test_mul.py": MUL_TEST_DATA,
                        "tests/acceptance/helpers/cases.json": "[[2, 3, 6], [4, 4, 16]]\n",
                    },
                }
            ],
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}],
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": E2E_BODY}}],
        }
    )


def _held_events(world: World, m: Any, cid: str) -> list[dict[str, Any]]:
    return [e for e in world.events(m, "held") if e["subjects"].get("card") == cid]


def test_a_build_with_an_unreachable_criterion_is_held_before_a_paid_run_s15(world: World) -> None:
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    _behave_unreachable(world)
    _t1, b1, _e = world.add_cards(m, gid, _unreachable_cards())
    world.drive(m, lambda: world.state(m, b1) is CardState.HELD, timeout=240)
    assert world.attempts(m, b1) == []
    held = _held_events(world, m, b1)
    reason = held[-1]["payload"]["reason"]
    assert reason.startswith(pipeline.CRITERION_TEST_PATH_KO) and "tests/test_mul_extra.py" in reason
    assert held[-1]["level"] == "high"


def test_the_check_backstop_holds_at_once_without_the_infra_counter_s15(world: World) -> None:
    m = world.start()
    m._unreachable_criteria = lambda *a, **kw: []  # only the check after the run sees it
    world.apply(m)
    gid = world.goal(m)
    _behave_unreachable(world)
    _t1, b1, _e = world.add_cards(m, gid, _unreachable_cards())
    world.drive(m, lambda: world.state(m, b1) is CardState.HELD, timeout=240)
    assert len(world.attempts(m, b1)) == 1
    fails = [e for e in world.events(m, "check_failed") if e["subjects"].get("card") == b1]
    assert len(fails) == 1  # no re-checks
    reason = _held_events(world, m, b1)[-1]["payload"]["reason"]
    assert reason.startswith(pipeline.CRITERION_TEST_PATH_KO) and INFRA_HOLD_PREFIX not in reason
