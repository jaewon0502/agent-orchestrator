"""Tests for orch.classify (DESIGN §5, §4.4, §17.3, §17.5, §17.6).

Events are built directly from orch.types; no adapter module is needed.
"""

from __future__ import annotations

import signal
from dataclasses import replace
from typing import Any

import pytest

from orch import problem_codes as pc
from orch.classify import (
    AGY,
    DEFAULT_EXHAUSTION_S,
    DRIFT_CLI_REFUSED,
    DRIFT_NO_INIT,
    Classification,
    RunFacts,
    classify,
)
from orch.types import (
    COUNTS_AS_TASK_FAILURE,
    ApiRetry,
    Error,
    ErrorKind,
    Event,
    Init,
    Outcome,
    Problem,
    RateLimit,
    RateStatus,
    Result,
    Text,
    ToolUse,
)

NOW = 1_800_000_000.0
LATER = NOW + 5 * 86400.0
CLAUDE = "claude"
OC = Outcome
K = ErrorKind
SIGKILL = int(signal.SIGKILL)
SIGSEGV = int(signal.SIGSEGV)


# --- event builders -------------------------------------------------------


def init(h: str = CLAUDE) -> Init:
    return Init(harness=h, session_id="s1", model="m")


def ok(h: str = CLAUDE, subtype: str | None = "success", denials: tuple[Any, ...] = ()) -> Result:
    return Result(harness=h, is_error=False, subtype=subtype, denials=denials)


def bad(h: str = CLAUDE, subtype: str | None = "error_during_execution") -> Result:
    return Result(harness=h, is_error=True, subtype=subtype)


def err(kind: ErrorKind, status: int | None = None, h: str = CLAUDE, source: str = "stream") -> Error:
    return Error(harness=h, kind=kind, source=source, http_status=status)


def rl(status: RateStatus, h: str = CLAUDE, **kw: Any) -> RateLimit:
    return RateLimit(harness=h, status=status, **kw)


def tool(h: str = CLAUDE) -> ToolUse:
    return ToolUse(harness=h, id="t1", name="Bash")


def facts(**kw: Any) -> RunFacts:
    kw.setdefault("harness", CLAUDE)
    kw.setdefault("exit_code", 0)
    return RunFacts(**kw)


A_INIT = init(AGY)
A_429 = err(K.RATE_LIMIT, 429, h=AGY, source="stderr")
DENIED = ({"tool": "run_command"},)


# --- single rules ---------------------------------------------------------

