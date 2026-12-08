"""Attempt outcome classification (DESIGN §5, §4.4, §17.3, §17.5, §17.6).

Pure functions, no I/O. ``classify`` turns the normalized events of one
attempt plus the facts the manager observed into exactly one Outcome (§5).
The rules are checked in this fixed order and the first match wins:

 1. drift problems                              -> harness_drift (§5, §7.2)
 1b. Error UPGRADE_REQUIRED in a run without an ok result and not stopped by the
    manager                                     -> transient + cli_upgrade (§4.7)
 2. Error HARNESS (the CLI refused or misapplied the launch: rejected flag,
    settings not in effect, startup failure)    -> harness_drift (§5)
 3. clean exit (exit 0 by itself, no manager stop, no kill):
      missing Init                              -> harness_drift
      agy result with denied_actions            -> task_fail (§1.9)
      final Result ok                           -> succeeded (Claude permission_denials: informational)
 4. Error AUTH                                  -> auth_invalid
 5. Error MODEL_NOT_FOUND                       -> model_unavailable
 6. exhaustion evidence                         -> quota_exhausted (§4.4)
 7. Error BILLING                               -> billing_blocked
 8. Error CONTENT_BLOCKED                       -> policy_block
 9. agy 429 ending with `agy usage` known       -> quota_exhausted | transient + same content | policy_block
10. shed by the manager                         -> resource_pressure (§17.5)
11. OOM kill                                    -> resource_pressure under place pressure, else resource_leak
12. SIGKILL not sent by the manager, pressure   -> resource_pressure (§5)
13. timeout (manager deadline, agy print_timeout) -> timeout_infra | task_fail (§5, §17.3)
14. commander stop                              -> task_fail if a fixed rule was hit, else superseded (§5)
                                                   (commander_rule_hit or watchdog_rule_hit)
15. other manager stop                          -> task_fail if a watchdog rule fired, else superseded
16. Result error_max_turns / error_max_budget_usd -> task_fail (runaway stop, §5)
17. 429 without exhaustion, 529                 -> transient + slow_down (§4.4, §17.6)
18. Error SERVER / NETWORK                      -> transient
19. other signal not sent by the manager        -> transient (crash)
20. missing Init                                -> harness_drift
21. exit 0 without a Result                     -> harness_drift (expected event missing)
22. anything else                               -> transient (crash mid-run or unclassified error)

Why this order:
- Drift first: when the harness is not the tested one, no other signal is trusted.
  A HARNESS error is the CLI saying so itself, so it ranks with the drift problems:
  a run whose settings were not in effect is not trusted even when it finished.
- A clean finish next: the turn is done, so errors the CLI recovered from must
  not throw finished work away.
- Account evidence (auth, model, quota, billing, content) before manager stops:
  the stop is a consequence, and the router needs the evidence (§4.4).
- Manager facts before vendor transient errors: the manager knows why it stopped.
- Missing Init late: a typed error, a kill or a manager stop explains a run
  that never reached Init, and those are not CLI drift.
"""

from __future__ import annotations

import math
import signal
from collections.abc import Iterable
from dataclasses import dataclass, replace

from orch.types import (
    COUNTS_AS_TASK_FAILURE,
    Error,
    ErrorKind,
    Event,
    Init,
    Outcome,
    Problem,
    RateLimit,
    RateStatus,
    Result,
    ToolUse,
)

#: Harness name of the Antigravity CLI. Its 429 ending has its own rule (§4.4).
AGY = "agy"
#: A timeout is infra when the place was under pressure for more than this share (§5, §17.3).
TIMEOUT_PRESSURE_SHARE = 0.25
#: No usable reset time on an exhaustion: now + 1 hour (§4.4).
DEFAULT_EXHAUSTION_S = 3600.0
#: Result subtypes that mean the CLI stopped a runaway loop by itself (§5 "폭주 정지").
RUNAWAY_SUBTYPES = frozenset({"error_max_turns", "error_max_budget_usd"})
#: agy ``finished_reason`` when ``--print-timeout`` cut the turn (§1.5).
PRINT_TIMEOUT = "print_timeout"
#: ``Classification.drift_codes`` of a drift that is not a drift problem code: the CLI
#: refused or misapplied the launch itself (rule 2), no init event (rules 3 and 20), exit
#: 0 without a result (rule 21). orch.cliver tells from them whether the CLI version is
#: to blame (``cliver.VERSION_DRIFT_CODES``).
DRIFT_CLI_REFUSED = "cli_refused_launch"
DRIFT_NO_INIT = "init_missing"
DRIFT_NO_RESULT = "result_missing"

