"""Review round 4, cluster placement (manager level): §14 "어느 시점에도 main에 실패하는
수락 테스트가 단독으로 올라가지 않는다" without striking honest builds.

U0: a red test under B1's own path that B1's criteria never run no longer rides to main
with B1; B1 is held after its one attempt, naming the file (the backstop; DN-18's build
preview finds it at T1's red check first and sends it back to the test worker). U1: the same for a red shared
doctest. U6: case data named like a JS spec reaches the build. U7: a test card renaming a
passing base test fails its own red check; no build runs.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from orch.manager.repos import kv_handoff
from orch.model import CardState, CheckOutcome, CheckPurpose
from orch.store import repo as store
from test_manager_fakes import CALC_WITH_MUL, World, crit, e2e, sh_git
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)

MUL = "def test_mul():\n    from calc import mul\n\n    assert mul(2, 3) == 6\n"
SUB = "def test_sub():\n    from subm import sub\n\n    assert sub(5, 3) == 2\n"
CROSS = (
    "def test_cross():\n    from calc import mul\n    from subm import sub\n\n"
    "    assert sub(mul(2, 3), 1) == 5\n"
)
DOC = "Round trip\n\n>>> from calc import mul\n>>> from subm import sub\n>>> sub(mul(2, 3), 1)\n5\n"
E2E = "def test_flow():\n    from calc import mul\n\n    assert mul(2, 2) == 4\n"
PINNED_RED = "고정된 수락 테스트가 전체 테스트에서 통과하지 못합니다"


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def _cards(t1: dict[str, Any], b1_arg: str) -> list[dict[str, Any]]:
    return [
        {"slug": "T1", "kind": "test", "title": "수락 테스트", "instructions": "mul/sub 테스트", **t1},
        {
            "slug": "B1",
            "kind": "build",
            "title": "mul",
            "instructions": "calc.py에 mul",
            "owns_paths": ["calc.py"],
            "acceptance": {"card": "T1", "paths": ["tests/acceptance/a/**"], "test_ids": ["test_mul"]},
            "done_criteria": [crit("pytest", b1_arg, "-q", tests_min=1)],
        },
        {
            "slug": "B2",
            "kind": "build",
            "title": "sub",
            "instructions": "subm.py에 sub",
            "owns_paths": ["subm.py"],
            "acceptance": {"card": "T1", "paths": ["tests/acceptance/b/**"], "test_ids": ["test_sub"]},
            "done_criteria": [crit("pytest", "tests/acceptance/b", "-q", tests_min=1)],
        },
        e2e(E2E),
    ]


def _run(
    world: World, cards: list[dict[str, Any]], t1_files: dict[str, str], *, preview: bool = True
) -> tuple[Any, list[str]]:
    m = world.start()
    if not preview:
        m._preview_builds = lambda *a, **kw: []  # DN-18 off: the checks after the build decide
    world.apply(m)
    gid = world.goal(m)
    world.behave(
        {
            "C00001": [{"do": "done", "files": t1_files}] * 3,
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}] * 3,
            "C00003": [{"do": "blocked"}] * 3,  # B2 never lands: subm.py stays missing
            "C00004": [{"do": "done", "files": {"tests/e2e/test_flow.py": E2E}}],
        }
    )
    ids = world.add_cards(m, gid, cards)
    world.drive(m, lambda: world.state(m, ids[1]) in (CardState.MERGED, CardState.HELD), timeout=300)
    return m, ids


def test_a_red_unlisted_test_under_b1s_path_holds_b1_and_stays_off_main(world: World) -> None:
    t1 = {
        "owns_paths": ["tests/acceptance/a/**", "tests/acceptance/b/**"],
        "done_criteria": [crit("pytest", "tests/acceptance", "-q", tests_min=2)],
    }
    files = {
        "tests/acceptance/a/test_mul.py": MUL,
        "tests/acceptance/a/test_cross.py": CROSS,
        "tests/acceptance/b/test_sub.py": SUB,
    }
    m, (_t1, b1, *_rest) = _run(world, _cards(t1, "tests/acceptance/a/test_mul.py"), files, preview=False)
    assert world.state(m, b1) is CardState.HELD, world.describe(m)
    assert len(world.attempts(m, b1)) == 1  # no strikes: one paid run
    reason = world.card(m, b1).hold_reason
    assert PINNED_RED in reason and "test_cross.py" in reason
    assert "tests/acceptance/a/test_cross.py" not in world.main_files(m)


def test_the_build_preview_sends_a_red_unlisted_test_under_b1s_path_back_to_the_test_worker(
    world: World,
) -> None:
    """DN-18: the same U0 file is found at T1's red check by B1's preview: T1's own red
    check fails (a strike, the placement text in its handoff), B1 never runs."""
    t1 = {
        "owns_paths": ["tests/acceptance/a/**", "tests/acceptance/b/**"],
        "done_criteria": [crit("pytest", "tests/acceptance", "-q", tests_min=2)],
    }
    files = {
        "tests/acceptance/a/test_mul.py": MUL,
        "tests/acceptance/a/test_cross.py": CROSS,
        "tests/acceptance/b/test_sub.py": SUB,
    }
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    world.behave(
        {
            "C00001": [{"do": "done", "files": files}] * 3,
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}] * 3,
            "C00003": [{"do": "blocked"}] * 3,
            "C00004": [{"do": "done", "files": {"tests/e2e/test_flow.py": E2E}}],
        }
    )
    t1_id, b1, *_rest = world.add_cards(m, gid, _cards(t1, "tests/acceptance/a/test_mul.py"))
    world.drive(m, lambda: world.state(m, t1_id) in (CardState.PINNED, CardState.HELD), timeout=300)
    assert world.state(m, t1_id) is CardState.HELD, world.describe(m)
    assert world.attempts(m, b1) == []
    assert world.state(m, b1) is CardState.WAITING
    handoff = json.dumps(store.kv_get(m.conn, kv_handoff(t1_id)), ensure_ascii=False)
    assert "tests/acceptance/a/test_cross.py" in handoff and b1 in handoff
    rec = store.latest_check_result(m.conn, "R1", CheckPurpose.BUILD_PREVIEW, card_id=b1)
    assert rec is not None and rec.outcome is CheckOutcome.FAIL
    assert rec.report["placement"] and not rec.report["card_problems"]
    assert "tests/acceptance/a/test_cross.py" not in world.main_files(m)


def test_a_red_shared_doctest_t1_never_ran_holds_b1(world: World) -> None:
    t1 = {
        "owns_paths": ["tests/acceptance/a/**", "tests/acceptance/b/**", "tests/acceptance/helpers/**"],
        "acceptance": {"paths": ["tests/acceptance/helpers/**"]},
        "done_criteria": [crit("pytest", "tests/acceptance/a", "tests/acceptance/b", "-q", tests_min=2)],
    }
    files = {
        "tests/acceptance/a/test_mul.py": MUL,
        "tests/acceptance/b/test_sub.py": SUB,
        "tests/acceptance/helpers/testroundtrip.txt": DOC,
    }
    m, (_t1, b1, *_rest) = _run(world, _cards(t1, "tests/acceptance/a"), files)
    assert world.state(m, b1) is CardState.HELD, world.describe(m)
    assert len(world.attempts(m, b1)) == 1
    assert "testroundtrip.txt" in world.card(m, b1).hold_reason
    assert "tests/acceptance/helpers/testroundtrip.txt" not in world.main_files(m)


def test_spec_named_case_data_reaches_the_build(world: World) -> None:
    t1 = {
        "owns_paths": ["tests/acceptance/a/**", "tests/acceptance/b/**", "tests/acceptance/helpers/**"],
        "acceptance": {"paths": ["tests/acceptance/helpers/**"]},
        "done_criteria": [crit("pytest", "tests/acceptance", "-q", tests_min=2)],
    }
    mul = (
        "import json\nfrom pathlib import Path\n\n"
        "CASES = Path(__file__).resolve().parent.parent / 'helpers' / 'cases.spec.json'\n\n\n"
        "def test_mul():\n    from calc import mul\n\n"
        "    for a, b, want in json.loads(CASES.read_text()):\n        assert mul(a, b) == want\n"
    )
    files = {
        "tests/acceptance/a/test_mul.py": mul,
        "tests/acceptance/b/test_sub.py": SUB,
        "tests/acceptance/helpers/cases.spec.json": "[[2, 3, 6], [4, 4, 16]]\n",
    }
    m, (_t1, b1, *_rest) = _run(world, _cards(t1, "tests/acceptance/a"), files)
    assert world.state(m, b1) is CardState.MERGED, world.describe(m)
    assert len(world.attempts(m, b1)) == 1
    assert "tests/acceptance/helpers/cases.spec.json" in world.main_files(m)


OLD = "def test_add_old_name():\n    from calc import add\n\n    assert add(1, 1) == 2\n"


def test_a_test_card_renaming_a_passing_base_test_fails_its_red_check(world: World) -> None:
    p = world.source / "tests/acceptance/a/test_calc_acc.py"
    p.parent.mkdir(parents=True)
    p.write_text(OLD, encoding="utf-8")
    sh_git(world.source, "add", "-A")
    sh_git(world.source, "commit", "-qm", "old acceptance test")
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    renamed = OLD.replace("test_add_old_name", "test_add_two") + "\n\n" + MUL
    world.behave(
        {
            "C00001": [{"do": "done", "files": {"tests/acceptance/a/test_calc_acc.py": renamed}}] * 3,
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}] * 3,
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": E2E}}],
        }
    )
    cards = [
        {
            "slug": "T1",
            "kind": "test",
            "title": "t",
            "instructions": "mul test",
            "owns_paths": ["tests/acceptance/a/**"],
            "done_criteria": [crit("pytest", "tests/acceptance/a", "-q", tests_min=1)],
        },
        _cards({}, "tests/acceptance/a")[1],
        e2e(E2E),
    ]
    t1, b1, _e = world.add_cards(m, gid, cards)
    world.drive(m, lambda: bool(world.events(m, "check_failed")), timeout=240)
    (ev, *_) = world.events(m, "check_failed")
    assert ev["payload"]["stage"] == "red_check" and ev["subjects"].get("card") == t1
    assert world.state(m, t1) is not CardState.PINNED
    assert world.attempts(m, b1) == []