# (events, facts kwargs, expected outcome)
SINGLE_RULES = [
    # Clean exit (§5, §1.9)
    pytest.param([init(), ok()], {}, OC.SUCCEEDED, id="claude-ok"),
    pytest.param([A_INIT, ok(AGY, subtype=None)], {"harness": AGY}, OC.SUCCEEDED, id="agy-ok-no-reason"),
    pytest.param([init(), ok(denials=DENIED)], {}, OC.SUCCEEDED, id="claude-denials-informational"),
    pytest.param([A_INIT, ok(AGY, None, DENIED)], {"harness": AGY}, OC.TASK_FAIL, id="agy-denied-actions"),
    pytest.param([ok()], {"expects_init": False}, OC.SUCCEEDED, id="no-init-not-expected"),
    # Drift (§5, §7.2)
    pytest.param(
        [init(), ok()], {"drift_problems": (Problem(code=pc.TOOLS_MISMATCH),)}, OC.HARNESS_DRIFT, id="drift"
    ),
    # The CLI refused or misapplied the launch (ErrorKind.HARNESS, §5)
    pytest.param([init(), err(K.HARNESS), bad()], {"exit_code": 1}, OC.HARNESS_DRIFT, id="harness-error"),
    pytest.param(
        [err(K.HARNESS, source="stderr")],
        {"exit_code": 1},
        OC.HARNESS_DRIFT,
        id="claude-unknown-option-no-init",
    ),
    pytest.param(
        [err(K.HARNESS, h=AGY, source="exit")],
        {"harness": AGY, "exit_code": 2},
        OC.HARNESS_DRIFT,
        id="agy-exit-2",
    ),
    pytest.param(
        [err(K.HARNESS), bad()], {"exit_code": 1}, OC.HARNESS_DRIFT, id="claude-startup-failure-result"
    ),
    pytest.param([ok()], {}, OC.HARNESS_DRIFT, id="clean-exit-no-init"),
    pytest.param([], {"exit_code": 1}, OC.HARNESS_DRIFT, id="flag-rejected-no-events"),
    pytest.param([err(K.UNKNOWN, source="exit")], {"exit_code": 2}, OC.HARNESS_DRIFT, id="unknown-no-init"),
    pytest.param([init(), Text(harness=CLAUDE, text="hi")], {}, OC.HARNESS_DRIFT, id="exit0-no-result"),
    # Account evidence (§5)
    pytest.param([init(), err(K.AUTH, 401), bad()], {"exit_code": 1}, OC.AUTH_INVALID, id="auth"),
    pytest.param(
        [err(K.AUTH, h=AGY, source="stderr")],
        {"harness": AGY, "exit_code": 3},
        OC.AUTH_INVALID,
        id="auth-before-init",
    ),
    pytest.param(
        [init(), err(K.MODEL_NOT_FOUND, 404), bad()],
        {"exit_code": 1},
        OC.MODEL_UNAVAILABLE,
        id="model-not-found",
    ),
    pytest.param([init(), err(K.BILLING), bad()], {"exit_code": 1}, OC.BILLING_BLOCKED, id="billing"),
    pytest.param([init(), err(K.CONTENT_BLOCKED), bad()], {"exit_code": 1}, OC.POLICY_BLOCK, id="content"),
    # Quota exhaustion (§4.4)
    pytest.param(
        [init(), rl(RateStatus.REJECTED), bad()], {"exit_code": 1}, OC.QUOTA_EXHAUSTED, id="rejected"
    ),
    pytest.param(
        [init(), rl(RateStatus.WARNING, utilization=1.0), bad()],
        {"exit_code": 1},
        OC.QUOTA_EXHAUSTED,
        id="utilization-100",
    ),
    pytest.param([init(), err(K.QUOTA), bad()], {"exit_code": 1}, OC.QUOTA_EXHAUSTED, id="quota-error"),
    pytest.param(
        [init(), err(K.CREDITS_REQUIRED, 429), bad()],
        {"exit_code": 1},
        OC.QUOTA_EXHAUSTED,
        id="credits-required",
    ),
    # Transient refusals and errors (§4.4, §17.6)
    pytest.param([init(), err(K.RATE_LIMIT, 429), bad()], {"exit_code": 1}, OC.TRANSIENT, id="429"),
    pytest.param([init(), err(K.UNKNOWN, 429), bad()], {"exit_code": 1}, OC.TRANSIENT, id="429-status-only"),
    pytest.param([init(), err(K.OVERLOADED, 529), bad()], {"exit_code": 1}, OC.TRANSIENT, id="529"),
    pytest.param([init(), err(K.SERVER, 529), bad()], {"exit_code": 1}, OC.TRANSIENT, id="529-as-server"),
    pytest.param([init(), err(K.SERVER, 500), bad()], {"exit_code": 1}, OC.TRANSIENT, id="5xx"),
    pytest.param([init(), err(K.NETWORK), bad()], {"exit_code": 1}, OC.TRANSIENT, id="network"),
    pytest.param(
        [init(), rl(RateStatus.WARNING, utilization=1.0, using_overage=True), err(K.RATE_LIMIT, 429), bad()],
        {"exit_code": 1},
        OC.TRANSIENT,
        id="429-on-credits",
    ),
    # agy 429 ending (§4.4)
    pytest.param(
        [A_INIT, A_429],
        {"harness": AGY, "exit_code": 3, "agy_quota_remaining": True},
        OC.TRANSIENT,
        id="agy-429-quota-left-first",
    ),
    pytest.param(
        [A_INIT, A_429],
        {"harness": AGY, "exit_code": 3, "agy_quota_remaining": True, "prior_content_blocks_same_card": 1},
        OC.POLICY_BLOCK,
        id="agy-429-quota-left-again",
    ),
    pytest.param(
        [A_INIT, A_429],
        {"harness": AGY, "exit_code": 3, "agy_quota_remaining": True, "prior_content_blocks_same_card": 4},
        OC.POLICY_BLOCK,
        id="agy-429-quota-left-many",
    ),
    pytest.param(
        [A_INIT, A_429],
        {"harness": AGY, "exit_code": 3, "agy_quota_remaining": False},
        OC.QUOTA_EXHAUSTED,
        id="agy-429-no-quota",
    ),
    pytest.param([A_INIT, A_429], {"harness": AGY, "exit_code": 3}, OC.TRANSIENT, id="agy-429-api-route"),
    # Resource endings (§5, §17.3, §17.5)
    pytest.param(
        [init()],
        {"exit_code": None, "shed_by_manager": True, "killed_by_manager": True, "term_signal": SIGKILL},
        OC.RESOURCE_PRESSURE,
        id="shed",
    ),
    pytest.param(
        [init()],
        {"exit_code": None, "term_signal": SIGKILL, "oom_killed": True, "place_under_pressure": True},
        OC.RESOURCE_PRESSURE,
        id="oom-under-pressure",
    ),
    pytest.param(
        [init()],
        {"exit_code": None, "term_signal": SIGKILL, "oom_killed": True},
        OC.RESOURCE_LEAK,
        id="cgroup-oom-no-pressure",
    ),
    pytest.param(
        [init()],
        {"exit_code": None, "term_signal": SIGKILL, "place_under_pressure": True},
        OC.RESOURCE_PRESSURE,
        id="jetsam-sigkill-under-pressure",
    ),
    pytest.param(
        [init()],
        {"exit_code": 137, "place_under_pressure": True},
        OC.RESOURCE_PRESSURE,
        id="exit-137-under-pressure",
    ),
    pytest.param(
        [init()], {"exit_code": None, "term_signal": SIGKILL}, OC.TRANSIENT, id="external-sigkill-no-pressure"
    ),
    # Timeouts (§5, §17.3, §1.5)
    pytest.param(
        [init()],
        {"exit_code": None, "timed_out": True, "killed_by_manager": True},
        OC.TIMEOUT_INFRA,
        id="timeout-0-calls",
    ),
    pytest.param(
        [init(), tool()],
        {
            "exit_code": None,
            "timed_out": True,
            "killed_by_manager": True,
            "tool_calls": 3,
            "pressure_fraction": 0.3,
        },
        OC.TIMEOUT_INFRA,
        id="timeout-pressure-30pct",
    ),
    pytest.param(
        [init(), tool()],
        {
            "exit_code": None,
            "timed_out": True,
            "killed_by_manager": True,
            "tool_calls": 3,
            "pressure_fraction": 0.25,
        },
        OC.TASK_FAIL,
        id="timeout-pressure-25pct-boundary",
    ),
    pytest.param(
        [init(), tool()],
        {
            "exit_code": None,
            "timed_out": True,
            "killed_by_manager": True,
            "tool_calls": 3,
            "pressure_fraction": 0.1,
        },
        OC.TASK_FAIL,
        id="timeout-task",
    ),
    pytest.param(
        [init(), tool()],
        {"exit_code": None, "timed_out": True, "killed_by_manager": True},
        OC.TASK_FAIL,
        id="timeout-counts-tooluse-events",
    ),
    pytest.param(
        [A_INIT, err(K.TIMEOUT, h=AGY, source="stderr")],
        {"harness": AGY, "exit_code": 3},
        OC.TIMEOUT_INFRA,
        id="agy-print-timeout-0-calls",
    ),
    pytest.param(
        [A_INIT, tool(AGY), err(K.TIMEOUT, h=AGY), bad(AGY, "print_timeout")],
        {"harness": AGY, "exit_code": 3, "tool_calls": 5},
        OC.TASK_FAIL,
        id="agy-print-timeout-task",
    ),
    pytest.param(
        [A_INIT, tool(AGY), bad(AGY, "print_timeout")],
        {"harness": AGY, "exit_code": 3},
        OC.TASK_FAIL,
        id="agy-print-timeout-result-only",
    ),
    # Commander and manager stops (§5, §7.3, §12)
    pytest.param(
        [init(), tool()],
        {"exit_code": None, "stopped_by_commander": True, "killed_by_manager": True},
        OC.SUPERSEDED,
        id="commander-healthy",
    ),
    pytest.param(
        [init(), tool()],
        {
            "exit_code": None,
            "stopped_by_commander": True,
            "killed_by_manager": True,
            "commander_rule_hit": True,
        },
        OC.TASK_FAIL,
        id="commander-rule-hit",
    ),
    pytest.param(
        [init(), tool()],
        {"exit_code": None, "killed_by_manager": True, "watchdog_rule_hit": True},
        OC.TASK_FAIL,
        id="watchdog-runaway",
    ),
    pytest.param(
        [init(), tool()],
        {"exit_code": None, "killed_by_manager": True},
        OC.SUPERSEDED,
        id="manager-stop-no-rule",
    ),
    # Runaway caps reported by the CLI (§5)
    pytest.param([init(), bad(subtype="error_max_turns")], {"exit_code": 1}, OC.TASK_FAIL, id="max-turns"),
    pytest.param(
        [init(), bad(subtype="error_max_budget_usd")], {"exit_code": 1}, OC.TASK_FAIL, id="max-budget"
    ),
    # Crashes and fallbacks
    pytest.param(
        [init(), Text(harness=CLAUDE, text="partial")], {"exit_code": 1}, OC.TRANSIENT, id="crash-mid-run"
    ),
    pytest.param([init()], {"exit_code": None, "term_signal": SIGSEGV}, OC.TRANSIENT, id="segfault"),
    pytest.param([init()], {"exit_code": 139}, OC.TRANSIENT, id="exit-139-segfault"),
    pytest.param(
        [init(), err(K.INVALID_REQUEST, 400), bad()],
        {"exit_code": 1},
        OC.TRANSIENT,
        id="invalid-request-fallback",
    ),
    pytest.param(
        [init(), err(K.UNKNOWN), bad()], {"exit_code": 1}, OC.TRANSIENT, id="unknown-error-fallback"
    ),
    pytest.param([init(), bad()], {"exit_code": 1}, OC.TRANSIENT, id="error-result-no-error-event"),
    pytest.param([init(), bad()], {}, OC.TRANSIENT, id="exit0-error-result"),
]


