"""proc.run's external stop (``stop_event``) with the fake CLI (DESIGN §5, §7.3, §11.2, §17.5).

The stop goes through the same SIGINT -> SIGTERM -> SIGKILL path as the deadline.
It is never a timeout; classify reads it as superseded, or task_fail with a fixed
watchdog rule, or resource_pressure when the manager shed the attempt.
"""

from __future__ import annotations

import signal
import threading
import time

import pytest

from orch import proc
from orch.classify import Outcome, classify
from orch.dev.facts import run_facts
from orch.proc import StopReason, StopRequest
from orch.types import Result
from test_proc import FIX, SIGINT_RESULT, JsonAdapter, make_launch, spawned  # noqa: F401


def stop_on_first_event(stop):
    """on_event that sets the stop once the CLI is up and talking (handlers installed)."""

    def on_event(ev):
        if isinstance(stop, StopRequest):
            stop.request(StopReason.WATCHDOG, "stall")
        else:
            stop.set()

    return on_event


def test_plain_event_stops_as_external(tmp_path):
    launch = make_launch(tmp_path, fixture=FIX / "basic.jsonl", sleep=20, sigint_line=SIGINT_RESULT)
    stop = threading.Event()
    res = proc.run(
        launch,
        JsonAdapter(),
        deadline_s=30,
        sigint_grace=5,
        term_grace=5,
        on_event=stop_on_first_event(stop),
        stop_event=stop,
    )
    assert res.stop_reason is StopReason.EXTERNAL
    assert res.killed_by_manager and not res.timed_out
    assert res.exit_code == 130 and res.termination.ended_by == "sigint"
    assert isinstance(res.events[-1], Result)  # the CLI's last words are drained
    assert res.duration_s < 5
    c = classify(res.events, run_facts(res, harness="fake"), now=time.time())
    assert c.outcome is Outcome.SUPERSEDED and not c.counts_as_failure


def test_stop_request_reason_and_watchdog_classification(tmp_path):
    launch = make_launch(tmp_path, fixture=FIX / "basic.jsonl", sleep=20, sigint_line=SIGINT_RESULT)
    stop = StopRequest()
    res = proc.run(
        launch,
        JsonAdapter(),
        deadline_s=30,
        sigint_grace=5,
        term_grace=5,
        on_event=stop_on_first_event(stop),
        stop_event=stop,
    )
    assert res.stop_reason is StopReason.WATCHDOG and stop.detail == "stall"
    assert res.killed_by_manager and not res.timed_out
    c = classify(res.events, run_facts(res, harness="fake", watchdog_rule_hit=True), now=time.time())
    assert c.outcome is Outcome.TASK_FAIL and c.counts_as_failure
    shed = classify(res.events, run_facts(res, harness="fake", shed_by_manager=True), now=time.time())
    assert shed.outcome is Outcome.RESOURCE_PRESSURE and not shed.counts_as_failure


def test_stop_escalates_when_sigint_is_ignored(tmp_path):
    launch = make_launch(tmp_path, fixture=FIX / "basic.jsonl", sleep=20, ignore_sigint=1, spawn_child=1)
    stop = threading.Event()
    res = proc.run(
        launch,
        JsonAdapter(),
        deadline_s=30,
        sigint_grace=0.3,
        term_grace=3,
        on_event=stop_on_first_event(stop),
        stop_event=stop,
    )
    assert res.stop_reason is StopReason.EXTERNAL
    t = res.termination
    assert t is not None and t.ended_by == "sigterm" and t.group_empty
    assert res.term_signal == signal.SIGTERM


def test_stop_set_before_start_stops_right_after_spawn(tmp_path):
    launch = make_launch(tmp_path, sleep=20)
    stop = threading.Event()
    stop.set()
    res = proc.run(launch, JsonAdapter(), deadline_s=30, sigint_grace=0.3, term_grace=0.3, stop_event=stop)
    assert res.spawned and res.stop_reason is StopReason.EXTERNAL and res.killed_by_manager
    assert res.duration_s < 5


def test_no_stop_runs_to_completion(tmp_path):
    launch = make_launch(tmp_path, fixture=FIX / "basic.jsonl")
    res = proc.run(launch, JsonAdapter(), deadline_s=10, stop_event=StopRequest())
    assert res.stop_reason is None and not res.killed_by_manager and res.exit_code == 0


def test_stop_request_first_wins_and_waits():
    stop = StopRequest()
    assert not stop.is_set() and stop.reason is None and not stop.wait(0)
    assert stop.request(StopReason.WATCHDOG, "repeat")
    assert not stop.request(StopReason.EXTERNAL, "manager")
    assert stop.is_set() and stop.wait(0)
    assert stop.reason is StopReason.WATCHDOG and stop.detail == "repeat"


def test_stop_request_reason_must_be_a_stop_reason():
    with pytest.raises(ValueError):
        StopRequest().request("nonsense")  # type: ignore[arg-type]
