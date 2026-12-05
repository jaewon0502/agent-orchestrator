"""orch.dev.facts: RunResult -> RunFacts (DESIGN §5, §7.3)."""

import signal

import pytest

from orch import problem_codes as pc
from orch.dev import facts
from orch.proc import RunResult, StopReason, Termination
from orch.types import Error, ErrorKind, Init, Outcome, Problem, Result

NOW = 1_800_000_000.0


def spawned(**kw) -> RunResult:
    kw.setdefault("pid", 4321)
    kw.setdefault("pgid", 4321)
    return RunResult(**kw)


def term(**kw) -> Termination:
    base = dict(started_at=0.0, finished_at=1.0, steps=(), ended_by="exited", returncode=0)
    base.update(leftovers_killed=False, group_empty=True)
    base.update(kw)
    return Termination(**base)


@pytest.mark.parametrize("reason", [StopReason.LAUNCH_FILES, StopReason.PRECHECK, StopReason.SPAWN_FAILED])
def test_not_spawned_has_no_outcome(reason):
    r = RunResult(stop_reason=reason, problems=[Problem(code=pc.FORBIDDEN_FLAG, detail="--x")])
    with pytest.raises(facts.NotSpawnedError, match="forbidden_flag"):
        facts.run_facts(r, harness="claude")


def test_plain_fields_are_copied():
    r = spawned(
        exit_code=None,
        term_signal=int(signal.SIGTERM),
        killed_by_manager=True,
        timed_out=True,
        stop_reason=StopReason.DEADLINE,
        tool_calls=7,
    )
    f = facts.run_facts(r, harness="agy", pressure_fraction=0.4, oom_killed=True, agy_quota_remaining=False)
    assert (f.harness, f.exit_code, f.term_signal, f.tool_calls) == ("agy", None, int(signal.SIGTERM), 7)
    assert f.killed_by_manager and f.timed_out and f.oom_killed
    assert f.pressure_fraction == 0.4 and f.agy_quota_remaining is False
    assert f.drift_problems == () and not f.watchdog_rule_hit


def test_every_problem_of_a_spawned_run_is_drift():
    probs = [Problem(code=pc.SETTINGS_CHANGED, detail="x"), Problem(code=pc.PERMISSION_MODE_MISMATCH)]
    f = facts.run_facts(spawned(exit_code=0, problems=probs), harness="claude")
    assert [p.code for p in f.drift_problems] == [pc.SETTINGS_CHANGED, pc.PERMISSION_MODE_MISMATCH]


def test_max_tool_calls_is_a_watchdog_stop():
    r = spawned(stop_reason=StopReason.MAX_TOOL_CALLS, killed_by_manager=True, tool_calls=21)
    assert facts.run_facts(r, harness="claude").watchdog_rule_hit


def test_silent_init_hang_reads_as_timeout_but_output_without_init_is_drift():
    silent = spawned(stop_reason=StopReason.INIT_TIMEOUT, killed_by_manager=True)
    f = facts.run_facts(silent, harness="claude")
    assert f.timed_out and f.drift_problems == ()
    noisy = spawned(
        stop_reason=StopReason.INIT_TIMEOUT,
        killed_by_manager=True,
        problems=[Problem(code=pc.INIT_TIMEOUT, detail="lines but no init")],
    )
    f2 = facts.run_facts(noisy, harness="claude")
    assert not f2.timed_out and [p.code for p in f2.drift_problems] == [pc.INIT_TIMEOUT]


def test_silent_init_hang_classifies_as_timeout_infra():
    r = spawned(stop_reason=StopReason.INIT_TIMEOUT, killed_by_manager=True, term_signal=int(signal.SIGTERM))
    assert facts.classify_run(r, harness="claude", now=NOW).outcome is Outcome.TIMEOUT_INFRA


def test_leak_signals():
    assert not facts.leak_signals(spawned(exit_code=0)).any
    s = facts.leak_signals(spawned(exit_code=0, termination=term(leftovers_killed=True), pipe_leak=True))
    assert s.leftovers_killed and s.pipe_leak and not s.group_not_empty and s.any
    assert facts.leak_signals(spawned(termination=term(group_empty=False))).group_not_empty


def test_exit_events_only_for_agy():
    assert facts.exit_events("claude", [], 3) == []
    assert facts.exit_events("agy", [], None) == []
    (ev,) = facts.exit_events("agy", [], 2)
    assert isinstance(ev, Error) and ev.kind is ErrorKind.HARNESS and ev.source == "exit"
    stderr = Error(harness="agy", kind=ErrorKind.RATE_LIMIT, source="stderr", message="429")
    assert facts.exit_events("agy", [stderr], 3) == []
    ok = Result(harness="agy", is_error=False)
    assert facts.exit_events("agy", [ok], 0) == []
    (missing,) = facts.exit_events("agy", [], 0)
    assert "without a result" in missing.message


def test_classify_run_adds_agy_exit_events():
    r = spawned(exit_code=2)
    assert facts.classify_run(r, harness="agy", now=NOW).outcome is Outcome.HARNESS_DRIFT
    assert [type(e) for e in facts.events_for_classify(r, "agy")] == [Error]


def test_classify_run_passes_extra_facts():
    events = [Init(harness="claude"), Result(harness="claude", is_error=False)]
    r = spawned(exit_code=0, events=events)
    assert facts.classify_run(r, harness="claude", now=NOW).outcome is Outcome.SUCCEEDED
    no_init = spawned(exit_code=0, events=events[1:])
    assert facts.classify_run(no_init, harness="claude", now=NOW).outcome is Outcome.HARNESS_DRIFT
    assert (
        facts.classify_run(no_init, harness="claude", now=NOW, expects_init=False).outcome
        is Outcome.SUCCEEDED
    )
