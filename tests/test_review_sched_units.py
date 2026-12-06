"""Review fixes (cluster sched) below the manager: attempt, watchdog, self-deadline, creds.

R5 (old example keys), R21 (final snapshot lock), R34 (same_error and progress), R35 (sleep
does not count), R36 (stall with tool calls), R80 (leftover signals), R81 (keychain read
error type), R82 (tool-call cap), R83 (immediate leak stop and quarantine).
"""

from __future__ import annotations

import contextlib
import inspect
import os
import threading
import time
from pathlib import Path

import pytest

import orch.attempt as attempt_mod
from orch import creds, proc, selfdeadline
from orch.attempt import LEAK_STOP_REASON, SNAPSHOT_FAILED_REASON, run_attempt
from orch.gitops import repo_lock
from orch.types import Outcome, Result, ToolResult
from orch.watchdog import HitRule
from test_attempt import (
    SIGINT_LINE,
    TOKEN,
    A,
    Env,
    init_line,
    result_line,
    sh_git,
    text_line,
    tool_result_line,
    tool_use_line,
)
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)
from test_watchdog import START_TREE, T0, claude_error, dog, rules, use

EXAMPLE_KEY = "AKIA" + "IOSFODNN7EXAMPLE"  # AWS's documentation key, built at run time


@pytest.fixture
def env(tmp_path: Path) -> Env:
    return Env(tmp_path)


def _env_with_file(tmp_path: Path, rel: str, text: str) -> Env:
    """An Env whose base commit already holds ``rel``."""
    e = Env(tmp_path)
    src = tmp_path / "source"
    (src / rel).parent.mkdir(parents=True, exist_ok=True)
    (src / rel).write_text(text, encoding="utf-8")
    sh_git(src, "add", "-A")
    sh_git(src, "commit", "-qm", "fixture")
    e.canonical.run(["fetch", "-q", str(src), "+refs/heads/main:refs/heads/main"])
    e.base = e.canonical.rev_parse("refs/heads/main")
    e.start_tree = e.canonical.tree_of(e.base)
    return e


# --------------------------------------------------------------------------- R5


def test_example_key_already_in_the_edited_file_is_not_a_leak(tmp_path):
    e = _env_with_file(tmp_path, "docs/keys.md", f"예시 키: {EXAMPLE_KEY}\n")
    e.fake(
        [init_line(e.worktree), result_line()],
        write_files={"docs/keys.md": f"예시 키: {EXAMPLE_KEY}\n설명 한 줄 더\n"},
    )
    res = e.run()
    assert res.outcome is Outcome.SUCCEEDED
    assert [c.path for c in res.changed] == ["docs/keys.md"]
    assert res.leak_findings == ()


def test_example_key_the_worker_adds_is_still_reported(tmp_path):
    e = _env_with_file(tmp_path, "docs/keys.md", "키 없음\n")
    e.fake([init_line(e.worktree), result_line()], write_files={"docs/keys.md": f"새 키 {EXAMPLE_KEY}\n"})
    res = e.run()
    assert any(f.location == "file docs/keys.md:1" and not f.registered for f in res.leak_findings)


# --------------------------------------------------------------------------- R59


def test_seed_tree_starts_the_worktree_but_changes_count_from_start_tree(env):
    env.fake([init_line(env.worktree), result_line()], write_files={"src/a.py": "a = 1\n"})
    first = env.run()
    assert [c.path for c in first.changed] == ["src/a.py"]
    plan = env.plan(attempt_id="A2", seed_tree=first.result_tree)
    wt2 = env.paths.worktree("A2")
    env.fake([init_line(wt2), result_line()], write_files={"src/b.py": "b = 1\n"})
    second = env.run(plan)
    assert second.outcome is Outcome.SUCCEEDED
    assert sorted(c.path for c in second.changed) == ["src/a.py", "src/b.py"]


# --------------------------------------------------------------------------- R21