_SIGKILL = int(signal.SIGKILL)
_OK_SUBTYPES = frozenset({"success"})
_EXHAUSTION_KINDS = frozenset({ErrorKind.QUOTA, ErrorKind.CREDITS_REQUIRED})


@dataclass(frozen=True, kw_only=True)
class RunFacts:
    """What the manager observed about one attempt, besides its events."""

    harness: str
    exit_code: int | None = None  # None: no exit status recorded
    term_signal: int | None = None  # signal that ended the process, if any
    #: The manager sent the signal that ended the process (§7.3 SIGINT -> SIGTERM -> SIGKILL).
    killed_by_manager: bool = False
    timed_out: bool = False  # the manager's deadline stop was sent (§7.3)
    shed_by_manager: bool = False  # §17.5
    stopped_by_commander: bool = False  # §5, §16
    #: A fixed rule was already hit when the commander stopped it (§5).
    commander_rule_hit: bool = False
    #: The manager itself stopped the run on a fixed watchdog rule: stall, repeated
    #: call, tool call without result, turn cap, repeated error (§7.3, §12 runaway stop).
    watchdog_rule_hit: bool = False
    tool_calls: int = 0
    #: Share of attempt time the place was under memory pressure or CPU overload (§17.3).
    pressure_fraction: float = 0.0
    oom_killed: bool = False  # kernel or cgroup OOM record for this process
    #: The whole place (host or VM) was under memory pressure when the process died.
    place_under_pressure: bool = False
    drift_problems: tuple[Problem, ...] = ()
    #: False only for a harness whose adapter emits no Init event.
    expects_init: bool = True
    #: From `agy usage` after a 429 ending. None: not queried or not available (API route).
    agy_quota_remaining: bool | None = None
    #: Earlier attempts on the same card that ended as agy 429 with quota left (§4.4).
    prior_content_blocks_same_card: int = 0

    def __post_init__(self) -> None:
        if self.tool_calls < 0:
            raise ValueError("tool_calls must be >= 0")
        if self.prior_content_blocks_same_card < 0:
            raise ValueError("prior_content_blocks_same_card must be >= 0")
        if not math.isfinite(self.pressure_fraction) or self.pressure_fraction < 0:
            raise ValueError("pressure_fraction must be a finite number >= 0")


@dataclass(frozen=True, kw_only=True)
class Classification:
    outcome: Outcome
    reason: str
    #: Counts toward the three-in-a-row rule (§5). False for resource_leak here:
    #: the caller decides a repeat in the same lineage (§17.3).
    counts_as_failure: bool
    exhausted_until: float | None = None  # epoch seconds; set only for quota_exhausted
    #: Provider window the exhaustion applies to, e.g. "seven_day_fable" (§4.4).
    #: None: no window reported, the router applies it to the whole limit bundle.
    limit_window: str | None = None
    #: A transient refusal for AIMD rate control (§17.6).
    slow_down: bool = False
    #: Resend the same content once (agy first-time 429 with quota left, §4.4).
    retry_same_content: bool = False
    #: The CLI refused to run because the vendor wants a newer version (§4.7): the
    #: manager turns that CLI's offerings off and follows a newer CLI on PATH.
    cli_upgrade: bool = False
    #: harness_drift only: what showed it (drift problem codes, or ``DRIFT_*`` above).
    drift_codes: tuple[str, ...] = ()


def _make(
    outcome: Outcome,
    reason: str,
    *,
    exhausted_until: float | None = None,
    limit_window: str | None = None,
    slow_down: bool = False,
    retry_same_content: bool = False,
    cli_upgrade: bool = False,
    drift_codes: tuple[str, ...] = (),
) -> Classification:
    # resource_leak is not in COUNTS_AS_TASK_FAILURE, so it is False here as §17.3 asks.
    return Classification(
        outcome=outcome,
        reason=reason,
        counts_as_failure=outcome in COUNTS_AS_TASK_FAILURE,
        exhausted_until=exhausted_until,
        limit_window=limit_window,
        slow_down=slow_down,
        retry_same_content=retry_same_content,
        cli_upgrade=cli_upgrade,
        drift_codes=drift_codes,
    )


