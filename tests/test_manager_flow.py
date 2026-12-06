"""orch.manager: the P1a single flow end to end with fakes (DESIGN §3.1, §8, §9.1, §14 P1a)."""

from __future__ import annotations

import re
import threading
import time
import tomllib
from pathlib import Path

import pytest

from orch.control import init as control_init
from orch.control.schema import BANNED_CONCURRENCY_KEYS, is_concurrency_key
from orch.gitops import Canonical
from orch.human.protocol import ErrorCode
from orch.manager import core
from orch.model import CardState, GoalState
from orch.store import repo as store
from orch.types import Outcome
from test_manager_fakes import CALC_WITH_MUL, RED_TEST, World, chores_goal, e2e, mul_cards
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def test_chore_goal_runs_to_done(world: World) -> None:
    m = world.start()
    gid, (cid, eid) = world.ready(m, "CH1")
    world.drive(m, lambda: store.get_goal(m.conn, gid).state is GoalState.DONE, timeout=90)
    files = world.main_files(m)
    assert files["notes/CH1/a.txt"] == "work\n"
    assert "tests/e2e/test_flow.py" in files
    assert world.state(m, cid) is CardState.MERGED and world.state(m, eid) is CardState.MERGED


MUL_E2E = "def test_flow():\n    from calc import add, mul\n\n    assert mul(add(1, 1), 3) == 6\n"


def test_test_card_and_build_card_merge_together(world: World, monkeypatch: pytest.MonkeyPatch) -> None:
    """§3.1: the test card is pinned, the build starts from main + the pin, and main never
    holds the acceptance tests without the build that satisfies them."""
    mains: list[str] = []
    real_cas = Canonical.update_ref_cas

    def recording_cas(self, ref, new, old):
        ok = real_cas(self, ref, new, old)
        if ok and ref == "refs/heads/main":
            mains.append(new)
        return ok

    monkeypatch.setattr(Canonical, "update_ref_cas", recording_cas)
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    mains.clear()  # registering the repo created main
    world.behave(
        {
            "C00001": [{"do": "done", "files": {"tests/acceptance/test_mul.py": RED_TEST}}],
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}],
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": MUL_E2E}}],
        }
    )
    t1, b1, e1 = world.add_cards(m, gid, [*mul_cards(), e2e(MUL_E2E)])
    world.drive(m, lambda: world.state(m, t1) is CardState.PINNED, timeout=60)
    tcard = world.card(m, t1)
    assert tcard.acceptance_ref and dict(tcard.acceptance_hashes)
    assert "tests/acceptance/test_mul.py" not in world.main_files(m)
    world.drive(m, lambda: store.get_goal(m.conn, gid).state is GoalState.DONE, timeout=120)

    assert [world.state(m, c) for c in (t1, b1, e1)] == [CardState.MERGED] * 3
    files = world.main_files(m)
    assert files["calc.py"] == CALC_WITH_MUL and files["tests/acceptance/test_mul.py"] == RED_TEST
    c = m.canonical("R1")
    assert len(mains) == 2  # the build with its tests, then the e2e tests
    for sha in mains:
        tree = c.ls_tree(c.tree_of(sha))
        if "tests/acceptance/test_mul.py" in tree:
            assert "def mul" in c.blob_text(tree["calc.py"].oid).text, sha
    # The build was judged by another vendor, and built by another offering than the tests.
    build_att = [a for a in world.attempts(m, b1) if a.result_tree][-1]
    test_att = [a for a in world.attempts(m, t1) if a.result_tree][-1]
    assert build_att.offering_id != test_att.offering_id
    assert {v["level"] for v in world.events(m, "merged")} == {"info"}


AGY_CHORE = """
[roles.plan]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.test]
offerings = [{ harness = "agy", route = "google_plan", model = "default", effort = "high" }]
[roles.build]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.verify]
offerings = [
  { harness = "agy", route = "google_plan", model = "default", effort = "high" },
  { harness = "claude", route = "claude_plan", model = "alt_tier", effort = "high" },
]
[roles.chore]
offerings = [{ harness = "agy", route = "google_plan", model = "default", effort = "medium" }]
"""


def test_nothing_is_scheduled_before_the_first_policy_apply(world: World) -> None:
    m = world.start()
    gid = world.goal(m)
    cards, plan = chores_goal("CH1")
    world.behave(plan)
    world.add_cards(m, gid, cards)
    for _ in range(4):
        m.tick()
        world.clock.advance(31)
    assert not m.running and not store.list_running_attempts(m.conn)
    view = world.ok(m, "top")["view"]
    assert view["policy_applied"] is False and view["unapplied_control"] is True
    world.apply(m)
    world.drive(m, lambda: bool(m.running), timeout=30)


def test_policy_apply_changes_the_routes(world: World) -> None:
    m = world.start()
    world.ready(m, "RA")
    world.drive(m, lambda: bool(m.running), timeout=30)
    first = next(iter(m.running.values()))
    assert first.offering.harness == "claude"  # template: chore -> claude first

    world.write_routes(AGY_CHORE)
    diff = world.ok(m, "policy_diff")
    assert diff["changed"] is True and "roles.chore" in diff["diff"]
    world.write_routes(AGY_CHORE + "\n# edited after the diff\n")
    stale = world.op(m, "policy_apply", {"plan_hash": diff["plan_hash"]}, verified=True)
    assert not stale.ok and stale.error.code == ErrorCode.CONFLICT.value
    unverified = world.op(m, "policy_apply", {"plan_hash": world.ok(m, "policy_diff")["plan_hash"]})
    assert not unverified.ok and unverified.error.code == ErrorCode.IDENTITY_REQUIRED.value
    world.apply(m)
    assert world.events(m, "policy_applied")[-1]["payload"]["snapshot"] == 2

    gid2 = world.goal(m, "두 번째 목표")
    cards, plan = chores_goal("RB", where="tests/e2e_b", first=3)
    world.behave(plan)
    c2, _e2 = world.add_cards(m, gid2, cards)
    world.drive(
        m, lambda: any(ra.card_id == c2 for ra in m.running.values()) or world.attempts(m, c2), timeout=30
    )
    assert world.attempts(m, c2)[0].offering_id == "agy.google_plan.default.medium"


