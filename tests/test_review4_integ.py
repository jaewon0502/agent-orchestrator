"""Review round 4, integration of cross-cluster requests.

REQ-placement-1/2 (U0/U1/U7): a card problem the checks report (``CheckReport.card_problem``,
e.g. ``pipeline.PINNED_TEST_RED_KO``) holds the card at once with its own text, both at the
attempt check and at the merge recheck: no repeated R2 runs, no "인프라 반복 실패" prefix,
no strike. REQ-shadow-static-3 (U2): the worker prompt names the new stdlib-module rule.
"""

from __future__ import annotations

from collections import Counter
from pathlib import Path
from typing import Any

import pytest

from orch import pipeline
from orch.handoff import render_worker_prompt
from orch.manager.core import Manager
from orch.model import CardKind, CardState
from orch.store import repo as store
from test_handoff import GOAL, card
from test_manager_fakes import CALC_WITH_MUL, RED_TEST, World, e2e, mul_cards
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)

MUL_E2E = "def test_flow():\n    from calc import mul\n\n    assert mul(2, 3) == 6\n"
PROBLEM = f"{pipeline.PINNED_TEST_RED_KO}: tests/acceptance/test_cross.py::test_cross"


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def _card_problem_at(monkeypatch: pytest.MonkeyPatch, phase: str) -> Counter[str]:
    """Wrap run_checks: the build card's ``phase`` check reports the pinned-red card problem."""
    real = pipeline.run_checks
    calls: Counter[str] = Counter()

    def fake(canonical: Any, *, card: Any, **kw: Any) -> pipeline.CheckReport:
        if card.spec.kind is CardKind.BUILD and kw.get("phase") == phase:
            calls[phase] += 1
            return pipeline.CheckReport(
                ok=False, stage=pipeline.Stage.FULL_TEST, kind=CardKind.BUILD, infra_error=PROBLEM
            )
        return real(canonical, card=card, **kw)

    monkeypatch.setattr(pipeline, "run_checks", fake)
    if phase == "merge":  # DN-13 would reuse the attempt's PASS (main did not move)
        monkeypatch.setattr(Manager, "reusable_check", lambda self, card, job, cand: None)
    return calls


def _drive(world: World) -> tuple[Any, str]:
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    good = {"do": "done", "files": {"calc.py": CALC_WITH_MUL}}
    world.behave(
        {
            "C00001": [{"do": "done", "files": {"tests/acceptance/test_mul.py": RED_TEST}}],
            "C00002": [good] * 4,
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": MUL_E2E}}],
        }
    )
    _t1, b1, _e = world.add_cards(m, gid, [*mul_cards(), e2e(MUL_E2E)])
    world.drive(m, lambda: world.state(m, b1) in (CardState.MERGED, CardState.HELD), timeout=300)
    return m, b1


@pytest.mark.parametrize("phase", ["attempt", "merge"])
def test_a_card_problem_holds_the_card_at_once_with_its_own_text(
    world: World, monkeypatch: pytest.MonkeyPatch, phase: str
) -> None:
    calls = _card_problem_at(monkeypatch, phase)
    m, b1 = _drive(world)
    c = world.card(m, b1)
    assert c.state is CardState.HELD, world.describe(m)
    # Its own text, not "인프라 반복 실패: 검사 장소 문제: 카드 문제: ..." after retries.
    assert (c.hold_reason or "").startswith(pipeline.PINNED_TEST_RED_KO), c.hold_reason
    assert "test_cross.py" in c.hold_reason
    assert calls[phase] == 1  # checked once: a card problem is not retried
    assert len(world.attempts(m, b1)) == 1  # one paid run
    assert store.get_lineage(m.conn, c.lineage_id).strikes == 0
    assert "tests/acceptance/test_mul.py" not in world.main_files(m)


def test_the_worker_prompt_names_the_stdlib_module_rule() -> None:
    p = render_worker_prompt(GOAL, card(), marker="m" * 16)
    assert "표준 라이브러리와 이름이 같은 모듈(statistics.py, asyncio/ 등)을 새로 만들지 않는다" in p
