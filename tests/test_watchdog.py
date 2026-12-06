"""orch.watchdog rules with an injected clock (DESIGN §7.3, §10, §16.5). No processes, no sleeps."""

from __future__ import annotations

import pytest

from orch.types import Result, Text, ToolResult, ToolUse
from orch.watchdog import (
    PS_ARGV,
    HitRule,
    PsRow,
    WarnRule,
    Watchdog,
    WatchdogConfig,
    call_key,
    error_fingerprint,
    group_cpu_percent,
    parse_ps,
    ps_group_cpu_busy,
)

H = "claude"
T0 = 1_000_000.0
START_TREE = "a" * 40
OTHER_TREE = "b" * 40


def use(i: int, name: str = "Bash", inp=None) -> ToolUse:
    return ToolUse(
        harness=H, raw={}, id=f"t{i}", name=name, input=inp if inp is not None else {"command": "ls"}
    )


def claude_error(i: int, text: str) -> ToolResult:
    raw = {
        "type": "user",
        "message": {
            "content": [{"type": "tool_result", "tool_use_id": f"t{i}", "is_error": True, "content": text}]
        },
    }
    return ToolResult(harness=H, raw=raw, tool_use_id=f"t{i}", is_error=True)


def dog(timeout_s: float = 3600.0, **cfg) -> Watchdog:
    return Watchdog(started_at=T0, timeout_s=timeout_s, start_tree=START_TREE, config=WatchdogConfig(**cfg))


def rules(signals) -> list[tuple[str, bool]]:
    return [(s.rule, s.hit) for s in signals]


# --------------------------------------------------------------------------- stall


def test_stall_hits_after_ten_quiet_minutes_and_warns_at_five():
    wd = dog()
    assert wd.tick(T0 + 299) == []
    warn = wd.tick(T0 + 300)
    assert rules(warn) == [(WarnRule.STALL_SUSPECTED, False)]
    assert "정체 의심" in warn[0].detail
    assert wd.tick(T0 + 400) == []  # one warning per quiet episode
    hit = wd.tick(T0 + 600)
    assert rules(hit) == [(HitRule.STALL, True)] and wd.hit is hit[0]
    assert "10분" in hit[0].detail
    assert wd.tick(T0 + 700) == [] and wd.on_event(use(1), T0 + 700) == []  # nothing after a hit


def test_events_reset_the_stall():
    wd = dog(timeout_s=100_000)
    wd.on_event(Text(harness=H, text="thinking"), T0 + 500)
    assert rules(wd.tick(T0 + 900)) == [(WarnRule.STALL_SUSPECTED, False)]  # 400 s quiet
    assert not any(s.hit for s in wd.tick(T0 + 1099))
    assert rules(wd.tick(T0 + 1100)) == [(HitRule.STALL, True)]


def test_unchanged_snapshot_is_no_progress_but_a_change_is():
    wd = dog(timeout_s=100_000)
    wd.on_snapshot(START_TREE, T0 + 500)
    assert rules(wd.tick(T0 + 600)) == [(HitRule.STALL, True)]
    wd2 = dog(timeout_s=100_000)
    wd2.on_snapshot(OTHER_TREE, T0 + 500)
    assert not any(s.hit for s in wd2.tick(T0 + 1099))
    assert rules(wd2.tick(T0 + 1100)) == [(HitRule.STALL, True)]


def test_busy_cpu_holds_off_the_stall():
    wd = dog(timeout_s=100_000)
    wd.on_cpu_sample(True, T0 + 100)  # a long build busy on CPU
    assert not any(s.hit for s in wd.tick(T0 + 1000))  # 900 s since the sample, still busy
    wd.on_cpu_sample(False, T0 + 1000)
    hit = wd.tick(T0 + 1001)  # quiet since the last busy sample (T0+100)
    assert rules(hit) == [(HitRule.STALL, True)] and "15분" in hit[0].detail


def test_stall_warning_again_after_new_activity():
    wd = dog()
    assert rules(wd.tick(T0 + 300)) == [(WarnRule.STALL_SUSPECTED, False)]
    wd.on_event(Text(harness=H, text="x"), T0 + 350)
    assert rules(wd.tick(T0 + 650)) == [(WarnRule.STALL_SUSPECTED, False)]
    assert [w.rule for w in wd.warnings] == [WarnRule.STALL_SUSPECTED] * 2


# --------------------------------------------------------------------------- repeat