@pytest.mark.parametrize(("events", "kw", "expected"), SINGLE_RULES)
def test_single_rules(events: list[Event], kw: dict[str, Any], expected: Outcome) -> None:
    c = classify(events, facts(**kw), now=NOW)
    assert c.outcome is expected, c.reason
    assert c.reason


# --- priority order with mixed signals ------------------------------------

PRIORITY = [
    # 1. drift beats everything
    pytest.param(
        [init(), err(K.AUTH), bad()],
        {"exit_code": 1, "drift_problems": (Problem(code=pc.CWD_MISMATCH),)},
        OC.HARNESS_DRIFT,
        id="drift>auth",
    ),
    pytest.param(
        [init()],
        {
            "exit_code": None,
            "shed_by_manager": True,
            "killed_by_manager": True,
            "drift_problems": (Problem(code=pc.SETTINGS_CHANGED),),
        },
        OC.HARNESS_DRIFT,
        id="drift>shed",
    ),
    # 2. a HARNESS error comes right after drift problems
    pytest.param([init(), err(K.HARNESS), ok()], {}, OC.HARNESS_DRIFT, id="harness>clean-exit"),
    pytest.param(
        [init(), err(K.HARNESS), err(K.AUTH), bad()], {"exit_code": 1}, OC.HARNESS_DRIFT, id="harness>auth"
    ),
    pytest.param(
        [init(), err(K.HARNESS), rl(RateStatus.REJECTED), bad()],
        {"exit_code": 1},
        OC.HARNESS_DRIFT,
        id="harness>quota",
    ),
    pytest.param(
        [init(), err(K.HARNESS)],
        {"exit_code": None, "shed_by_manager": True, "killed_by_manager": True},
        OC.HARNESS_DRIFT,
        id="harness>shed",
    ),
    pytest.param(
        [init(), tool(), err(K.HARNESS)],
        {"exit_code": None, "timed_out": True, "killed_by_manager": True, "tool_calls": 3},
        OC.HARNESS_DRIFT,
        id="harness>timeout",
    ),
    pytest.param(
        [init(), err(K.HARNESS, source="stderr"), err(K.RATE_LIMIT, 429), bad()],
        {"exit_code": 1},
        OC.HARNESS_DRIFT,
        id="harness>429",
    ),
    pytest.param(
        [A_INIT, A_429, err(K.HARNESS, h=AGY, source="stderr")],
        {"harness": AGY, "exit_code": 3, "agy_quota_remaining": True},
        OC.HARNESS_DRIFT,
        id="harness>agy-429",
    ),
    # 2. a clean finish beats errors the CLI recovered from
    pytest.param([init(), err(K.RATE_LIMIT, 429), ok()], {}, OC.SUCCEEDED, id="success>recovered-429"),
    pytest.param(
        [init(), rl(RateStatus.REJECTED, window="seven_day_fable"), ok()],
        {},
        OC.SUCCEEDED,
        id="success>rejected-window",
    ),
    pytest.param(
        [A_INIT, A_429, ok(AGY, None)],
        {"harness": AGY, "agy_quota_remaining": True},
        OC.SUCCEEDED,
        id="success>agy-429-in-session",
    ),
    pytest.param([init(), ok()], {"timed_out": True}, OC.TIMEOUT_INFRA, id="manager-stop-not-clean"),
    pytest.param([ok()], {"oom_killed": True}, OC.RESOURCE_LEAK, id="oom-not-clean"),
    # 3-7. account evidence order
    pytest.param(
        [init(), rl(RateStatus.REJECTED), err(K.AUTH), bad()],
        {"exit_code": 1},
        OC.AUTH_INVALID,
        id="auth>quota",
    ),
    pytest.param(
        [init(), err(K.MODEL_NOT_FOUND), err(K.AUTH), bad()],
        {"exit_code": 1},
        OC.AUTH_INVALID,
        id="auth>model",
    ),
    pytest.param(
        [init(), err(K.QUOTA), err(K.MODEL_NOT_FOUND), bad()],
        {"exit_code": 1},
        OC.MODEL_UNAVAILABLE,
        id="model>quota",
    ),
    pytest.param(
        [init(), err(K.BILLING), err(K.CREDITS_REQUIRED), bad()],
        {"exit_code": 1},
        OC.QUOTA_EXHAUSTED,
        id="quota>billing",
    ),
    pytest.param(
        [init(), err(K.CONTENT_BLOCKED), err(K.BILLING), bad()],
        {"exit_code": 1},
        OC.BILLING_BLOCKED,
        id="billing>content",
    ),
    pytest.param(
        [init(), err(K.CONTENT_BLOCKED), rl(RateStatus.REJECTED), bad()],
        {"exit_code": 1},
        OC.QUOTA_EXHAUSTED,
        id="quota>content",
    ),
    pytest.param(
        [init(), err(K.RATE_LIMIT, 429), rl(RateStatus.REJECTED), bad()],
        {"exit_code": 1},
        OC.QUOTA_EXHAUSTED,
        id="quota>429",
    ),
    pytest.param(
        [A_INIT, A_429, err(K.QUOTA, h=AGY)],
        {"harness": AGY, "exit_code": 3, "agy_quota_remaining": True},
        OC.QUOTA_EXHAUSTED,
        id="quota-error>agy-quota-left",
    ),
    # account evidence beats manager stops
    pytest.param(
        [init(), tool(), rl(RateStatus.REJECTED)],
        {"exit_code": None, "timed_out": True, "killed_by_manager": True, "tool_calls": 4},
        OC.QUOTA_EXHAUSTED,
        id="quota>timeout",
    ),
    pytest.param(
        [init(), err(K.AUTH)],
        {
            "exit_code": None,
            "stopped_by_commander": True,
            "killed_by_manager": True,
            "commander_rule_hit": True,
        },
        OC.AUTH_INVALID,
        id="auth>commander",
    ),
    pytest.param(
        [init(), err(K.CONTENT_BLOCKED)],
        {"exit_code": None, "shed_by_manager": True, "killed_by_manager": True},
        OC.POLICY_BLOCK,
        id="content>shed",
    ),
    # 8. agy rule before resource endings
    pytest.param(
        [A_INIT, A_429],
        {
            "harness": AGY,
            "exit_code": None,
            "agy_quota_remaining": True,
            "shed_by_manager": True,
            "killed_by_manager": True,
        },
        OC.TRANSIENT,
        id="agy-429>shed",
    ),
    # 9-11. resource endings
    pytest.param(
        [init()],
        {"exit_code": None, "shed_by_manager": True, "killed_by_manager": True, "oom_killed": True},
        OC.RESOURCE_PRESSURE,
        id="shed>oom",
    ),
    pytest.param(
        [init()],
        {
            "exit_code": None,
            "shed_by_manager": True,
            "killed_by_manager": True,
            "timed_out": True,
            "tool_calls": 9,
        },
        OC.RESOURCE_PRESSURE,
        id="shed>timeout",
    ),
    pytest.param(
        [init()],
        {
            "exit_code": None,
            "shed_by_manager": True,
            "killed_by_manager": True,
            "stopped_by_commander": True,
            "commander_rule_hit": True,
        },
        OC.RESOURCE_PRESSURE,
        id="shed>commander",
    ),
    pytest.param(
        [init(), tool()],
        {"exit_code": None, "term_signal": SIGKILL, "oom_killed": True, "timed_out": True, "tool_calls": 9},
        OC.RESOURCE_LEAK,
        id="oom>timeout",
    ),
    pytest.param(
        [init(), tool()],
        {
            "exit_code": None,
            "term_signal": SIGKILL,
            "killed_by_manager": True,
            "place_under_pressure": True,
            "timed_out": True,
            "tool_calls": 2,
        },
        OC.TASK_FAIL,
        id="manager-sigkill-is-not-kernel-kill",
    ),
    # 12-14. timeout before commander before plain manager stop
    pytest.param(
        [init()],
        {
            "exit_code": None,
            "timed_out": True,
            "killed_by_manager": True,
            "stopped_by_commander": True,
            "commander_rule_hit": True,
        },
        OC.TIMEOUT_INFRA,
        id="timeout>commander",
    ),
    pytest.param(
        [init(), tool()],
        {
            "exit_code": None,
            "timed_out": True,
            "killed_by_manager": True,
            "tool_calls": 2,
            "pressure_fraction": 0.0,
        },
        OC.TASK_FAIL,
        id="timeout-task",
    ),
    pytest.param(
        [init(), tool()],
        {
            "exit_code": None,
            "stopped_by_commander": True,
            "killed_by_manager": True,
            "watchdog_rule_hit": True,
        },
        OC.TASK_FAIL,
        id="commander-stop-with-watchdog-hit",
    ),
    pytest.param(
        [init(), tool()],
        {"exit_code": None, "stopped_by_commander": True, "killed_by_manager": True},
        OC.SUPERSEDED,
        id="commander-healthy-not-manager-stop",
    ),
    # manager facts beat vendor transient errors
    pytest.param(
        [init(), tool(), err(K.RATE_LIMIT, 429)],
        {"exit_code": None, "timed_out": True, "killed_by_manager": True, "tool_calls": 2},
        OC.TASK_FAIL,
        id="timeout>429",
    ),
    pytest.param(
        [init(), err(K.SERVER, 500)],
        {"exit_code": None, "stopped_by_commander": True, "killed_by_manager": True},
        OC.SUPERSEDED,
        id="commander>5xx",
    ),
    # 15. runaway cap beats transient errors
    pytest.param(
        [init(), err(K.RATE_LIMIT, 429), bad(subtype="error_max_turns")],
        {"exit_code": 1},
        OC.TASK_FAIL,
        id="max-turns>429",
    ),
    # 16-20. typed errors and kills explain a missing Init
    pytest.param([err(K.RATE_LIMIT, 429)], {"exit_code": 1}, OC.TRANSIENT, id="429>no-init"),
    pytest.param([err(K.NETWORK, source="stderr")], {"exit_code": 1}, OC.TRANSIENT, id="network>no-init"),
    pytest.param([], {"exit_code": None, "term_signal": SIGSEGV}, OC.TRANSIENT, id="signal>no-init"),
    pytest.param(
        [], {"exit_code": None, "killed_by_manager": True}, OC.SUPERSEDED, id="manager-stop>no-init"
    ),
    pytest.param(
        [],
        {"exit_code": None, "shed_by_manager": True, "killed_by_manager": True},
        OC.RESOURCE_PRESSURE,
        id="shed>no-init",
    ),
    pytest.param(
        [],
        {"exit_code": None, "timed_out": True, "killed_by_manager": True},
        OC.TIMEOUT_INFRA,
        id="timeout>no-init",
    ),
    pytest.param(
        [err(K.INVALID_REQUEST, 400)], {"exit_code": 1}, OC.HARNESS_DRIFT, id="no-init>unclassified-error"
    ),
    pytest.param(
        [err(K.SERVER, 500), err(K.RATE_LIMIT, 429)], {"exit_code": 1}, OC.TRANSIENT, id="429-and-5xx"
    ),
]


