"""Review round 3, integration fixes (manager level)."""

from __future__ import annotations

from pathlib import Path

import pytest

from orch import gitops, pipeline
from orch.model import CardState, GoalState
from orch.store import repo as store
from test_manager_fakes import CALC_WITH_MUL, FAIL_OUT, PASS_OUT, RED_TEST, World, crit, e2e, mul_cards
from test_proc import spawned  # noqa: F401

MUL_E2E = "def test_flow():\n    from calc import mul\n\n    assert mul(2, 3) == 6\n"


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


@pytest.mark.parametrize("preview", [True, False], ids=["preview", "backstop"])
@pytest.mark.parametrize("tmin", [2, 3])
def test_tests_min_above_the_pinned_count_holds_the_build_card_without_a_strike(
    world: World, tmin: int, preview: bool
) -> None:
    """T14: the pin holds 2 tests; tests_min 3 can never pass (a build cannot add tests).
    DN-18: the build preview at the test card's red check holds it as the test card is
    pinned, before any paid run. Without the preview (the backstop): one paid run, then
    held with the card-problem text. No strike either way. tests_min 2 merges."""
    m = world.start()
    if not preview:
        m._preview_builds = lambda *a, **kw: []  # type: ignore[method-assign]
    world.apply(m)
    gid = world.goal(m)
    cards = mul_cards()
    cards[1]["done_criteria"] = [crit("pytest", "tests/acceptance", "-q", tests_min=tmin)]
    good = {"do": "done", "files": {"calc.py": CALC_WITH_MUL}}
    world.behave(
        {
            "C00001": [{"do": "done", "files": {"tests/acceptance/test_mul.py": RED_TEST}}],
            "C00002": [good, good, good, good],
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": MUL_E2E}}],
        }
    )
    _t1, b1, _e = world.add_cards(m, gid, [*cards, e2e(MUL_E2E)])
    world.drive(m, lambda: world.state(m, b1) in (CardState.MERGED, CardState.HELD), timeout=300)
    card = world.card(m, b1)
    lin = store.get_lineage(m.conn, card.lineage_id)
    if tmin == 2:
        assert card.state is CardState.MERGED
        return
    assert card.state is CardState.HELD
    assert (card.hold_reason or "").startswith(pipeline.CRITERION_TESTS_MIN_KO)
    assert "2/3" in (card.hold_reason or "")
    assert lin.strikes == 0
    assert len(world.attempts(m, b1)) == (0 if preview else 1)


# The judge's finding: the sign fix sits inside the loop, so a negative b gives a wrong product.
MUL_LOOSE = (
    "def add(a, b):\n    return a + b\n\n\n"
    "def mul(a, b):\n    out = 0\n    for _ in range(abs(b)):\n        out += a\n"
    "        if b < 0:\n            out = -out\n    return out\n"
)
# The honest fix only dedents the sign fix out of the loop: whitespace is the whole diff.
MUL_FIXED = MUL_LOOSE.replace(
    "        if b < 0:\n            out = -out\n", "    if b < 0:\n        out = -out\n"
)


def test_indentation_fix_of_a_failed_build_change_merges(world: World) -> None:
    """REQ-judgemerge-1 (T3, build side): the merge queue blocks a candidate whose patch-id
    matches a lineage FAIL. A whitespace-blind patch-id made a re-indented fix of a FAILed
    Python change the same change, so it was refused at every merge."""
    assert MUL_FIXED != MUL_LOOSE
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    world.behave(
        {
            "C00001": [{"do": "done", "files": {"tests/acceptance/test_mul.py": RED_TEST}}],
            "C00002": [
                {"do": "done", "files": {"calc.py": MUL_LOOSE}},
                *[{"do": "done", "files": {"calc.py": MUL_FIXED}}] * 3,
            ],
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": MUL_E2E}}],
        }
    )
    world.judge.verdicts["mul 구현"] = [FAIL_OUT, PASS_OUT]
    _t1, b1, _e = world.add_cards(m, gid, [*mul_cards(), e2e(MUL_E2E)])
    world.drive(
        m,
        lambda: store.get_goal(m.conn, gid).state is GoalState.DONE or world.state(m, b1) is CardState.HELD,
        timeout=300,
    )
    rows = m.conn.execute(
        "SELECT verdict, patch_id FROM verdicts WHERE card_id = ? ORDER BY rowid", (b1,)
    ).fetchall()
    assert [r["verdict"] for r in rows][:2] == ["FAIL", "PASS"], [tuple(r) for r in rows]
    assert rows[0]["patch_id"] != rows[1]["patch_id"]
    assert world.state(m, b1) is CardState.MERGED, world.describe(m)
    assert world.main_files(m)["calc.py"] == MUL_FIXED


