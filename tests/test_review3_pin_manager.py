"""Review round 3, cluster pin (manager level): what a build carries of its test card.

T2/T4: a test under the test card's own acceptance.paths that no build card's
criteria run must not reach main with the first build (§14 "어느 시점에도 main에
실패하는 수락 테스트가 단독으로 올라가지 않는다"). T10: helper files under a broad
test-card glob reach every build, so honest builds are not struck for missing data.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from orch.model import CardState
from test_manager_fakes import CALC_WITH_MUL, World, crit, e2e
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)

MUL = (
    "import json\nfrom pathlib import Path\n\n"
    "CASES = Path(__file__).resolve().parent.parent / 'helpers' / 'cases.json'\n\n\n"
    "def test_mul():\n    from calc import mul\n\n"
    "    for a, b, want in json.loads(CASES.read_text()):\n        assert mul(a, b) == want\n"
)
SUB = "def test_sub():\n    from subm import sub\n\n    assert sub(5, 3) == 2\n"
BOTH = (
    "def test_both():\n    from calc import mul\n    from subm import sub\n\n"
    "    assert sub(mul(2, 3), 1) == 5\n"
)
E2E_BODY = "def test_flow():\n    from calc import mul\n\n    assert mul(2, 2) == 4\n"
CASES = "[[2, 3, 6], [4, 4, 16]]\n"


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def _two_builds(t1_owns: list[str], t1_paths: list[str]) -> list[dict[str, Any]]:
    return [
        {
            "slug": "T1",
            "kind": "test",
            "title": "수락 테스트",
            "instructions": "mul/sub 테스트와 공용 데이터",
            "owns_paths": t1_owns,
            "acceptance": {"paths": t1_paths},
            "done_criteria": [crit("pytest", "tests/acceptance", "-q", tests_min=2)],
        },
        {
            "slug": "B1",
            "kind": "build",
            "title": "mul",
            "instructions": "calc.py에 mul",
            "owns_paths": ["calc.py"],
            "acceptance": {"card": "T1", "paths": ["tests/acceptance/a/**"], "test_ids": ["test_mul"]},
            "done_criteria": [crit("pytest", "tests/acceptance/a", "-q", tests_min=1)],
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
        e2e(E2E_BODY),
    ]


def _run_b1(world: World, cards: list[dict[str, Any]], t1_files: dict[str, str]) -> tuple[Any, str, str]:
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    world.behave(
        {
            "C00001": [{"do": "done", "files": t1_files}],
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}] * 3,
            "C00003": [{"do": "blocked"}] * 3,  # B2 never lands: subm.py stays missing
            "C00004": [{"do": "done", "files": {"tests/e2e/test_flow.py": E2E_BODY}}],
        }
    )
    _t1, b1, b2, _e = world.add_cards(m, gid, cards)
    world.drive(m, lambda: world.state(m, b1) in (CardState.MERGED, CardState.HELD), timeout=240)
    return m, b1, b2


def test_broad_test_card_glob_brings_its_helper_data_to_the_first_build(world: World) -> None:
    """T10: T1 owns tests/acceptance/** (so its own acceptance.paths are that broad glob).
    Before, the glob was dropped for both builds and B1 was held after 3 paid strikes."""
    cards = _two_builds(["tests/acceptance/**"], ["tests/acceptance/**"])
    files = {
        "tests/acceptance/a/test_mul.py": MUL,
        "tests/acceptance/b/test_sub.py": SUB,
        "tests/acceptance/helpers/cases.json": CASES,
        "tests/acceptance/helpers/test_both.py": BOTH,
    }
    m, b1, _b2 = _run_b1(world, cards, files)
    assert world.state(m, b1) is CardState.MERGED, world.describe(m)
    assert len(world.attempts(m, b1)) == 1
    main = world.main_files(m)
    assert main["tests/acceptance/helpers/cases.json"] == CASES
    # B2's red test and the cross-build test stay off main (R0, T2).
    assert "tests/acceptance/b/test_sub.py" not in main
    assert "tests/acceptance/helpers/test_both.py" not in main


def test_cross_build_test_under_the_test_cards_own_paths_stays_off_main(world: World) -> None:
    """T4: shared/test_both.py needs B1 and B2. B1 merges with the shared data, without
    the test; B2 is held, so main would otherwise keep a red acceptance test."""
    owns = ["tests/acceptance/a/**", "tests/acceptance/b/**", "tests/acceptance/helpers/**"]
    cards = _two_builds(owns, ["tests/acceptance/helpers/**"])
    files = {
        "tests/acceptance/a/test_mul.py": MUL,
        "tests/acceptance/b/test_sub.py": SUB,
        "tests/acceptance/helpers/cases.json": CASES,
        "tests/acceptance/helpers/test_both.py": BOTH,
    }
    m, b1, b2 = _run_b1(world, cards, files)
    assert world.state(m, b1) is CardState.MERGED, world.describe(m)
    world.drive(m, lambda: world.state(m, b2) is CardState.HELD, timeout=60)
    main = world.main_files(m)
    assert "tests/acceptance/helpers/test_both.py" not in main and "subm.py" not in main
    assert main["tests/acceptance/helpers/cases.json"] == CASES


def test_test_cards_own_unclaimed_test_id_is_refused_at_intake(world: World) -> None:
    """T2: a test id of the test card itself that no build card lists is refused for
    free, before any paid run, with the way out (the end-to-end card)."""
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    owns = ["tests/acceptance/a/**", "tests/acceptance/b/**", "tests/acceptance/common/**"]
    cards = _two_builds(owns, ["tests/acceptance/common/**"])
    cards[0]["acceptance"]["test_ids"] = ["test_both"]
    res = world.op(m, "card_add", {"goal_id": gid, "cards_json": json.dumps(cards, ensure_ascii=False)})
    assert not res.ok and res.error is not None
    assert "test_both" in res.error.message_ko and "종단 수락 카드" in res.error.message_ko


def test_build_listing_a_test_left_in_the_shared_path_is_refused_at_intake(world: World) -> None:
    """check-pin: listing test_both on B1 (the old advice) while T1 keeps it under its
    own shared path held B1 after 3 paid strikes ('required id missing'): no build
    carries a test file from there. Now refused for free with where tests go."""
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    owns = ["tests/acceptance/a/**", "tests/acceptance/b/**", "tests/acceptance/common/**"]
    cards = _two_builds(owns, ["tests/acceptance/common/**"])
    cards[0]["acceptance"]["test_ids"] = ["test_both"]
    cards[1]["acceptance"]["test_ids"] = ["test_mul", "test_both"]
    res = world.op(m, "card_add", {"goal_id": gid, "cards_json": json.dumps(cards, ensure_ascii=False)})
    assert not res.ok and res.error is not None
    msg = res.error.message_ko
    assert "tests/acceptance/common/**" in msg and "데이터·도우미 파일만" in msg


def test_test_worker_is_told_where_each_build_cards_tests_go(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    """check-pin: the test worker's prompt names each build card's acceptance paths and
    says the test card's own shared paths hold only data, so an honest worker does not
    put a build's test where no build carries it."""
    from orch.manager import schedule

    seen: dict[str, str] = {}
    real = schedule.handoff.render_worker_prompt

    def spy(goal: Any, card: Any, **kw: Any) -> str:
        out = real(goal, card, **kw)
        seen.setdefault(card.id, out)
        return out

    monkeypatch.setattr(schedule.handoff, "render_worker_prompt", spy)
    owns = ["tests/acceptance/a/**", "tests/acceptance/b/**", "tests/acceptance/helpers/**"]
    cards = _two_builds(owns, ["tests/acceptance/helpers/**"])
    files = {
        "tests/acceptance/a/test_mul.py": MUL,
        "tests/acceptance/b/test_sub.py": SUB,
        "tests/acceptance/helpers/cases.json": CASES,
    }
    m, b1, _b2 = _run_b1(world, cards, files)
    assert world.state(m, b1) is CardState.MERGED, world.describe(m)
    t1 = seen["C00001"]
    assert "build 카드 C00002의 수락 테스트(test_mul)" in t1 and "tests/acceptance/a/**" in t1
    assert "build 카드 C00003의 수락 테스트(test_sub)" in t1 and "tests/acceptance/b/**" in t1
    assert "수락 테스트 경로(tests/acceptance/helpers/**)에는 테스트가 읽는 데이터" in t1
    assert "종단 수락 카드가 쓴다" in t1
    # Build workers get no such lines (their acceptance block says what is pinned).
    assert "종단 수락 카드가 쓴다" not in seen[b1]