def test_repeat_call_needs_a_snapshot_after_the_eighth_call():
    wd = dog()
    out = []
    for i in range(8):
        out += wd.on_event(use(i), T0 + i)
    assert rules(out) == [(WarnRule.REPEATING, False)]  # warning at 5, no hit yet
    assert "5회" in out[0].detail
    assert wd.hit is None and wd.wants_snapshot
    hit = wd.on_snapshot(START_TREE, T0 + 10)  # tree unchanged since the streak began
    assert rules(hit) == [(HitRule.REPEAT_CALL, True)] and "8회" in hit[0].detail
    assert hit[0].tool == "Bash" and not wd.wants_snapshot


def test_repeat_call_snapshot_before_the_limit_does_not_confirm():
    wd = dog()
    wd.on_snapshot(START_TREE, T0 + 1)
    for i in range(8):
        wd.on_event(use(i), T0 + 2 + i)
    assert wd.hit is None and wd.wants_snapshot  # the T0+1 snapshot predates the 8th call


def test_repeat_streak_restarts_when_the_tree_changes():
    wd = dog()
    for i in range(7):
        wd.on_event(use(i), T0 + i)
    wd.on_snapshot(OTHER_TREE, T0 + 8)  # the calls are making progress
    for i in range(7, 14):
        wd.on_event(use(i), T0 + 2 * i)
    assert wd.hit is None and not wd.wants_snapshot  # 7 since the change, below 8
    wd.on_event(use(14), T0 + 30)
    assert wd.wants_snapshot
    assert rules(wd.on_snapshot(OTHER_TREE, T0 + 31)) == [(HitRule.REPEAT_CALL, True)]


def test_repeat_needs_the_same_input():
    wd = dog()
    for i in range(10):
        wd.on_event(use(i, inp={"command": f"ls {i % 2}"}), T0 + i)
    assert not wd.wants_snapshot and wd.on_snapshot(START_TREE, T0 + 20) == []
    assert call_key("Bash", {"a": 1, "b": 2}) == call_key("Bash", {"b": 2, "a": 1})
    assert call_key("Bash", {"a": 1}) != call_key("Read", {"a": 1})


def test_repeat_tree_changed_after_reach_is_no_hit():
    wd = dog()
    for i in range(8):
        wd.on_event(use(i), T0 + i)
    assert wd.on_snapshot(OTHER_TREE, T0 + 9) == []
    assert wd.hit is None and not wd.wants_snapshot


# --------------------------------------------------------------------------- tool without result


def test_tool_without_result_uses_max_of_30_minutes_and_80_percent():
    wd = dog(timeout_s=3600)  # 80% = 48 min > 30 min
    wd.on_event(use(1, name="Bash"), T0)
    wd.on_cpu_sample(True, T0)  # keep the stall rule out of the way
    busy_ticks = []
    for minute in (10, 20, 23, 24, 30, 40, 47):
        wd.on_cpu_sample(True, T0 + minute * 60)
        busy_ticks += wd.tick(T0 + minute * 60)
    assert [s.rule for s in busy_ticks if s.rule == WarnRule.TOOL_WAITING] == [WarnRule.TOOL_WAITING]
    assert wd.hit is None
    wd.on_cpu_sample(True, T0 + 48 * 60)
    hit = [s for s in wd.tick(T0 + 48 * 60) if s.hit]
    assert rules(hit) == [(HitRule.TOOL_NO_RESULT, True)] and "48분" in hit[0].detail


def test_tool_without_result_floor_is_30_minutes():
    wd = dog(timeout_s=600)  # 80% = 8 min, so the 30-minute floor applies
    wd.on_event(use(1), T0)
    for m in range(1, 30):
        wd.on_cpu_sample(True, T0 + m * 60)
        assert not any(s.hit for s in wd.tick(T0 + m * 60))
    wd.on_cpu_sample(True, T0 + 1800)
    assert [s.rule for s in wd.tick(T0 + 1800) if s.hit] == [HitRule.TOOL_NO_RESULT]


def test_tool_result_or_turn_end_clears_the_wait():
    wd = dog()
    wd.on_event(use(1), T0)
    wd.on_event(ToolResult(harness=H, tool_use_id="t1"), T0 + 10)
    wd.on_event(use(2), T0 + 20)
    wd.on_event(Result(harness=H, is_error=False), T0 + 30)
    assert wd.pending == {}


# --------------------------------------------------------------------------- same error