def test_no_control_template_has_a_fixed_concurrency_key() -> None:
    """§17.3: how many run is decided by admission; no template may carry a count."""
    root = Path(control_init.__file__).parent / "templates"
    found: list[str] = []

    def walk(obj, path: str) -> None:
        if isinstance(obj, dict):
            for k, v in obj.items():
                if is_concurrency_key(k):
                    found.append(f"{path}.{k}")
                walk(v, f"{path}.{k}")
        elif isinstance(obj, list):
            for i, v in enumerate(obj):
                walk(v, f"{path}[{i}]")

    names = sorted(p.name for p in root.glob("*.toml"))
    assert names == ["aliases.toml", "hosts.toml", "policy.toml", "routes.toml"]
    for name in names:
        walk(tomllib.loads((root / name).read_text(encoding="utf-8")), name)
    assert not found
    # The manager package does not carry one either: no named constant, and no literal
    # compared with how many run (e.g. ``len(self.running) >= 8``).
    pkg = Path(core.__file__).parent
    count_vs_literal = re.compile(
        r"len\([\w.]*running[\w.]*(?:\([^()]*\))?\)\s*(?:>=|>|==|<=|<)\s*\d"
        r"|\d\s*(?:>=|>|==|<=|<)\s*len\([\w.]*running"
    )
    for src in pkg.glob("*.py"):
        text = src.read_text(encoding="utf-8")
        for word in BANNED_CONCURRENCY_KEYS:
            assert f"{word.upper()} =" not in text, (src.name, word)
        assert not count_vs_literal.search(text), (src.name, count_vs_literal.search(text))


def test_human_ops_answer_with_ids_counts_and_manager_text(world: World) -> None:
    m = world.start()
    gid, (cid, eid) = world.ready(m, "CH1")
    goals = world.ok(m, "goal_list")["goals"]
    assert [g["id"] for g in goals] == [gid] and goals[0]["state"] == "active"
    shown = world.ok(m, "goal_show", {"goal_id": gid})
    assert [c["id"] for c in shown["cards"]] == [cid, eid] and shown["cards"][0]["kind"] == "chore"
    assert not world.op(m, "goal_show", {"goal_id": "G9"}).ok
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=60)
    aid = world.attempts(m, cid)[0].id
    log = world.ok(m, "log_attempt", {"attempt_id": aid})
    assert log["attempt_id"] == aid and aid in log["text"] and log["lines"]
    evs = world.ok(m, "events", {"limit": 500})["events"]
    kinds = {e["kind"] for e in evs}
    assert {"goal_added", "card_added", "attempt_started", "verdict", "merged", "policy_applied"} <= kinds
    status = world.ok(m, "status")["view"]
    assert status["merged"] >= 1 and status["policy_applied"] is True
    bad = world.op(m, "card_add", {"goal_id": gid, "cards_json": "[]"})
    assert not bad.ok and bad.error.code == ErrorCode.BAD_REQUEST.value
    not_repo = world.op(m, "goal_add", {"repo": str(world.root), "prompt": "x"})
    assert not not_repo.ok


def test_goal_cancel_stops_its_attempts_without_counting(world: World) -> None:
    m = world.start()
    gid, (cid, eid) = world.ready(m, "CH1", behave={"C00001": [{"do": "sleep", "s": 60}]})
    world.drive(m, lambda: any(ra.card_id == cid for ra in m.running.values()), timeout=30)
    res = world.ok(m, "goal_cancel", {"goal_id": gid})
    assert res["cards"] == 2 and res["attempts"] >= 1
    world.drive(m, lambda: not m.running, timeout=30, step=0)
    assert store.get_goal(m.conn, gid).state is GoalState.CANCELLED
    assert world.state(m, cid) is CardState.CANCELLED
    att = world.attempts(m, cid)[0]
    assert att.outcome is Outcome.SUPERSEDED and not att.counts_as_failure


def test_status_answers_off_the_main_thread_quickly(world: World) -> None:
    m = world.start()
    world.ready(m, "CH1")
    out: dict = {}

    def call() -> None:
        t0 = time.monotonic()
        out["resp"] = world.op(m, "top")
        out["s"] = time.monotonic() - t0

    t = threading.Thread(target=call)
    t.start()
    t.join(10)  # the main thread is not ticking
    assert out["resp"].ok and out["s"] < 1.5
    assert out["resp"].result["view"]["policy_applied"] is True


def test_five_cards_merge_without_a_person(world: World) -> None:
    """§14 P1a: five cards (four chores and the end-to-end card) merge with no human step."""
    m = world.start()
    gid, cids = world.ready(m, "NA", "NB", "NC", "ND")
    assert len(cids) == 5
    world.drive(m, lambda: store.get_goal(m.conn, gid).state is GoalState.DONE, timeout=120)
    assert all(world.state(m, c) is CardState.MERGED for c in cids)
    files = world.main_files(m)
    assert all(f"notes/{s}/a.txt" in files for s in ("NA", "NB", "NC", "ND"))
    # One merge per card, in a serial queue; the e2e card merged last.
    merged = [e["subjects"]["card"] for e in world.events(m, "merged")]
    assert sorted(merged) == sorted(cids) and merged[-1] == cids[-1]
    assert not [e for e in world.events(m, "held")]
