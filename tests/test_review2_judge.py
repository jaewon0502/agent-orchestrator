"""Review round 2, judge cluster (S8, S22, S23): manager-level judge fixes."""

from __future__ import annotations

from dataclasses import replace
from pathlib import Path
from typing import Any

import pytest

from orch import judge
from orch.manager.judging import WAIT_KO
from orch.model import CardState, Diversity, GoalState, Offering
from orch.store import repo as store
from orch.types import Result
from test_manager_fakes import CALC_WITH_MUL, FAIL_OUT, PASS_OUT, RED_TEST, World, e2e, mul_cards
from test_proc import spawned  # noqa: F401

MUL_E2E = "def test_flow():\n    from calc import add, mul\n\n    assert mul(add(1, 1), 3) == 6\n"
RED_TEST_FIXED = RED_TEST + "\n\ndef test_mul_one():\n    from calc import mul\n\n    assert mul(7, 1) == 7\n"

AGY_ROUTES = """
[roles.plan]
offerings = [{ harness = "agy", route = "google_plan", model = "default", effort = "high" }]
[roles.test]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.build]
offerings = [{ harness = "agy", route = "google_plan", model = "default", effort = "high" }]
[roles.verify]
offerings = [{ harness = "agy", route = "google_plan", model = "judge", effort = "high" }]
[roles.chore]
offerings = [{ harness = "agy", route = "google_plan", model = "default", effort = "medium" }]
"""
AGY_JUDGE_ALIAS = '\n[harness.agy.judge]\nmodel = "{judge}"\nvendor = "google"\n'

CLAUDE_ROUTES = """
[roles.plan]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.test]
offerings = [{ harness = "agy", route = "google_plan", model = "default", effort = "high" }]
[roles.build]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "high" }]
[roles.verify]
offerings = [{ harness = "claude", route = "claude_plan", model = "alt_tier", effort = "high" }]
[roles.chore]
offerings = [{ harness = "claude", route = "claude_plan", model = "default", effort = "medium" }]
"""

MERGE_ON = (CardState.QUEUED, CardState.MERGING, CardState.MERGED)


def judged_by(m: Any, card_id: str) -> list[tuple[str, str]]:
    rows = m.conn.execute(
        "SELECT served_model, diversity FROM verdicts WHERE card_id = ? ORDER BY rowid", (card_id,)
    ).fetchall()
    return [(r["served_model"], r["diversity"]) for r in rows]


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def test_tests_failed_once_are_not_pinned_when_they_come_back_unchanged_s8(world: World) -> None:
    """§8.5: the FAIL on the test card's patch-id is not overturned by a later PASS on the
    same tests. Changed tests are pinned and merged as usual."""
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    same = {"do": "done", "files": {"tests/acceptance/test_mul.py": RED_TEST}}
    fixed = {"do": "done", "files": {"tests/acceptance/test_mul.py": RED_TEST_FIXED}}
    world.behave(
        {
            "C00001": [same, same, fixed],
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}],
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": MUL_E2E}}],
        }
    )
    world.judge.verdicts["mul 수락 테스트"] = [FAIL_OUT, PASS_OUT]  # the PASS repeats
    t1, _b1, _e1 = world.add_cards(m, gid, [*mul_cards(), e2e(MUL_E2E)])
    world.drive(
        m,
        lambda: store.get_goal(m.conn, gid).state is GoalState.DONE or world.state(m, t1) is CardState.HELD,
        timeout=240,
    )
    rows = m.conn.execute(
        "SELECT id, verdict, patch_id FROM verdicts WHERE card_id = ? ORDER BY rowid", (t1,)
    ).fetchall()
    verdicts = [(r["verdict"], r["patch_id"]) for r in rows]
    # DN-01: the unchanged tests are counted at the check stage, before a second judge run.
    assert [v for v, _ in verdicts] == ["FAIL", "PASS"], verdicts
    assert verdicts[0][1] != verdicts[1][1]
    # Pinned and merged: the changed tests, never the FAILed ones.
    assert world.state(m, t1) is CardState.MERGED
    assert world.main_files(m)["tests/acceptance/test_mul.py"] == RED_TEST_FIXED
    refused = [
        e
        for e in world.events(m, "card_state")
        if e["subjects"].get("card") == t1
        and "FAIL 판정을 받은 내용과 같아" in e["payload"].get("reason", "")
    ]
    assert refused and refused[0]["subjects"].get("verdict") == rows[0]["id"]