@pytest.mark.parametrize(("events", "kw", "expected"), PRIORITY)
def test_priority_order(events: list[Event], kw: dict[str, Any], expected: Outcome) -> None:
    c = classify(events, facts(**kw), now=NOW)
    assert c.outcome is expected, c.reason


# --- invariants over every table row --------------------------------------

ALL_ROWS = SINGLE_RULES + PRIORITY


@pytest.mark.parametrize(("events", "kw", "expected"), ALL_ROWS)
def test_invariants(events: list[Event], kw: dict[str, Any], expected: Outcome) -> None:
    c = classify(events, facts(**kw), now=NOW)
    assert c.counts_as_failure == (c.outcome in COUNTS_AS_TASK_FAILURE)
    assert (c.exhausted_until is not None) == (c.outcome is OC.QUOTA_EXHAUSTED)
    if c.limit_window is not None:
        assert c.outcome is OC.QUOTA_EXHAUSTED
    if c.slow_down or c.retry_same_content:
        assert c.outcome is OC.TRANSIENT
    if c.retry_same_content:
        assert kw.get("harness") == AGY


@pytest.mark.parametrize(("events", "kw", "expected"), ALL_ROWS)
def test_deterministic_and_accepts_any_iterable(
    events: list[Event], kw: dict[str, Any], expected: Outcome
) -> None:
    f = facts(**kw)
    a = classify(events, f, now=NOW)
    b = classify(iter(events), f, now=NOW)
    c = classify(tuple(events), f, now=NOW)
    assert a == b == c