class _Held:
    """Holds the canonical repo lock from another file description until released."""

    def __init__(self, canonical) -> None:
        self.canonical = canonical
        self._stack = contextlib.ExitStack()

    def take(self) -> None:
        self._stack.enter_context(repo_lock(self.canonical.path, timeout=5))

    def release(self) -> None:
        self._stack.close()


def _short_lock(env: Env, timeout: float = 0.2) -> None:
    path = env.canonical.path
    env.canonical.lock = lambda timeout_=timeout, **kw: repo_lock(path, timeout=timeout_)  # type: ignore[method-assign]


def test_final_snapshot_lock_timeout_is_not_a_finished_result(env, monkeypatch):
    monkeypatch.setattr(attempt_mod, "FINAL_SNAPSHOT_TRIES", 2)
    _short_lock(env)
    held = _Held(env.canonical)
    env.fake([init_line(env.worktree), result_line()], write_files={"src/new.py": "x = 1\n"})

    def on_event(ev):
        if isinstance(ev, Result):
            held.take()

    try:
        res = env.run(on_event=on_event)
    finally:
        held.release()
    # Before the fix: SUCCEEDED with no change, then a counted "변경 없음" strike.
    assert res.outcome is Outcome.TRANSIENT and not res.counts_as_failure
    assert res.reason == SNAPSHOT_FAILED_REASON and res.result_tree is None
    assert (env.worktree / "src" / "new.py").exists()  # the work is kept for a person


def test_final_snapshot_waits_out_a_busy_lock(env, monkeypatch):
    monkeypatch.setattr(attempt_mod, "FINAL_SNAPSHOT_TRIES", 20)
    _short_lock(env)
    held = _Held(env.canonical)
    env.fake([init_line(env.worktree), result_line()], write_files={"src/new.py": "x = 1\n"})

    def on_event(ev):
        if isinstance(ev, Result):
            held.take()
            threading.Timer(0.5, held.release).start()

    res = env.run(on_event=on_event)
    held.release()
    assert res.outcome is Outcome.SUCCEEDED
    assert [c.path for c in res.changed] == ["src/new.py"]


# --------------------------------------------------------------------------- R34


def test_same_error_with_edits_between_runs_is_progress():
    wd = dog()
    out = []
    for i in range(4):
        wd.on_event(use(i, inp={"command": "pytest"}), T0 + i)
        out += wd.on_event(claude_error(i, "assert 8 == 6\nexit 1"), T0 + i + 0.2)
        out += wd.on_snapshot(f"{i + 1:040x}", T0 + i + 0.5)  # the worker edited code in between
    assert HitRule.SAME_ERROR not in [s.rule for s in out] and wd.hit is None


def test_same_error_on_an_unchanged_tree_still_hits():
    wd = dog()
    out = []
    for i in range(3):
        wd.on_event(use(i, inp={"command": "pytest"}), T0 + i)
        out += wd.on_event(claude_error(i, "assert 8 == 6\nexit 1"), T0 + i + 0.2)
        out += wd.on_snapshot(START_TREE, T0 + i + 0.5)
    assert rules(out) == [(HitRule.SAME_ERROR, True)]


# --------------------------------------------------------------------------- R35


def test_attempt_clock_defaults_to_monotonic():
    assert inspect.signature(run_attempt).parameters["clock"].default is time.monotonic


def test_self_deadline_moves_by_the_time_slept(tmp_path, monkeypatch):
    skew = [100.0]
    monkeypatch.setattr(selfdeadline, "_skew", lambda: skew[0])
    w = selfdeadline.Wrapper(
        selfdeadline.Options(
            deadline=5000.0, parent=os.getpid(), report=str(tmp_path / "r.json"), grace=0.1, argv=["true"]
        )
    )
    assert w.deadline_now() == 5000.0
    skew[0] = 100.0 + 900.0  # the Mac slept 15 minutes: wall time moved, monotonic did not
    assert w.deadline_now() == 5900.0
    skew[0] = 100.0 - 50.0  # the wall clock was set back: never earlier than asked
    assert w.deadline_now() == 5000.0


