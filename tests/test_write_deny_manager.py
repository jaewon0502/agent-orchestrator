"""DN-33 in the manager: the scheduler hands the goal's acceptance globs and the start
tree's pytest config to the attempt, so a claude R1 worker runs with the card's deny rules.

Real manager, fake CLIs (``test_manager_fakes.World``), no network, no paid run.
"""

from __future__ import annotations

import json
import os
from pathlib import Path

import pytest

import orch.manager.schedule as sched
from orch.attempt import write_deny_globs
from orch.model import CardKind, CardState
from test_manager_admission import ONE_ROUTE
from test_manager_fakes import World
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def test_a_chore_attempt_runs_with_the_cards_deny_rules(world, monkeypatch):
    world.write_routes(ONE_ROUTE)  # chores on claude
    plans = []
    real = sched.run_attempt

    def spy(plan, **kw):
        plans.append(plan)
        return real(plan, **kw)

    monkeypatch.setattr(sched, "run_attempt", spy)
    m = world.start()
    _, cids = world.ready(m, "CH1")
    c1 = cids[0]
    world.drive(m, lambda: world.state(m, c1) not in (CardState.READY, CardState.RUNNING), timeout=60)
    plan = next(p for p in plans if p.card.id == c1)
    # The goal's acceptance globs (the e2e card's), as the post-run checks read them.
    assert plan.acceptance_paths == ("tests/e2e/**",)
    # pytest.ini at the root without testpaths: the whole tree is searched.
    assert plan.test_roots == ()
    assert plan.write_deny == write_deny_globs(
        CardKind.CHORE, acceptance_paths=("tests/e2e/**",), test_globs=plan.test_globs, test_roots=()
    )
    assert {"tests/e2e/**", "**/policy.toml", "**/conftest.py"} <= set(plan.write_deny)
    assert "**/test_*.py" not in plan.write_deny  # test-file rules are for build cards
    (att,) = world.attempts(m, c1)[:1]
    settings = m.paths.attempt_dir(att.id) / "state" / "claude-settings.json"
    deny = json.loads(settings.read_text(encoding="utf-8"))["permissions"]["deny"]
    wt = os.path.realpath(m.paths.worktree(att.id))
    assert f"Edit(/{wt}/tests/e2e/**)" in deny and f"Edit(/{wt}/**/policy.toml)" in deny


class _Broken:
    def __getattr__(self, name):
        def fail(*a, **kw):
            raise OSError("git gone")

        return fail


def test_scope_rules_read_the_pytest_config_once(world):
    m = world.start()
    _, cids = world.ready(m, "CH1")
    card = world.card(m, cids[0])
    canonical = m.canonical(card.repo_id)
    tree = canonical.tree_of(canonical.rev_parse("refs/heads/main"))
    logged: list[str] = []
    rules = sched._ScopeRules(canonical, card, tree, (), None)
    first = rules.collect(logged.append)
    assert first is not None and first.test_roots == () and not logged
    assert rules.collect(logged.append) is first  # read once
    # Git failing: None (the deny rules that need the config are left out), logged, asked again.
    broken = sched._ScopeRules(_Broken(), card, tree, (), None)
    assert broken.collect(logged.append) is None and broken.violations(tree, logged.append) is None
    assert len(logged) == 2 and "not read" in logged[0]


#: test_review2_sched_manager's slow chore: sleeps (stopped meanwhile), then adds b.txt.
SLEEP_THEN_B = [{"do": "sleep", "s": 60}, {"do": "done", "files": {"notes/K1/b.txt": "b\n"}}]


def test_a_resumed_attempt_starts_without_the_seeds_write_denied_changes(world, monkeypatch):
    """A resume seed carrying a change the card may not make (a protected pytest.ini, a
    new file under the goal's acceptance globs) fails the post-run checks whatever the
    worker does, and a claude worker's deny rules refuse undoing it. The scheduler puts
    those paths back as the start tree has them and names them in the prompt; the rest of
    the stopped work stays."""
    from orch.store import repo as store

    m = world.start()
    _, cids = world.ready(m, "K1", behave={"C00001": SLEEP_THEN_B})
    cid = cids[0]
    world.drive(m, lambda: cid in {ra.card_id for ra in m.running.values()}, timeout=60)
    aid = next(a for a, ra in m.running.items() if ra.card_id == cid)
    world.drive(m, lambda: world.attempts_by(cid) >= 1, timeout=30, step=0)
    wt = world.paths.worktree(aid)
    (wt / "notes" / "K1").mkdir(parents=True, exist_ok=True)
    (wt / "notes" / "K1" / "a.txt").write_text("half done\n", encoding="utf-8")
    (wt / "pytest.ini").write_text("[pytest]\npythonpath = .\naddopts = -q\n", encoding="utf-8")
    (wt / "tests" / "e2e").mkdir(parents=True, exist_ok=True)
    (wt / "tests" / "e2e" / "test_extra.py").write_text("def test_x():\n    pass\n", encoding="utf-8")
    world.ok(m, "stop", {"scope": "card", "target": cid})
    world.drive(m, lambda: world.state(m, cid) is CardState.STOPPED, timeout=30, step=0)
    canonical = m.canonical("R1")
    seed = canonical.ls_tree(store.kv_get(m.conn, sched.kv_resume(cid))["tree"])
    assert {"notes/K1/a.txt", "tests/e2e/test_extra.py"} <= set(seed)

    plans = []
    real = sched.run_attempt

    def spy(plan, **kw):
        plans.append(plan)
        return real(plan, **kw)

    monkeypatch.setattr(sched, "run_attempt", spy)
    world.ok(m, "resume", {"scope": "card", "target": cid}, verified=True)
    world.drive(
        m, lambda: len(world.attempts(m, cid)) >= 2 and world.attempts(m, cid)[1].ended_at, timeout=90
    )
    (plan,) = plans
    files, start = canonical.ls_tree(plan.seed_tree), canonical.ls_tree(plan.start_tree)
    assert seed["pytest.ini"] != start["pytest.ini"]
    assert files["pytest.ini"] == start["pytest.ini"] and "tests/e2e/test_extra.py" not in files
    assert files["notes/K1/a.txt"] == seed["notes/K1/a.txt"]
    assert "시작 상태로 되돌려 두었다" in plan.prompt
    assert "- pytest.ini" in plan.prompt and "- tests/e2e/test_extra.py" in plan.prompt
    # The resumed attempt's own change passes the checks after the run.
    a2 = world.attempts(m, cid)[1]
    assert a2.result_tree and {"notes/K1/a.txt", "notes/K1/b.txt"} <= set(canonical.ls_tree(a2.result_tree))
    world.drive(m, lambda: world.state(m, cid) is not CardState.RUNNING, timeout=60)
    assert not [e for e in world.events(m, "check_failed") if e["subjects"].get("card") == cid]
