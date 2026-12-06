"""Review fixes, judge cluster, pure parts (R7, R37, R38, R46, R48, R86): router, judge, sizing."""

from __future__ import annotations

import random
from dataclasses import dataclass
from pathlib import Path

import pytest

from orch import judge, router, sizing
from orch.judge import JUDGE_FORBIDDEN_TOOL, JUDGE_FORBIDDEN_TOOL_REFUSED, JUDGE_READ_OUTSIDE_SNAPSHOT
from orch.model import Diversity, Offering, RoleName, Size
from orch.router import BundleState, NoSelection, Selection
from orch.types import Outcome, Result, ToolResult, ToolUse
from test_judge import PASS_OUT, claude_events, codes, judge_once

SONNET = Offering(
    id="claude.claude_plan.alt_tier.high",
    harness="claude",
    route="claude_plan",
    model_alias="alt_tier",
    model="sonnet",
    effort="high",
    model_vendor="anthropic",
    limit_owner="anthropic:subscription",
)
OPUS = Offering(
    id="claude.claude_plan.default.high",
    harness="claude",
    route="claude_plan",
    model_alias="default",
    model="opus",
    effort="high",
    model_vendor="anthropic",
    limit_owner="anthropic:subscription",
)
GEMINI = Offering(
    id="agy.google_plan.default.high",
    harness="agy",
    route="google_plan",
    model_alias="default",
    model="gemini-test",
    effort="high",
    model_vendor="google",
    limit_owner="google:subscription",
)
ALIAS_VENDORS = {"opus": "anthropic", "sonnet": "anthropic", "gemini-test": "google"}


# --------------------------------------------------------------------------- R7, R46: aliases


@pytest.mark.parametrize(
    ("a", "b", "same"),
    [
        ("sonnet", "claude-sonnet-5", True),
        ("opus", "claude-opus-5-5", True),
        ("sonnet", "claude-sonnet-5-5-20260101", True),
        ("x-4-5", "x-4-5-20251101", True),
        ("x-4-5", "x-4-5@20251101", True),
        ("opus", "claude-sonnet-5", False),
        ("sonnet", "claude-haiku-4-5", False),
        ("claude-sonnet-4-5", "claude-sonnet-5", False),
        ("son", "claude-sonnet-5", False),  # whole name parts only
        ("gemini-test", "claude-sonnet-5", False),
    ],
)
def test_same_model_matches_a_cli_alias_inside_a_served_id(a: str, b: str, same: bool) -> None:
    assert router.same_model(a, b) is same
    assert router.same_model(b, a) is same


def test_verify_pick_sees_the_alias_judge_as_the_build_model_r46() -> None:
    """Build served as the full id; the only verify offering names the same model by alias."""
    statuses = {GEMINI.id: router.OfferingStatus(offering_id=GEMINI.id, disabled=True)}
    sel = router.select(
        RoleName.VERIFY,
        [GEMINI, SONNET],
        statuses,
        {},
        now=1000.0,
        build_identity=("anthropic", "claude-sonnet-5-5"),
    )
    assert isinstance(sel, Selection)
    assert sel.diversity is Diversity.SAME_MODEL_FRESH and not sel.satisfies_decision3


def test_verify_pick_checks_the_requested_build_model_too_r7() -> None:
    """The recorded served model is a helper (listed first); the requested alias is the real one."""
    sel = router.select(
        RoleName.VERIFY,
        [SONNET],
        {},
        {},
        now=1000.0,
        build_identity=("anthropic", "claude-haiku-4-5"),
        build_aliases=[("anthropic", "sonnet")],
    )
    assert isinstance(sel, Selection)
    assert sel.diversity is Diversity.SAME_MODEL_FRESH and not sel.satisfies_decision3
    # Another model of the same vendor still satisfies decision 3.
    sel = router.select(
        RoleName.VERIFY,
        [SONNET, OPUS],
        {},
        {},
        now=1000.0,
        build_identity=("anthropic", "claude-haiku-4-5"),
        build_aliases=[("anthropic", "sonnet")],
    )
    assert isinstance(sel, Selection) and sel.offering is OPUS and sel.satisfies_decision3


def test_least_diversity_is_the_most_conservative() -> None:
    builds = [("anthropic", "claude-haiku-4-5"), ("anthropic", "sonnet")]
    assert router.least_diversity(builds, ("anthropic", "claude-sonnet-5")) is Diversity.SAME_MODEL_FRESH
    assert router.least_diversity(builds, ("google", "gemini-test")) is Diversity.CROSS_VENDOR
    with pytest.raises(ValueError):
        router.least_diversity([], ("google", "gemini-test"))


