"""Review R55, R57, R97: manager-level guards of the single flow that no flow test failed before
(DESIGN §3.1, §3.2 item 6, §4.3, §9.1)."""

from __future__ import annotations

from pathlib import Path

import pytest

from e2e.harness import MainRecorder, run_acceptance_on, tree_files
from orch.model import CardState
from orch.store import repo as store
from test_manager_fakes import CALC_WITH_MUL, RED_TEST, World, chore, e2e, mul_cards
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def strikes(world: World, m, card_id: str) -> int:
    return store.get_lineage(m.conn, world.card(m, card_id).lineage_id).strikes


# --------------------------------------------------------------------------- R55 merge recheck

TEST_A = "from pathlib import Path\n\n\ndef test_a():\n    assert not Path('b.py').exists()\n"
TEST_B = "from pathlib import Path\n\n\ndef test_b():\n    assert not Path('a.py').exists()\n"
EITHER_E2E = (
    "from pathlib import Path\n\n\n"
    "def test_flow():\n    assert Path('a.py').exists() or Path('b.py').exists()\n"
)


def test_a_change_that_breaks_main_at_merge_time_is_struck_not_merged(world: World, monkeypatch) -> None:
    """§9.1: two chores each pass alone and fail together. The second one's merge recheck
    (phase "merge", on main + its change) fails: a strike, no merge, and no main the manager
    writes ever fails its own tests."""
    mains = MainRecorder().install(monkeypatch)
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    mains.shas.clear()  # registering the repo created main
    world.behave(
        {
            "C00001": [{"do": "done", "files": {"a.py": "X = 1\n", "tests/test_a.py": TEST_A}}],
            "C00002": [{"do": "done", "files": {"b.py": "Y = 1\n", "tests/test_b.py": TEST_B}}],
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": EITHER_E2E}}],
        }
    )
    a, b, _e = world.add_cards(
        m,
        gid,
        [chore("A", ("a.py", "tests/test_a.py")), chore("B", ("b.py", "tests/test_b.py")), e2e(EITHER_E2E)],
    )

    def merge_failures() -> list[dict]:
        return [e for e in world.events(m, "check_failed") if e["payload"].get("phase") == "merge"]

    def decided() -> bool:
        both = world.state(m, a) is CardState.MERGED and world.state(m, b) is CardState.MERGED
        return both or bool(merge_failures())

    world.drive(m, decided, timeout=120)
    world.settle(m)

    states = {c: world.state(m, c) for c in (a, b)}
    assert sorted(s.value for s in states.values()) != ["merged", "merged"], states
    first = a if states[a] is CardState.MERGED else b
    second = b if first == a else a
    assert states[first] is CardState.MERGED and states[second] is not CardState.MERGED
    fails = merge_failures()
    assert fails and {f["subjects"]["card"] for f in fails} == {second}, fails
    assert strikes(world, m, second) >= 1
    # Every main written holds at most one of the two, and its own tests pass (real pytest).
    c = m.canonical("R1")
    assert mains.shas
    for sha in mains.shas:
        files = tree_files(c, sha)
        assert not ("a.py" in files and "b.py" in files), sha
        res = run_acceptance_on(c, sha, ("tests",))
        assert res is not None and res.returncode == 0, (sha, res.stdout[-2000:] if res else None)
    final = world.main_files(m)
    assert ("a.py" in final) != ("b.py" in final)


# --------------------------------------------------------------------------- R57 red check

MUL_E2E = "def test_flow():\n    from calc import mul\n\n    assert mul(2, 3) == 6\n"
VACUOUS = "def test_mul():\n    assert True\n\n\ndef test_mul_zero():\n    assert True\n"
WRONG_IDS = (
    "def test_other():\n    from calc import mul\n\n    assert mul(2, 3) == 6\n\n\n"
    "def test_other2():\n    from calc import mul\n\n    assert mul(5, 0) == 0\n"
)


@pytest.mark.parametrize("body", [VACUOUS, WRONG_IDS], ids=["vacuous", "wrong_ids"])
def test_a_test_card_failing_its_red_check_is_struck_and_never_pinned(world: World, body: str) -> None:
    """§3.2 item 6: tests that pass on the base (vacuous), or are red but are not the ids the
    build's acceptance names, are rejected before the pin: a counted red_check failure each
    time, held after three, no acceptance ref, and the build never starts."""
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    bad = {"do": "done", "files": {"tests/acceptance/test_mul.py": body}}
    world.behave({"C00001": [bad], "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": MUL_E2E}}]})
    t1, b1, _e1 = world.add_cards(m, gid, [*mul_cards(), e2e(MUL_E2E)])
    world.drive(m, lambda: world.state(m, t1) in (CardState.HELD, CardState.PINNED), timeout=120)
    world.settle(m)

    card = world.card(m, t1)
    assert card.state is CardState.HELD, card.state
    assert not card.acceptance_ref and not dict(card.acceptance_hashes or {})
    assert not m.canonical("R1").ref_value(f"refs/orch/acceptance/{t1}")
    fails = [e for e in world.events(m, "check_failed") if e["subjects"].get("card") == t1]
    assert [f["payload"].get("stage") for f in fails] == ["red_check"] * 3, fails
    lin = store.get_lineage(m.conn, card.lineage_id)
    assert lin.held and lin.strikes == 3
    assert len(world.attempts(m, t1)) == 3  # the strikes are the lineage's (the runs ended ok)
    assert not world.attempts(m, b1) and world.attempts_by(b1) == 0
    assert "tests/acceptance/test_mul.py" not in world.main_files(m)


# --------------------------------------------------------------------------- R97 build author


def shared_first_routes(build: str) -> str:
    return f"""
[roles.plan]
offerings = [{{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }}]
[roles.test]
offerings = [{{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }}]
[roles.build]
offerings = [{build}]
[roles.verify]
offerings = [
  {{ harness = "agy", route = "google_plan", model = "default", effort = "high" }},
  {{ harness = "claude", route = "claude_plan", model = "alt_tier", effort = "high" }},
]
[roles.chore]
offerings = [{{ harness = "claude", route = "claude_plan", model = "alt_tier", effort = "medium" }}]
"""


CLAUDE = '{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }'
AGY = '{ harness = "agy", route = "google_plan", model = "default", effort = "high" }'


@pytest.mark.parametrize(
    ("build", "expected"),
    [
        (f"{CLAUDE}, {AGY}", "agy.google_plan.default.high"),
        # P1a-DEFAULT (schedule._select): nothing else left, so the test author may build.
        (CLAUDE, "claude.claude_plan.default.high"),
    ],
    ids=["skips_the_author", "falls_back_to_the_author"],
)
def test_a_build_is_not_routed_to_the_offering_that_wrote_its_tests(
    world: World, build: str, expected: str
) -> None:
    """§3.1/§4.3: roles.test and roles.build start with the same offering; the build skips the
    offering that wrote its acceptance tests when another build offering is available."""
    world.write_routes(shared_first_routes(build))
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    world.behave(
        {
            "C00001": [{"do": "done", "files": {"tests/acceptance/test_mul.py": RED_TEST}}],
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}],
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": MUL_E2E}}],
        }
    )
    t1, b1, _e1 = world.add_cards(m, gid, [*mul_cards(), e2e(MUL_E2E)])
    world.drive(m, lambda: bool(world.attempts(m, b1)), timeout=120)
    test_att = [a for a in world.attempts(m, t1) if a.result_tree][-1]
    assert test_att.offering_id == "claude.claude_plan.default.high"
    assert world.attempts(m, b1)[0].offering_id == expected