def test_same_error_three_times_hits():
    wd = dog()
    out = []
    for i in range(3):
        wd.on_event(use(i, inp={"command": "pytest"}), T0 + i)
        out += wd.on_event(claude_error(i, f"FAILED in {i + 1}.0{i}s\nexit 1"), T0 + i + 0.5)
    # A snapshot taken after the third failure must confirm the tree did not move.
    assert out == [] and wd.hit is None and wd.wants_snapshot
    out = wd.on_snapshot(START_TREE, T0 + 5)
    assert rules(out) == [(HitRule.SAME_ERROR, True)]
    assert "3회" in out[0].detail and out[0].tool == "Bash" and not wd.wants_snapshot


def test_different_errors_or_calls_do_not_add_up():
    wd = dog()
    for i, text in enumerate(["no such file a", "permission denied", "no such file b"]):
        wd.on_event(use(i, inp={"command": "x"}), T0 + i)
        wd.on_event(claude_error(i, text), T0 + i)
    for i in range(3, 5):
        wd.on_event(use(i, inp={"command": f"y{i}"}), T0 + i)
        wd.on_event(claude_error(i, "permission denied"), T0 + i)
    assert wd.hit is None


def test_error_fingerprint_sources():
    a = claude_error(1, "Timeout after 31s")
    b = claude_error(2, "Timeout  after 7s ")
    assert error_fingerprint(a) == error_fingerprint(b) != ""
    agy = ToolResult(harness="agy", raw={"tool_info": {"error": "boom 12"}}, tool_use_id="x", is_error=True)
    agy2 = ToolResult(harness="agy", raw={"tool_info": {"error": "boom 99"}}, tool_use_id="y", is_error=True)
    assert error_fingerprint(agy) == error_fingerprint(agy2) != ""
    assert error_fingerprint(ToolResult(harness=H, raw={}, tool_use_id="z", is_error=True)) == ""


# --------------------------------------------------------------------------- time warning, config


def test_time_60_percent_warning_once():
    wd = dog(timeout_s=1000)
    wd.on_cpu_sample(True, T0 + 599)
    assert wd.tick(T0 + 599) == []
    assert rules(wd.tick(T0 + 600)) == [(WarnRule.TIME_60, False)]
    wd.on_cpu_sample(True, T0 + 700)
    assert wd.tick(T0 + 700) == []
    assert [w.rule for w in wd.warnings] == [WarnRule.TIME_60]


def test_tool_labels_are_sanitized():
    wd = dog(repeat_warn_calls=2, repeat_calls=3)
    out = []
    for i in range(2):
        out += wd.on_event(use(i, name="Bash\x1b[31m‮ evil"), T0 + i)
    assert "\x1b" not in out[0].detail and "‮" not in out[0].detail and " " not in out[0].detail.split("(")[1]


@pytest.mark.parametrize(
    "kw",
    [
        {"repeat_calls": 1},
        {"same_error_count": 1},
        {"stall_s": 0},
        {"stall_warn_s": -1},
        {"tool_wait_min_s": 0},
    ],
)
def test_config_validation(kw):
    with pytest.raises(ValueError):
        WatchdogConfig(**kw)


def test_timeout_must_be_positive():
    with pytest.raises(ValueError):
        Watchdog(started_at=T0, timeout_s=0)


# --------------------------------------------------------------------------- CPU via ps


# Synthetic text in the shape of macOS ``ps -A -o pid=,pgid=,pcpu=`` (right-aligned columns).
PS_TEXT = """\
    1     1   0.0
  401   401   3.5
  402   401   9.1
  403   401   0,7
  500   500  55.0
 garbage line
  600   600   nan
  601   601  -1.0
"""


def test_parse_ps_and_group_sum():
    rows = parse_ps(PS_TEXT)
    assert rows[:5] == [
        PsRow(1, 1, 0.0),
        PsRow(401, 401, 3.5),
        PsRow(402, 401, 9.1),
        PsRow(403, 401, 0.7),
        PsRow(500, 500, 55.0),
    ]
    assert len(rows) == 5  # malformed, NaN and negative rows dropped
    assert group_cpu_percent(rows, 401) == pytest.approx(13.3)
    assert group_cpu_percent(rows, 401, exclude_pids=(401,)) == pytest.approx(9.8)
    assert group_cpu_percent(rows, 999) == 0


def test_ps_group_cpu_busy_with_a_fake_runner():
    calls = []

    def runner(argv):
        calls.append(tuple(argv))
        return PS_TEXT

    assert ps_group_cpu_busy(401, runner=runner) is True
    assert ps_group_cpu_busy(401, exclude_pids=(401,), threshold=10.0, runner=runner) is False
    assert ps_group_cpu_busy(500, runner=runner) is True
    assert ps_group_cpu_busy(401, runner=lambda argv: None) is None
    assert calls[0] == PS_ARGV and PS_ARGV[0] == "/bin/ps"
