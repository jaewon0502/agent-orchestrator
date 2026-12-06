"""RunResult -> classify.RunFacts (DESIGN §5, §7.3, §17.3).

``orch.proc.run`` reports what happened to one worker process; ``orch.classify``
needs the manager's facts about it. This module is the one mapping between the
two, so every caller (P0 checks now, the manager later) reads a run the same way.

Mapping (RunResult -> RunFacts):

- ``exit_code``, ``term_signal``, ``tool_calls``, ``killed_by_manager``,
  ``timed_out``: copied.
- ``problems``: on a spawned run every Problem is drift (init check, init
  timeout with output, settings changed; §5 "설정 불일치", §7.2). A run that was
  never spawned (launch files, precheck, spawn failure) has no attempt outcome
  and raises :class:`NotSpawnedError` (orch.problem_codes ``HARNESS_DRIFT`` note).
- ``stop_reason``: ``MAX_TOOL_CALLS`` is the manager's own turn cap, a fixed
  watchdog rule (§7.2, §7.3), so ``watchdog_rule_hit``. ``INIT_TIMEOUT`` with no
  stdout at all (no ``init_timeout`` Problem) is a silent hang: read as the
  manager's timeout with 0 tool calls (§5 timeout_infra), not as drift.
- Termination leftovers (group members killed after the leader exited, a group
  that would not empty, a pipe held open) are not RunFacts fields: proc leaves
  resource_leak to the caller (§5). :func:`leak_signals` reports them.

Facts the run cannot know (place pressure, OOM records, commander stops, the
`agy usage` answer) are keyword arguments.
"""

from __future__ import annotations

from collections.abc import Iterable
from dataclasses import dataclass

from orch import problem_codes as pc
from orch.adapters import agy as agy_adapter
from orch.classify import Classification, RunFacts, classify
from orch.proc import RunResult, StopReason
from orch.types import Error, Event, Result

#: Stop reasons that mean nothing was spawned.
NOT_SPAWNED = frozenset({StopReason.LAUNCH_FILES, StopReason.PRECHECK, StopReason.SPAWN_FAILED})


class NotSpawnedError(ValueError):
    """The run never started a process, so it has no attempt outcome (§5)."""


@dataclass(frozen=True, kw_only=True)
class LeakSignals:
    """Termination leftovers of one run: resource_leak candidates for the caller (§5)."""

    #: Group members were still alive after the run and got SIGKILL.
    leftovers_killed: bool = False
    #: The group still had members after the final SIGKILL.
    group_not_empty: bool = False
    #: stdout stayed open after the group was gone (a process left the group).
    pipe_leak: bool = False

    @property
    def any(self) -> bool:
        return self.leftovers_killed or self.group_not_empty or self.pipe_leak


def run_facts(
    result: RunResult,
    *,
    harness: str,
    pressure_fraction: float = 0.0,
    place_under_pressure: bool = False,
    oom_killed: bool = False,
    shed_by_manager: bool = False,
    stopped_by_commander: bool = False,
    commander_rule_hit: bool = False,
    watchdog_rule_hit: bool = False,
    agy_quota_remaining: bool | None = None,
    prior_content_blocks_same_card: int = 0,
    expects_init: bool = True,
) -> RunFacts:
    """Facts for ``classify`` from one finished ``proc.run`` (see the module docstring)."""
    if not result.spawned or result.stop_reason in NOT_SPAWNED:
        reason = result.stop_reason.value if result.stop_reason is not None else "not spawned"
        codes = ", ".join(p.code for p in result.problems) or "none"
        raise NotSpawnedError(f"no attempt outcome: stopped at {reason} before spawn ({codes})")
    drift = tuple(result.problems)
    silent_init_hang = result.stop_reason is StopReason.INIT_TIMEOUT and not any(
        p.code == pc.INIT_TIMEOUT for p in drift
    )
    return RunFacts(
        harness=harness,
        exit_code=result.exit_code,
        term_signal=result.term_signal,
        killed_by_manager=result.killed_by_manager,
        timed_out=result.timed_out or silent_init_hang,
        shed_by_manager=shed_by_manager,
        stopped_by_commander=stopped_by_commander,
        commander_rule_hit=commander_rule_hit,
        watchdog_rule_hit=watchdog_rule_hit or result.stop_reason is StopReason.MAX_TOOL_CALLS,
        tool_calls=result.tool_calls,
        pressure_fraction=pressure_fraction,
        oom_killed=oom_killed,
        place_under_pressure=place_under_pressure,
        drift_problems=drift,
        expects_init=expects_init,
        agy_quota_remaining=agy_quota_remaining,
        prior_content_blocks_same_card=prior_content_blocks_same_card,
    )


def leak_signals(result: RunResult) -> LeakSignals:
    term = result.termination
    return LeakSignals(
        leftovers_killed=bool(term is not None and term.leftovers_killed),
        group_not_empty=bool(term is not None and not term.group_empty),
        pipe_leak=result.pipe_leak,
    )


def exit_events(harness: str, events: Iterable[Event], exit_code: int | None) -> list[Event]:
    """Events implied by the exit code alone. Only agy has them (agy.exit_code_events).

    A stderr Error (AGY_ERROR, print timeout line, sandbox fallback, not logged in)
    already explains a non-zero exit.
    """
    if harness != agy_adapter.HARNESS or exit_code is None:
        return []
    evs = list(events)
    saw_result = any(isinstance(e, Result) for e in evs)
    saw_stderr_error = any(isinstance(e, Error) and e.source == "stderr" for e in evs)
    return agy_adapter.exit_code_events(exit_code, saw_result, saw_agy_error=saw_stderr_error)


def events_for_classify(result: RunResult, harness: str) -> list[Event]:
    """``result.events`` plus the exit-code events (§5)."""
    return [*result.events, *exit_events(harness, result.events, result.exit_code)]


def classify_run(result: RunResult, *, harness: str, now: float, **facts_kw: object) -> Classification:
    """``classify`` for one spawned run, with :func:`run_facts` and the exit-code events."""
    facts = run_facts(result, harness=harness, **facts_kw)  # type: ignore[arg-type]
    return classify(events_for_classify(result, harness), facts, now=now)