# --- details of specific rules --------------------------------------------


@pytest.mark.parametrize(
    ("events", "until", "window"),
    [
        pytest.param(
            [rl(RateStatus.REJECTED, resets_at=LATER, window="seven_day")],
            LATER,
            "seven_day",
            id="resets-at-and-window",
        ),
        pytest.param(
            [rl(RateStatus.REJECTED, window="seven_day_fable", resets_at=LATER)],
            LATER,
            "seven_day_fable",
            id="per-model-window-kept",
        ),
        pytest.param([rl(RateStatus.REJECTED)], NOW + DEFAULT_EXHAUSTION_S, None, id="no-reset-now+1h"),
        pytest.param(
            [rl(RateStatus.REJECTED, resets_at=NOW - 10)],
            NOW + DEFAULT_EXHAUSTION_S,
            None,
            id="past-reset-now+1h",
        ),
        pytest.param(
            [rl(RateStatus.REJECTED, resets_at=NOW)], NOW + DEFAULT_EXHAUSTION_S, None, id="reset-equals-now"
        ),
        pytest.param([err(K.QUOTA)], NOW + DEFAULT_EXHAUSTION_S, None, id="quota-error-no-rate-event"),
        pytest.param(
            [rl(RateStatus.WARNING, resets_at=LATER, utilization=0.95), err(K.QUOTA)],
            NOW + DEFAULT_EXHAUSTION_S,
            None,
            id="warning-reset-not-borrowed",
        ),
        pytest.param(
            [err(K.CREDITS_REQUIRED), rl(RateStatus.REJECTED, resets_at=LATER, window="seven_day")],
            LATER,
            "seven_day",
            id="credits-with-rejected-event",
        ),
        pytest.param(
            [
                rl(RateStatus.REJECTED, resets_at=LATER, window="seven_day"),
                rl(RateStatus.REJECTED, resets_at=LATER + 60, window="seven_day_opus"),
            ],
            LATER + 60,
            "seven_day_opus",
            id="last-rejection-wins",
        ),
        pytest.param(
            [rl(RateStatus.ALLOWED, utilization=1.0, resets_at=LATER, window="five_hour")],
            LATER,
            "five_hour",
            id="utilization-100-with-reset",
        ),
    ],
)
def test_exhaustion_until_and_window(events: list[Event], until: float, window: str | None) -> None:
    c = classify([init(), *events, bad()], facts(exit_code=1), now=NOW)
    assert c.outcome is OC.QUOTA_EXHAUSTED
    assert c.exhausted_until == until
    assert c.limit_window == window
    assert not c.counts_as_failure
    assert not c.slow_down