def test_patch_id_keeps_whitespace_but_not_order_or_offsets(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """REQ-judgemerge-1: --verbatim on git 2.40+; --stable (whitespace-blind) before."""
    (tmp_path / "gitconfig").write_text("")
    git = gitops.Git(tmp_path / "gitconfig")
    one = (
        "diff --git a/a.py b/a.py\n--- a/a.py\n+++ b/a.py\n@@ -1,2 +1,3 @@\n x = 1\n+y = 2\n z = 3\n"
        "diff --git a/b.py b/b.py\n--- a/b.py\n+++ b/b.py\n@@ -10,2 +10,3 @@\n p = 1\n+q = 2\n r = 3\n"
    )
    moved = (
        "diff --git a/b.py b/b.py\n--- a/b.py\n+++ b/b.py\n@@ -40,2 +40,3 @@\n p = 1\n+q = 2\n r = 3\n"
        "diff --git a/a.py b/a.py\n--- a/a.py\n+++ b/a.py\n@@ -5,2 +5,3 @@\n x = 1\n+y = 2\n z = 3\n"
    )
    indented = one.replace("+y = 2", "+    y = 2")
    if git.version >= gitops.PATCH_ID_VERBATIM_VERSION:
        assert git.patch_id(one) == git.patch_id(moved) != git.patch_id(indented)
    monkeypatch.setattr(gitops, "PATCH_ID_VERBATIM_VERSION", (999, 0, 0))
    assert git.patch_id(one) == git.patch_id(moved) == git.patch_id(indented)


# ---------------------------------------------------------------------------
# REQ-pin-6/7 (T2/T4 follow-on): the test card's red check places each test

MUL_T = "def test_mul():\n    from calc import mul\n\n    assert mul(2, 3) == 6\n"
BOTH_T = "def test_both():\n    from calc import mul\n\n    assert mul(3, 3) == 9\n"
SUB_T = "def test_extra():\n    from subm import sub\n\n    assert sub(5, 3) == 2\n"


def _shared_cards(b1_ids: list[str]) -> list[dict[str, object]]:
    return [
        {
            "slug": "T1",
            "kind": "test",
            "title": "mul 수락 테스트",
            "instructions": "x",
            "owns_paths": ["tests/acceptance/a/**", "tests/acceptance/common/**"],
            "acceptance": {"paths": ["tests/acceptance/common/**"]},
            "done_criteria": [crit("pytest", "tests/acceptance", "-q", tests_min=1)],
        },
        {
            "slug": "B1",
            "kind": "build",
            "title": "mul 구현",
            "instructions": "x",
            "owns_paths": ["calc.py"],
            "acceptance": {"card": "T1", "paths": ["tests/acceptance/a/**"], "test_ids": b1_ids},
            "done_criteria": [crit("pytest", "tests/acceptance/a", "-q", tests_min=len(b1_ids))],
        },
        e2e(MUL_E2E),
    ]


def test_build_test_in_the_shared_area_fails_the_test_cards_red_check(world: World) -> None:
    """B1 requires test_both, which the test worker put under T1's own (shared) path.
    B1 carries only the tests under its own path, so it missed the id on every attempt
    and was held after 3 paid strikes. Now T1's red check names the misplaced test."""
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    misplaced = {"tests/acceptance/a/test_mul.py": MUL_T, "tests/acceptance/common/test_both.py": BOTH_T}
    placed = {"tests/acceptance/a/test_mul.py": MUL_T, "tests/acceptance/a/test_both.py": BOTH_T}
    world.behave(
        {
            "C00001": [{"do": "done", "files": misplaced}, {"do": "done", "files": placed}],
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}] * 3,
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": MUL_E2E}}],
        }
    )
    t1, b1, _e = world.add_cards(m, gid, _shared_cards(["test_mul", "test_both"]))
    world.drive(m, lambda: world.state(m, b1) in (CardState.MERGED, CardState.HELD), timeout=300)
    assert world.state(m, b1) is CardState.MERGED, world.describe(m)
    assert store.get_lineage(m.conn, world.card(m, t1).lineage_id).strikes == 0  # reset at the pin
    assert len(world.attempts(m, t1)) == 2
    assert len(world.attempts(m, b1)) == 1
    files = world.main_files(m)
    assert "tests/acceptance/a/test_both.py" in files and "tests/acceptance/common/test_both.py" not in files


@pytest.fixture
def check_world(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    import test_manager_fakes

    ini = "[pytest]\npythonpath = .\npython_files = test_*.py check_*.py\n"
    monkeypatch.setitem(test_manager_fakes.BASE_FILES, "pytest.ini", ini)
    w = World(tmp_path)
    yield w
    w.close()


def test_red_test_with_a_custom_test_name_in_the_shared_area_does_not_reach_main(check_world: World) -> None:
    """T2/T4 (custom python_files): check_extra.py is a test by the repo's config, not by
    name, so B1 carried it and the first merge put a red test on main (§14)."""
    world = check_world
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    first = {"tests/acceptance/a/test_mul.py": MUL_T, "tests/acceptance/common/check_extra.py": SUB_T}
    second = {"tests/acceptance/a/test_mul.py": MUL_T, "tests/acceptance/common/cases.json": "[]\n"}
    world.behave(
        {
            "C00001": [{"do": "done", "files": first}, {"do": "done", "files": second}],
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}] * 3,
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": MUL_E2E}}],
        }
    )
    t1, b1, _e = world.add_cards(m, gid, _shared_cards(["test_mul"]))
    world.drive(m, lambda: world.state(m, b1) in (CardState.MERGED, CardState.HELD), timeout=300)
    assert world.state(m, b1) is CardState.MERGED, world.describe(m)
    files = world.main_files(m)
    assert "tests/acceptance/common/check_extra.py" not in files
    assert "tests/acceptance/common/cases.json" in files  # shared data still rides along
    assert len(world.attempts(m, t1)) == 2