def _is_exhausting(rl: RateLimit) -> bool:
    """A rejected window, or 100% use not covered by usage credits (§1.6, §4.4)."""
    if rl.status is RateStatus.REJECTED:
        return True
    # With credits on, the CLI keeps going at 100% without a rejection (§1.6).
    # P0-CONFIRM: whether utilization >= 1.0 arrives with isUsingOverage in -p.
    return rl.utilization is not None and rl.utilization >= 1.0 and rl.using_overage is not True


def _exhaustion(events: tuple[Event, ...]) -> tuple[bool, RateLimit | None]:
    """(exhausted, last exhausting RateLimit). The last one rejected the final request."""
    last: RateLimit | None = None
    found = False
    for e in events:
        if isinstance(e, RateLimit) and _is_exhausting(e):
            last, found = e, True
        elif isinstance(e, Error) and e.kind in _EXHAUSTION_KINDS:
            found = True
    return found, last


def _is_429(e: Error) -> bool:
    return e.kind is ErrorKind.RATE_LIMIT or (e.http_status == 429 and e.kind not in _EXHAUSTION_KINDS)


def _is_529(e: Error) -> bool:
    # Claude reports a 529 that ends the turn as server_error (SDK docs), so check the status too.
    return e.kind is ErrorKind.OVERLOADED or e.http_status == 529


def _quota(now: float, rl: RateLimit | None, why: str) -> Classification:
    resets = rl.resets_at if rl is not None else None
    # A reset time not in the future is treated as missing (§4.4: now + 1 hour).
    until = resets if resets is not None and resets > now else now + DEFAULT_EXHAUSTION_S
    window = rl.window if rl is not None else None
    where = f" window {window}" if window else ""
    return _make(
        Outcome.QUOTA_EXHAUSTED,
        f"{why}{where}; exhausted until {until:.0f} (§4.4)",
        exhausted_until=until,
        limit_window=window,
    )


def _effective_signal(f: RunFacts) -> int | None:
    if f.term_signal is not None:
        return f.term_signal
    # A wrapper (shell, container) reports death by signal N as exit 128+N.
    if f.exit_code is not None and 128 < f.exit_code < 160:
        return f.exit_code - 128
    return None


def _result_ok(r: Result) -> bool:
    # agy omits finished_reason on a normal finish; Claude says "success".
    return not r.is_error and (r.subtype is None or r.subtype in _OK_SUBTYPES)