def test_agy_no_quota_uses_rate_event_from_agy_usage() -> None:
    # The caller may append a RateLimit built from `agy usage` to carry the reset time.
    usage = rl(RateStatus.REJECTED, h=AGY, window="gemini_weekly", resets_at=LATER)
    c = classify([A_INIT, A_429, usage], facts(harness=AGY, exit_code=3, agy_quota_remaining=False), now=NOW)
    assert c.outcome is OC.QUOTA_EXHAUSTED
    assert (c.exhausted_until, c.limit_window) == (LATER, "gemini_weekly")


def test_agy_no_quota_without_reset_defaults_to_one_hour() -> None:
    c = classify([A_INIT, A_429], facts(harness=AGY, exit_code=3, agy_quota_remaining=False), now=NOW)
    assert c.exhausted_until == NOW + DEFAULT_EXHAUSTION_S
    assert c.limit_window is None


@pytest.mark.parametrize(
    ("remaining", "prior", "outcome", "slow", "same"),
    [
        (True, 0, OC.TRANSIENT, True, True),
        (True, 1, OC.POLICY_BLOCK, False, False),
        (False, 0, OC.QUOTA_EXHAUSTED, False, False),
        (False, 3, OC.QUOTA_EXHAUSTED, False, False),
        (None, 0, OC.TRANSIENT, True, False),
        (None, 2, OC.TRANSIENT, True, False),
    ],
)
def test_agy_429_rule_flags(
    remaining: bool | None, prior: int, outcome: Outcome, slow: bool, same: bool
) -> None:
    f = facts(harness=AGY, exit_code=3, agy_quota_remaining=remaining, prior_content_blocks_same_card=prior)
    c = classify([A_INIT, A_429], f, now=NOW)
    assert (c.outcome, c.slow_down, c.retry_same_content) == (outcome, slow, same)