def test_served_full_id_of_an_alias_judge_counts_as_that_model_r7() -> None:
    events = [Result(harness="claude", is_error=False, served_models=("claude-haiku-4-5", "claude-sonnet-5"))]
    # Build recorded as the helper model, requested "sonnet": the sonnet judge is the same model.
    ident = judge.served_identity(
        events,
        offering=SONNET,
        build_vendor="anthropic",
        build_model="claude-haiku-4-5",
        model_vendors=ALIAS_VENDORS,
        build_aliases=("sonnet",),
    )
    assert ident.served_model == "claude-sonnet-5"
    assert ident.diversity is Diversity.SAME_MODEL_FRESH and not ident.problems
    # An agy build judged by the sonnet alias served as the full id is cross-vendor, no
    # "served model differs" problem (the vendor comes from the alias table).
    ident = judge.served_identity(
        [Result(harness="claude", is_error=False, served_models=("claude-sonnet-5",))],
        offering=SONNET,
        build_vendor="google",
        build_model="gemini-test",
        model_vendors=ALIAS_VENDORS,
    )
    assert ident.vendor == "anthropic" and ident.diversity is Diversity.CROSS_VENDOR and not ident.problems


def test_judge_plan_build_aliases_reach_the_diversity(tmp_path: Path) -> None:
    res, _ = judge_once(
        tmp_path,
        claude_events(PASS_OUT, served=("a-model-judge",)),
        plan_kw={"build_vendor": "anthropic", "build_model": "helper-x", "build_aliases": ("a-model-judge",)},
    )
    assert res.diversity is Diversity.SAME_MODEL_FRESH and not res.satisfies_decision3


# --------------------------------------------------------------------------- R37: read paths


SNAP = "/orch-test/tmp/judge-A1-0000/snapshot"


def _outside_codes(tool: ToolUse, allowed: frozenset[str]) -> set[str]:
    events = [tool, ToolResult(harness=tool.harness, tool_use_id=tool.id, is_error=False)]
    return {p.code for p in judge.tool_problems(events, allowed=allowed, snapshot_dir=Path(SNAP))}


AGY_ALLOWED = frozenset(judge.AGY_R0_READ_TOOLS)
CLAUDE_ALLOWED = frozenset({"Read", "Glob", "Grep", "StructuredOutput"})


def _agy(name: str, **inp: object) -> tuple[ToolUse, frozenset[str]]:
    return ToolUse(harness="agy", id="1", name=name, input=inp), AGY_ALLOWED


def _cl(name: str, **inp: object) -> tuple[ToolUse, frozenset[str]]:
    return ToolUse(harness="claude", id="1", name=name, input=inp), CLAUDE_ALLOWED


@pytest.mark.parametrize(
    "case",
    [
        _agy("codebase_search", TargetDirectories=["../.."]),
        _agy("codebase_search", TargetDirectories=["/Users"]),
        _agy("find_by_name", SearchDirectory="/Users"),
        _agy("view_file", Args={"AbsolutePath": "/etc/x"}),
        _cl("Glob", pattern="/Users/**/*.md"),
        _cl("Glob", pattern="../../*.jsonl"),
    ],
)
def test_reads_outside_the_snapshot_in_any_argument_shape_are_caught(case: tuple) -> None:
    assert JUDGE_READ_OUTSIDE_SNAPSHOT in _outside_codes(*case)


@pytest.mark.parametrize(
    "case",
    [
        _agy("codebase_search", TargetDirectories=["src"]),
        _agy("find_by_name", SearchDirectory=f"{SNAP}/src"),
        _cl("Glob", pattern="src/**/*.py"),
        _cl("Grep", pattern="a..b", path="src"),
    ],
)
def test_reads_inside_the_snapshot_stay_fine(case: tuple) -> None:
    assert _outside_codes(*case) == set()


# --------------------------------------------------------------------------- R38: refusal evidence


def _bash(result: ToolResult, result_event: Result | None = None) -> list:
    events = [
        ToolUse(harness=result.harness, id="t1", name="Bash", input={"command": "curl x; false"}),
        result,
    ]
    if result_event is not None:
        events.append(result_event)
    return events


def test_forbidden_tool_that_ran_and_failed_is_a_lock_breach(tmp_path: Path) -> None:
    raw = {
        "type": "user",
        "message": {"content": [{"type": "tool_result", "tool_use_id": "t1", "content": "Exit code 1"}]},
    }
    tools = [
        ToolUse(harness="claude", id="t1", name="Bash", input={"command": "curl x; false"}),
        ToolResult(harness="claude", tool_use_id="t1", is_error=True, raw=raw),
    ]
    res, _ = judge_once(tmp_path, claude_events(PASS_OUT, tools=tools))
    assert res.outcome is Outcome.HARNESS_DRIFT
    assert JUDGE_FORBIDDEN_TOOL in codes(res) and JUDGE_FORBIDDEN_TOOL_REFUSED not in codes(res)


def test_forbidden_tool_listed_in_permission_denials_is_refused() -> None:
    denied = Result(harness="claude", is_error=False, denials=({"tool_name": "Bash", "tool_use_id": "t1"},))
    events = _bash(ToolResult(harness="claude", tool_use_id="t1", is_error=True), denied)
    got = [p.code for p in judge.tool_problems(events, allowed=CLAUDE_ALLOWED, snapshot_dir=Path(SNAP))]
    assert JUDGE_FORBIDDEN_TOOL_REFUSED in got and JUDGE_FORBIDDEN_TOOL not in got