def classify(events: Iterable[Event], facts: RunFacts, *, now: float) -> Classification:
    """Classify one finished attempt. Deterministic; see the module docstring for the order."""
    evs = tuple(events)
    errors = [e for e in evs if isinstance(e, Error)]
    kinds = {e.kind for e in errors}
    results = [e for e in evs if isinstance(e, Result)]
    final = results[-1] if results else None
    init_missing = facts.expects_init and not any(isinstance(e, Init) for e in evs)
    sig = _effective_signal(facts)
    is_agy = facts.harness == AGY
    manager_stopped = (
        facts.killed_by_manager or facts.timed_out or facts.shed_by_manager or facts.stopped_by_commander
    )

    # 1. Drift: other signals are untrusted (§5, §7.2).
    if facts.drift_problems:
        found = tuple(p.code for p in facts.drift_problems)
        return _make(Outcome.HARNESS_DRIFT, f"harness drift: {', '.join(found)} (§5)", drift_codes=found)

    # 1b. The vendor no longer accepts this CLI version (§4.7). Not drift: an older copy
    # cannot help. Not counted; the manager follows a newer CLI or asks for an update.
    # Only for a run that did not finish: an ok result wins (a notice on stderr of a run
    # that worked must not stop the harness), and so does a stop by the manager.
    upgrade = [e for e in errors if e.kind is ErrorKind.UPGRADE_REQUIRED]
    if upgrade and not manager_stopped and not (final is not None and _result_ok(final)):
        first = upgrade[0].message[:200] or upgrade[0].source
        return _make(Outcome.TRANSIENT, f"the CLI asks for an update: {first} (§4.7)", cli_upgrade=True)

    # 2. The CLI itself refused or misapplied the launch (§5 "플래그 거부, 설정 불일치").
    harness_errors = [e for e in errors if e.kind is ErrorKind.HARNESS]
    if harness_errors:
        first = harness_errors[0].message[:200] or harness_errors[0].source
        return _make(
            Outcome.HARNESS_DRIFT,
            f"the CLI refused or misapplied the launch: {first} (§5)",
            drift_codes=(DRIFT_CLI_REFUSED,),
        )

    # 3. Clean exit.
    if facts.exit_code == 0 and sig is None and not manager_stopped and not facts.oom_killed:
        if init_missing:
            return _make(
                Outcome.HARNESS_DRIFT,
                "exit 0 without an init event: expected event missing (§5)",
                drift_codes=(DRIFT_NO_INIT,),
            )
        if is_agy and final is not None and final.denials:
            return _make(
                Outcome.TASK_FAIL,
                f"denied_actions: {len(final.denials)} refused actions; agy exit 0 is not completion (§1.9)",
            )
        if final is not None and _result_ok(final):
            note = f"; {len(final.denials)} permission denials (informational)" if final.denials else ""
            return _make(Outcome.SUCCEEDED, f"exit 0 with an ok result{note}")

    # 4-8. Account and content evidence from the CLI's own error events (§4.4, §5).
    if ErrorKind.AUTH in kinds:
        return _make(Outcome.AUTH_INVALID, "auth error from the CLI (§5)")
    if ErrorKind.MODEL_NOT_FOUND in kinds:
        return _make(Outcome.MODEL_UNAVAILABLE, "model not found or not available (§5)")
    exhausted, rl = _exhaustion(evs)
    if exhausted:
        return _quota(now, rl, "limit exhausted")
    # P0-CONFIRM: whether billing_error and credits_required arrive together; quota wins
    # above because it carries a reset time, billing_blocked has none.
    if ErrorKind.BILLING in kinds:
        return _make(Outcome.BILLING_BLOCKED, "billing error (§5)")
    if ErrorKind.CONTENT_BLOCKED in kinds:
        return _make(Outcome.POLICY_BLOCK, "provider refused the content (§5)")

    saw_429 = any(_is_429(e) for e in errors)
    saw_529 = any(_is_529(e) for e in errors)

    # 9. agy turn ended on 429 and `agy usage` answered (§4.4).
    # P0-CONFIRM: exact AGY_ERROR shape of a quota 429 vs a content 429 (public issue only).
    if is_agy and saw_429 and facts.agy_quota_remaining is not None:
        if not facts.agy_quota_remaining:
            return _quota(now, None, "agy 429 ending and `agy usage` shows no quota left")
        if facts.prior_content_blocks_same_card >= 1:
            return _make(
                Outcome.POLICY_BLOCK,
                "agy 429 with quota left, again on the same card: content block (§4.4, §5)",
            )
        return _make(
            Outcome.TRANSIENT,
            "agy 429 with quota left, first time on this card: resend the same content once (§4.4)",
            slow_down=True,
            retry_same_content=True,
        )

    # 10-12. Resource endings (§5, §17.3, §17.5).
    if facts.shed_by_manager:
        return _make(Outcome.RESOURCE_PRESSURE, "shed by the manager under memory pressure (§17.5)")
    if facts.oom_killed:
        if facts.place_under_pressure:
            return _make(Outcome.RESOURCE_PRESSURE, "OOM kill while the place was under pressure (§5)")
        return _make(
            Outcome.RESOURCE_LEAK,
            "OOM kill inside the worker's cgroup without place pressure: not counted here; "
            "the caller raises the expected peak and decides a repeat in the same lineage (§17.3)",
        )
    if sig == _SIGKILL and not facts.killed_by_manager and facts.place_under_pressure:
        return _make(Outcome.RESOURCE_PRESSURE, "SIGKILL not sent by the manager while under pressure (§5)")

    # 13. Timeouts: the manager's deadline or agy --print-timeout (§1.5, §5, §17.3).
    cli_timeout = ErrorKind.TIMEOUT in kinds or (final is not None and final.subtype == PRINT_TIMEOUT)
    if facts.timed_out or cli_timeout:
        which = "manager deadline" if facts.timed_out else "CLI print timeout"
        calls = max(facts.tool_calls, sum(isinstance(e, ToolUse) for e in evs))
        share = facts.pressure_fraction
        if calls == 0:
            return _make(Outcome.TIMEOUT_INFRA, f"{which} with 0 tool calls (§5)")
        if share > TIMEOUT_PRESSURE_SHARE:
            return _make(
                Outcome.TIMEOUT_INFRA,
                f"{which}; place under pressure or CPU overload for {share:.0%} of the attempt (§5, §17.3)",
            )
        return _make(
            Outcome.TASK_FAIL, f"{which} after {calls} tool calls, pressure {share:.0%}: task-caused (§5)"
        )

    # 14-15. Stops decided by the commander or the manager, judged by observed facts (§5).
    if facts.stopped_by_commander:
        # Observed facts decide, not who sent the stop: a fired watchdog rule counts too (§5).
        if facts.commander_rule_hit or facts.watchdog_rule_hit:
            return _make(Outcome.TASK_FAIL, "stopped by the commander after a fixed rule was hit (§5)")
        return _make(Outcome.SUPERSEDED, "stopped by the commander with no failure signal (§5)")
    if facts.killed_by_manager:
        if facts.watchdog_rule_hit:
            return _make(Outcome.TASK_FAIL, "stopped by a fixed watchdog rule: runaway stop (§7.3, §12)")
        return _make(Outcome.SUPERSEDED, "stopped by the manager without a fixed-rule hit (e.g. orch stop)")

    # 16. The CLI stopped its own runaway loop.
    if final is not None and final.subtype in RUNAWAY_SUBTYPES:
        return _make(Outcome.TASK_FAIL, f"result {final.subtype}: runaway stop (§5)")

    # 17-18. Vendor transient errors (§4.4, §17.6).
    if saw_429 or saw_529:
        code = "429" if saw_429 else "529"
        return _make(
            Outcome.TRANSIENT, f"{code} without exhaustion evidence: transient refusal (§4.4)", slow_down=True
        )
    if kinds & {ErrorKind.SERVER, ErrorKind.NETWORK}:
        return _make(Outcome.TRANSIENT, "server or network error (§5)")

    # 19. Killed from outside without pressure, or crashed on a signal.
    if sig is not None and not facts.killed_by_manager:
        return _make(Outcome.TRANSIENT, f"ended by signal {sig} not sent by the manager")

    # 20-21. Expected events missing.
    if init_missing:
        return _make(
            Outcome.HARNESS_DRIFT, "no init event: expected event missing (§5)", drift_codes=(DRIFT_NO_INIT,)
        )
    if final is None and facts.exit_code == 0:
        return _make(
            Outcome.HARNESS_DRIFT,
            "exit 0 without a result event: expected event missing (§5)",
            drift_codes=(DRIFT_NO_RESULT,),
        )

    # 22. Fallback.
    if final is None and not errors:
        return _make(Outcome.TRANSIENT, f"ended mid-run without a result or error (exit {facts.exit_code})")
    # P0-CONFIRM: INVALID_REQUEST, UNKNOWN and unexplained error results default to transient
    # until recorded fixtures show which of them are drift or task-caused. Known drift
    # signals (rejected flags, settings not in effect, startup refusals) already arrive
    # as ErrorKind.HARNESS (rule 2).
    shown = ", ".join(sorted(k.value for k in kinds)) or "none"
    res = "none" if final is None else ("ok" if _result_ok(final) else f"error {final.subtype}")
    return _make(
        Outcome.TRANSIENT,
        f"unclassified ending (exit {facts.exit_code}, result {res}, error kinds: {shown})",
    )


def agy_usage_needed(events: Iterable[Event], facts: RunFacts, *, now: float) -> bool:
    """Rule 9 decides this run once `agy usage` answers (§4.4, DN-12): an agy run that
    ended on a 429 which rules 1-8 do not classify, with ``agy_quota_remaining`` not known
    yet. The caller then runs the free ``agy usage`` once and classifies again with
    ``agy_quota_remaining`` and ``prior_content_blocks_same_card`` filled in.

    Only rule 9 sets ``retry_same_content``, so a classification with "quota left, first
    time" tells whether rule 9 would be reached.
    """
    if facts.harness != AGY or facts.agy_quota_remaining is not None:
        return False
    known = replace(facts, agy_quota_remaining=True, prior_content_blocks_same_card=0)
    return classify(events, known, now=now).retry_same_content