def test_agy_rule_ignored_for_other_harness() -> None:
    f = facts(exit_code=1, agy_quota_remaining=True, prior_content_blocks_same_card=3)
    c = classify([init(), err(K.RATE_LIMIT, 429), bad()], f, now=NOW)
    assert c.outcome is OC.TRANSIENT
    assert c.slow_down and not c.retry_same_content


@pytest.mark.parametrize(
    ("events", "slow"),
    [
        pytest.param([err(K.RATE_LIMIT, 429)], True, id="429"),
        pytest.param([err(K.OVERLOADED, 529)], True, id="529"),
        pytest.param([err(K.SERVER, 529)], True, id="529-server-error"),
        pytest.param([err(K.SERVER, 503)], False, id="503"),
        pytest.param([err(K.NETWORK)], False, id="network"),
        pytest.param(
            [ApiRetry(harness=CLAUDE, http_status=429, error_kind=K.RATE_LIMIT)], False, id="api-retry-429"
        ),
        pytest.param(
            [ApiRetry(harness=CLAUDE, http_status=529, error_kind=K.OVERLOADED)], False, id="api-retry-529"
        ),
        pytest.param([rl(RateStatus.WARNING, utilization=0.95)], False, id="allowed-warning"),
    ],
)
def test_slow_down_only_for_transient_refusals(events: list[Event], slow: bool) -> None:
    c = classify([init(), *events, bad()], facts(exit_code=1), now=NOW)
    assert c.outcome is OC.TRANSIENT
    assert c.slow_down is slow


def test_claude_denials_informational_reason() -> None:
    c = classify([init(), ok(denials=DENIED + DENIED)], facts(), now=NOW)
    assert c.outcome is OC.SUCCEEDED
    assert "2 permission denials" in c.reason


def test_agy_denials_reason_names_denied_actions() -> None:
    c = classify([A_INIT, ok(AGY, None, DENIED)], facts(harness=AGY), now=NOW)
    assert c.outcome is OC.TASK_FAIL and c.counts_as_failure
    assert "denied_actions" in c.reason


def test_resource_leak_not_counted_and_caller_decides() -> None:
    c = classify([init()], facts(exit_code=None, term_signal=SIGKILL, oom_killed=True), now=NOW)
    assert c.outcome is OC.RESOURCE_LEAK
    assert c.counts_as_failure is False
    assert "caller" in c.reason
    # The caller may count a repeat in the same lineage (§17.3).
    repeat = replace(c, counts_as_failure=True)
    assert isinstance(repeat, Classification) and repeat.counts_as_failure


def test_drift_reason_lists_problem_codes() -> None:
    probs = (Problem(code=pc.TOOLS_MISMATCH), Problem(code=pc.MCP_NOT_ALLOWED, detail="x"))
    c = classify([init(), ok()], facts(drift_problems=probs), now=NOW)
    assert "tools_mismatch" in c.reason and "mcp_not_allowed" in c.reason


def test_harness_reason_quotes_the_cli_message() -> None:
    e = Error(harness=CLAUDE, kind=K.HARNESS, source="stderr", message="error: unknown option '--x'")
    c = classify([init(), e, bad()], facts(exit_code=1), now=NOW)
    assert c.outcome is OC.HARNESS_DRIFT and not c.counts_as_failure
    assert "unknown option" in c.reason and not c.slow_down