def test_build_model_is_the_one_the_attempt_started_with_s22(world: World) -> None:
    """An agy build (no served model) on gemini-a; while it is checked the person makes
    gemini-c the builder and gemini-a the judge. gemini-a must not judge its own work."""
    world.write_routes(AGY_ROUTES)
    a = world.paths.control_file("aliases.toml")
    base = a.read_text(encoding="utf-8").replace('model = "gemini-test"', 'model = "gemini-a"')
    a.write_text(base + AGY_JUDGE_ALIAS.format(judge="gemini-b"), "utf-8")
    m = world.start()
    m._dispatch_judges = lambda: None  # held until the aliases changed
    _gid, ids = world.ready(m, "CH1")
    c1 = ids[0]
    world.drive(m, lambda: world.state(m, c1) is CardState.JUDGING, timeout=90)
    assert '"model": "gemini-a"' in (world.counts / f"{c1}.1.jsonl").read_text()
    a.write_text(
        base.replace('model = "gemini-a"', 'model = "gemini-c"') + AGY_JUDGE_ALIAS.format(judge="gemini-a"),
        "utf-8",
    )
    world.apply(m)
    del m._dispatch_judges
    world.drive(m, lambda: c1 in m.judge_waiting or world.state(m, c1) is not CardState.JUDGING, timeout=60)
    assert world.state(m, c1) is CardState.JUDGING, world.describe(m)
    assert m.judge_waiting[c1].startswith(WAIT_KO)
    assert judged_by(m, c1) == []
    # Another model as judge: the card is judged and goes on.
    a.write_text(
        base.replace('model = "gemini-a"', 'model = "gemini-c"') + AGY_JUDGE_ALIAS.format(judge="gemini-b"),
        "utf-8",
    )
    world.apply(m)
    world.drive(m, lambda: world.state(m, c1) in MERGE_ON, timeout=90)
    assert judged_by(m, c1) == [("gemini-b", Diversity.SAME_VENDOR_DIFF_MODEL.value)]


def test_alias_fix_lifts_the_same_model_skip_s23(world: World) -> None:
    """A verify alias served as the build's model is skipped for the candidate; once the
    person points the alias at another model (same offering id), it judges again."""
    world.write_routes(CLAUDE_ROUTES)
    real = world.judge

    class ServedAsBuild:
        calls = real.calls
        verdicts = real.verdicts

        def __call__(self, launch: Any, adapter: Any, **kw: Any) -> Any:
            rr = real(launch, adapter, **kw)
            argv = list(launch.argv)
            if argv[argv.index("--model") + 1] == "sonnet":  # the CLI serves the build's model
                evs = [replace(e, served_models=("opus",)) if isinstance(e, Result) else e for e in rr.events]
                rr = replace(rr, events=evs)
            return rr

    m = world.start(judge_run=ServedAsBuild())
    _gid, ids = world.ready(m, "CH1")
    c1 = ids[0]
    world.drive(m, lambda: c1 in m.judge_state.same_model, timeout=120)
    world.settle(m)
    assert world.state(m, c1) is CardState.JUDGING
    a = world.paths.control_file("aliases.toml")
    a.write_text(a.read_text(encoding="utf-8").replace('model = "sonnet"', 'model = "haiku"'), "utf-8")
    world.apply(m)
    assert store.get_offering(m.conn, "claude.claude_plan.alt_tier.high").offering.model == "haiku"
    world.drive(m, lambda: world.state(m, c1) in MERGE_ON, timeout=120)
    assert judged_by(m, c1)[-1] == ("haiku", Diversity.SAME_VENDOR_DIFF_MODEL.value)


def test_served_identity_takes_vendor_model_pairs_as_build_names_s22() -> None:
    """A build name from an older alias may have another vendor; the judge must differ from it."""
    sonnet = Offering(
        id="claude.claude_plan.alt_tier.high",
        harness="claude",
        route="claude_plan",
        model_alias="alt_tier",
        model="sonnet",
        effort="high",
        model_vendor="anthropic",
        limit_owner="anthropic:subscription",
    )
    events = [Result(harness="claude", is_error=False, served_models=("sonnet",))]
    kw: dict[str, Any] = {"offering": sonnet, "build_vendor": "google", "build_model": "gemini-c"}
    assert judge.served_identity(events, **kw).diversity is Diversity.CROSS_VENDOR
    ident = judge.served_identity(events, **kw, build_aliases=(("anthropic", "sonnet"),))
    assert ident.diversity is Diversity.SAME_MODEL_FRESH
    ident = judge.served_identity(events, **kw, build_aliases=(("anthropic", "opus"),))
    assert ident.diversity is Diversity.SAME_VENDOR_DIFF_MODEL