# --------------------------------------------------------------------------- R36


def test_stall_after_tool_calls_is_still_a_task_failure(env):
    env.fake(
        [init_line(env.worktree), tool_use_line(1), tool_result_line(1)], sleep="20", sigint_line=SIGINT_LINE
    )
    offset = [0.0]

    def on_event(ev):
        if isinstance(ev, ToolResult):  # after the watchdog saw it: an hour of silence follows
            offset[0] = 3600.0

    res = env.run(env.plan(timeout_s=60.0), clock=lambda: time.monotonic() + offset[0], on_event=on_event)
    assert res.watchdog_hit is not None and res.watchdog_hit.rule == "stall"
    assert res.tool_calls == 1 and res.outcome is Outcome.TASK_FAIL and res.counts_as_failure


# --------------------------------------------------------------------------- R80


def test_leftover_processes_are_reported(env):
    env.fake([init_line(env.worktree), result_line()], spawn_child="1", write_files={"src/new.py": "x\n"})
    res = env.run()
    assert res.leak_signals.any
    assert res.leak_signals.leftovers_killed or res.leak_signals.group_not_empty


def test_clean_run_reports_no_leftovers(env):
    env.fake([init_line(env.worktree), result_line()], write_files={"src/new.py": "x\n"})
    res = env.run()
    assert not res.leak_signals.any


# --------------------------------------------------------------------------- R81


class _Proc:
    def __init__(self, rc: int) -> None:
        self.returncode, self.stdout, self.stderr = rc, "", "User interaction is not allowed."


def test_keychain_read_failures_are_their_own_error(monkeypatch):
    src = creds.KeychainSource()
    monkeypatch.setattr(creds.subprocess, "run", lambda *a, **k: _Proc(36))
    with pytest.raises(creds.CredentialReadError):
        src.read("claude")

    def boom(*a, **k):
        raise creds.subprocess.TimeoutExpired(["security"], 30)

    monkeypatch.setattr(creds.subprocess, "run", boom)
    with pytest.raises(creds.CredentialReadError):
        src.read("claude")
    monkeypatch.setattr(creds.subprocess, "run", lambda *a, **k: _Proc(44))
    assert src.read("claude") is None  # not found stays "missing", not a read error


# --------------------------------------------------------------------------- R82


def test_tool_call_cap_stops_a_runaway(env):
    lines = [init_line(env.worktree)]
    for i in range(1, 6):
        lines += [tool_use_line(i, f"cat f{i}"), tool_result_line(i)]
    env.fake(lines, sleep="20", sigint_line=SIGINT_LINE)
    res = env.run(env.plan(max_tool_calls=3))
    assert res.stop_reason is proc.StopReason.MAX_TOOL_CALLS
    assert res.outcome is Outcome.TASK_FAIL and res.counts_as_failure and "도구 호출 상한(3회)" in res.reason


def test_default_plan_has_a_tool_call_cap(env):
    assert env.plan().tool_call_limit == attempt_mod.ATTEMPT_MAX_TOOL_CALLS  # 30 s deadline
    with pytest.raises(ValueError):
        env.run(env.plan(max_tool_calls=0))


# --------------------------------------------------------------------------- R83


def test_own_credential_leak_stops_at_once_and_drops_the_snapshot(env):
    env.fake(
        [init_line(env.worktree), text_line(f"토큰 {TOKEN}")],
        write_files={"src/new.py": f"T = {TOKEN!r}\n"},
        sleep="20",
        ignore_sigint="1",
    )
    t0 = time.monotonic()
    res = env.run(sigint_grace=8.0, term_grace=0.5)
    assert time.monotonic() - t0 < 6.0  # no SIGINT turn end: SIGTERM at once
    assert res.leak_stop and res.reason == LEAK_STOP_REASON
    assert res.result_tree is None and res.changed == ()
    assert env.canonical.ref_value(f"refs/orch/wip/{A}") is None
    assert not (env.adir / "state").exists() and not env.worktree.exists()