def test_timeout_reason_says_which_timeout() -> None:
    manager = classify([init()], facts(exit_code=None, timed_out=True, killed_by_manager=True), now=NOW)
    cli = classify([A_INIT, err(K.TIMEOUT, h=AGY)], facts(harness=AGY, exit_code=3), now=NOW)
    assert "manager deadline" in manager.reason
    assert "print timeout" in cli.reason


# --- RunFacts validation and call shape -----------------------------------


@pytest.mark.parametrize(
    "kw",
    [
        {"tool_calls": -1},
        {"prior_content_blocks_same_card": -1},
        {"pressure_fraction": -0.1},
        {"pressure_fraction": float("nan")},
        {"pressure_fraction": float("inf")},
    ],
)
def test_runfacts_rejects_bad_values(kw: dict[str, Any]) -> None:
    with pytest.raises(ValueError):
        facts(**kw)


def test_now_is_keyword_only() -> None:
    with pytest.raises(TypeError):
        classify([init(), ok()], facts(), NOW)  # type: ignore[misc]


def test_runfacts_defaults_are_not_success() -> None:
    # Forgetting exit_code must never read as a clean finish.
    c = classify([init(), ok()], RunFacts(harness=CLAUDE), now=NOW)
    assert c.outcome is not OC.SUCCEEDED


# --------------------------------------------------------------------------- forced update (§4.7)


def test_a_vendor_forced_update_is_transient_and_flagged_not_drift() -> None:
    """The CLI says the vendor wants a newer version: not drift (an older copy cannot help),
    not counted; ``cli_upgrade`` tells the manager to follow a newer CLI."""
    err = Error(
        harness=CLAUDE,
        kind=ErrorKind.UPGRADE_REQUIRED,
        source="stderr",
        message="Claude Code 2.1.337 is no longer supported. Please update to continue.",
    )
    c = classify([err], facts(exit_code=1), now=NOW)
    assert c.outcome is Outcome.TRANSIENT and c.cli_upgrade and not c.counts_as_failure
    assert "asks for an update" in c.reason
    # Drift found by the init check still wins (the CLI got far enough to start).
    drift = classify([err], facts(exit_code=1, drift_problems=(Problem(code=pc.SETTINGS_CHANGED),)), now=NOW)
    assert drift.outcome is Outcome.HARNESS_DRIFT and not drift.cli_upgrade
    assert not classify([], facts(exit_code=1), now=NOW).cli_upgrade


def test_a_finished_run_with_an_update_line_on_stderr_stays_a_success() -> None:
    """safety-2 / behaviour-1: a clean finish wins over an update line (the module rule: an
    error the CLI recovered from never throws finished work away). Only a run without an
    ok result is a forced update."""
    line = Error(
        harness=CLAUDE,
        kind=ErrorKind.UPGRADE_REQUIRED,
        source="stderr",
        message="Claude Code 2.1.337 is no longer supported. Please update to continue.",
    )
    done = classify([init(), line, ok()], facts(exit_code=0), now=NOW)
    assert done.outcome is Outcome.SUCCEEDED and not done.cli_upgrade
    failed = classify([init(), line, bad()], facts(exit_code=1), now=NOW)
    assert failed.outcome is Outcome.TRANSIENT and failed.cli_upgrade
    stopped = classify([init(), line], facts(exit_code=None, killed_by_manager=True), now=NOW)
    assert not stopped.cli_upgrade


@pytest.mark.parametrize(
    ("ending", "codes"),
    [
        ((Problem(code=pc.PERMISSION_MODE_MISMATCH),), (pc.PERMISSION_MODE_MISMATCH,)),
        (
            (Problem(code=pc.INIT_TIMEOUT), Problem(code=pc.SETTINGS_CHANGED)),
            (pc.INIT_TIMEOUT, pc.SETTINGS_CHANGED),
        ),
    ],
)
def test_drift_names_its_signal_codes(ending: tuple[Problem, ...], codes: tuple[str, ...]) -> None:
    """safety-1: the manager tells a drift that points at the CLI version (an init event that
    contradicts the launch, the CLI refusing it) from one the Mac or the run may cause."""
    c = classify([init()], facts(exit_code=1, drift_problems=ending), now=NOW)
    assert c.outcome is Outcome.HARNESS_DRIFT and c.drift_codes == codes
    refused = classify([err(ErrorKind.HARNESS)], facts(exit_code=1), now=NOW)
    assert refused.outcome is Outcome.HARNESS_DRIFT and refused.drift_codes == (DRIFT_CLI_REFUSED,)
    no_init = classify([], facts(exit_code=1), now=NOW)
    assert no_init.outcome is Outcome.HARNESS_DRIFT and no_init.drift_codes == (DRIFT_NO_INIT,)
    assert classify([init(), ok()], facts(exit_code=0), now=NOW).drift_codes == ()