@pytest.mark.parametrize(
    ("state", "code"), [("failed", JUDGE_FORBIDDEN_TOOL), ("denied", JUDGE_FORBIDDEN_TOOL_REFUSED)]
)
def test_agy_failed_step_ran_but_denied_step_did_not(state: str, code: str) -> None:
    raw = {"type": "step_update", "step_update": {"status": state, "tool_info": {"name": "run_command"}}}
    events = [
        ToolUse(harness="agy", id="s1", name="run_command", input={"CommandLine": "ls"}, raw=raw),
        ToolResult(harness="agy", tool_use_id="s1", is_error=True, raw=raw),
    ]
    got = [p.code for p in judge.tool_problems(events, allowed=AGY_ALLOWED, snapshot_dir=Path(SNAP))]
    assert got == [code]


# --------------------------------------------------------------------------- R48: reset pacing


def test_release_pacer_spreads_the_waiting_set_after_a_reset() -> None:
    pacer = router.ReleasePacer(random.Random(7))
    reset = 10_000.0
    ids = [f"C{i}" for i in range(6)]
    for i in ids:
        pacer.wait(i, reset)
        assert pacer.may_start(i, reset - 1)  # before the reset: the router decides
    started = [i for i in ids if pacer.may_start(i, reset + 1)]
    assert len(started) <= 1  # per minute: max(1, 20 % of 6) = 1
    times = sorted(pacer.release_at(i) or 0.0 for i in ids)
    assert all(t >= reset for t in times)
    assert all(b - a >= 60.0 - 1e-6 for a, b in zip(times, times[1:], strict=False))
    assert all(pacer.may_start(i, reset + 120 + 60 * len(ids)) for i in ids)
    for i in ids:
        pacer.started(i)
        assert pacer.release_at(i) is None


def test_release_pacer_forgets_items_that_left_and_unpaced_items_start() -> None:
    pacer = router.ReleasePacer(random.Random(1))
    pacer.wait("A", 100.0)
    pacer.wait("B", 100.0)
    pacer.retain({"B"})
    pacer.may_start("B", 101.0)
    assert pacer.release_at("A") is None and pacer.release_at("B") is not None
    assert pacer.may_start("never-waited", 101.0)
    pacer.wait("B", None)  # waits for something else now
    assert pacer.may_start("B", 101.0)


def test_select_reports_the_reset_the_pacer_needs() -> None:
    bundles = {("google:subscription", None): BundleState(exhausted_until=5000.0)}
    sel = router.select(
        RoleName.VERIFY, [GEMINI], {}, bundles, now=1000.0, build_identity=("anthropic", "opus")
    )
    assert isinstance(sel, NoSelection) and sel.earliest_reset == 5000.0


# --------------------------------------------------------------------------- R86: pyproject texts


@dataclass(frozen=True)
class _Ch:
    path: str
    old_blob: str | None
    new_blob: str | None
    old_mode: str = "100644"
    new_mode: str = "100644"


OLD_PY = '[project]\nname = "x"\ndependencies = ["a"]\n\n[tool.ruff]\nline-length = 100\n'
NEW_PY = OLD_PY.replace("line-length = 100", "line-length = 110")


def test_pyproject_texts_lets_a_tool_table_edit_stay_small() -> None:
    blobs = {"o": OLD_PY, "n": NEW_PY}
    changes = [_Ch("pyproject.toml", "o", "n"), _Ch("src/a.py", "x", "y")]
    texts = sizing.pyproject_texts(changes, blobs.get)
    assert texts == {"pyproject.toml": (OLD_PY, NEW_PY)}
    numstat = [sizing.NumStat(path="pyproject.toml", added=1, deleted=1)]
    with_texts = sizing.actual_size(numstat, ["pyproject.toml"], pyproject_texts=texts)
    without = sizing.actual_size(numstat, ["pyproject.toml"])
    assert with_texts.size is Size.TRIVIAL and not with_texts.sensitive
    assert without.size is Size.LARGE  # unknown texts stay on the strict side
    assert sizing.raise_note_ko(Size.TRIVIAL, with_texts) is None
    assert sizing.raise_note_ko(Size.TRIVIAL, without) is not None


def test_pyproject_texts_leaves_unreadable_or_gitlink_files_strict() -> None:
    changes = [
        _Ch("pyproject.toml", "o", "big"),
        _Ch("sub/pyproject.toml", None, "n"),
        _Ch("mod/pyproject.toml", "o", "n", new_mode="160000"),
    ]
    texts = sizing.pyproject_texts(changes, {"o": OLD_PY, "n": NEW_PY}.get)
    assert texts == {"sub/pyproject.toml": (None, NEW_PY)}
