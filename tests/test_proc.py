"""Process control tests with the fake CLI (DESIGN §1.5, §7.2, §7.3, §14 P0)."""

import contextlib
import dataclasses
import json
import os
import signal
import stat
import sys
import time
from pathlib import Path

import pytest

from orch import problem_codes as pc
from orch import proc
from orch.adapters.agy import AgyAdapter
from orch.adapters.base import Capability, Launch
from orch.adapters.claude import ClaudeAdapter
from orch.classify import Outcome, classify
from orch.dev.facts import leak_signals, run_facts
from orch.proc import StopReason, UnsafePathError
from orch.types import Error, ErrorKind, Init, Problem, Result, Text, ToolResult, ToolUse, Unknown

FAKE = Path(__file__).parent / "fakes" / "fake_cli.py"
FIX = Path(__file__).parent / "fixtures" / "proc"
SHORT = {"sigint_grace": 0.3, "term_grace": 0.3}
SIGINT_RESULT = '{"type": "result", "is_error": true, "text": "interrupted"}'


class JsonAdapter:
    """Tiny adapter for the neutral fixture format (see fixtures/proc/SOURCES.md)."""

    harness = "fake"
    capability = Capability(
        harness="fake",
        auth_check_point="init_event",
        auth_concurrency="unknown",
        credential_delivery="none",
        serving_model_visible=False,
        limit_signals=(),
        commander_tool_lock="none",
        halts_without_sandbox=None,
        cache_ttl_s=None,
        catalog_cmd=None,
        tested_versions=">=0.0.0",
        required_flags=(),
        autoupdate_env={},
    )

    def __init__(self, *, precheck=(), forbidden_tools=frozenset({"Bash"})):
        self._precheck = list(precheck)
        self.forbidden = forbidden_tools
        self.stderr_seen = None

    def build_launch(self, spec):
        raise NotImplementedError

    def precheck(self, launch):
        return list(self._precheck)

    def parse_stdout_line(self, line):
        h = self.harness
        try:
            obj = json.loads(line)
        except ValueError:
            return [Unknown(harness=h, raw=line)]
        kind = obj.get("type") if isinstance(obj, dict) else None
        if kind == "init":
            return [Init(harness=h, raw=obj, session_id=obj.get("session_id"), tools=tuple(obj["tools"]))]
        if kind == "text":
            return [Text(harness=h, raw=obj, text=obj["text"])]
        if kind == "tool_use":
            return [ToolUse(harness=h, raw=obj, id=obj.get("id"), name=obj["name"], input=obj.get("input"))]
        if kind == "tool_result":
            return [ToolResult(harness=h, raw=obj, tool_use_id=obj.get("tool_use_id"))]
        if kind == "result":
            return [Result(harness=h, raw=obj, is_error=bool(obj.get("is_error")), text=obj.get("text"))]
        return [Unknown(harness=h, raw=obj)]

    def parse_stderr(self, text):
        self.stderr_seen = text
        if "ERROR" not in text:
            return []
        return [Error(harness=self.harness, kind=ErrorKind.UNKNOWN, source="stderr", message=text[-200:])]

    def check_init(self, init, launch):
        bad = sorted(set(init.tools) & self.forbidden)
        return [Problem(code="tool_drift", detail=",".join(bad))] if bad else []

    def encode_user_message(self, text):
        return json.dumps({"type": "user", "text": text})


def make_launch(tmp_path: Path, *, stdin="devnull", files=None, watched=(), cwd=None, **fake) -> Launch:
    work = tmp_path / "work"
    work.mkdir(exist_ok=True)
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "FAKE_MAX_LIFETIME": "15"}
    env.update({f"FAKE_{k.upper()}": str(v) for k, v in fake.items()})
    return Launch(
        argv=(sys.executable, str(FAKE)),
        env=env,
        cwd=cwd or work,
        files=files or {},
        stdin=stdin,
        watched_files=tuple(watched),
    )


def child_pid(result) -> int:
    for ev in result.events:
        if isinstance(ev, Unknown) and isinstance(ev.raw, dict) and ev.raw.get("type") == "child":
            return ev.raw["pid"]
    raise AssertionError("no child line")


def gone(pid: int, timeout: float = 3.0) -> bool:
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return True
        time.sleep(0.01)
    return False


@pytest.fixture(autouse=True)
def spawned(monkeypatch):
    """Track every worker spawned by a test and fail it if anything is left running."""
    started: list[proc.Running] = []
    real_spawn = proc.spawn

    def tracking_spawn(launch, **kw):
        running = real_spawn(launch, **kw)
        started.append(running)
        return running

    monkeypatch.setattr(proc, "spawn", tracking_spawn)
    yield started
    leaked = []
    for r in started:
        if r.poll() is None:
            leaked.append(f"leader {r.pid}")
        if not proc._wait_group_empty(r.pgid, 2.0):
            leaked.append(f"group {r.pgid}")
        with contextlib.suppress(OSError):
            os.killpg(r.pgid, signal.SIGKILL)  # safety net only
        with contextlib.suppress(Exception):
            r.wait(2)
        r.close(timeout=1)
    assert not leaked, f"stray worker processes: {leaked}"


# --------------------------------------------------------------------------
# run(): normal and stopped runs


def test_normal_exit(tmp_path):
    launch = make_launch(tmp_path, fixture=FIX / "basic.jsonl", stderr="warn: ERROR x", exit=3)
    seen = []
    res = proc.run(launch, JsonAdapter(), deadline_s=10, on_event=seen.append, **SHORT)
    assert res.spawned and res.pgid == res.pid
    assert res.exit_code == 3 and res.term_signal is None
    assert [type(e) for e in res.events] == [Init, Text, ToolUse, ToolResult, Result, Error]
    assert seen == res.events
    assert res.tool_calls == 1
    assert res.stop_reason is None and not res.killed_by_manager and not res.timed_out
    assert res.termination is None and not res.pipe_leak
    assert res.problems == [] and res.changed_files == []
    assert res.stderr_tail == "warn: ERROR x"
    assert res.duration_s < 5


def test_deadline_sigint_honored(tmp_path):
    launch = make_launch(tmp_path, fixture=FIX / "basic.jsonl", sleep=20, sigint_line=SIGINT_RESULT)
    res = proc.run(launch, JsonAdapter(), deadline_s=0.5, sigint_grace=5, term_grace=5)
    assert res.stop_reason is StopReason.DEADLINE and res.timed_out and res.killed_by_manager
    assert res.exit_code == 130
    t = res.termination
    assert t is not None and t.ended_by == "sigint" and t.group_empty
    assert t.actions == ("sigint_leader", "leader_exited", "group_empty")
    # The line the CLI printed on SIGINT is drained after the stop.
    assert isinstance(res.events[-1], Result) and res.events[-1].is_error
    assert res.duration_s < 3  # exited on SIGINT, did not wait out the 5 s grace


def test_sigint_ignored_falls_back_to_group_sigterm(tmp_path):
    launch = make_launch(tmp_path, fixture=FIX / "basic.jsonl", sleep=20, ignore_sigint=1)
    res = proc.run(launch, JsonAdapter(), deadline_s=0.5, sigint_grace=0.3, term_grace=3)
    t = res.termination
    assert t is not None and t.ended_by == "sigterm"
    assert t.actions[:3] == ("sigint_leader", "sigterm_group", "leader_exited")
    assert res.term_signal == signal.SIGTERM and res.exit_code is None
    assert res.duration_s < 3


def test_sigint_and_sigterm_ignored_falls_back_to_sigkill(tmp_path):
    launch = make_launch(tmp_path, fixture=FIX / "basic.jsonl", sleep=20, ignore_sigint=1, ignore_sigterm=1)
    res = proc.run(launch, JsonAdapter(), deadline_s=0.5, **SHORT)
    t = res.termination
    assert t is not None and t.ended_by == "sigkill" and t.group_empty
    assert t.actions[:4] == ("sigint_leader", "sigterm_group", "sigkill_group", "leader_exited")
    assert res.term_signal == signal.SIGKILL
    steps = {s.action: s.at for s in t.steps}
    assert steps["sigterm_group"] - steps["sigint_leader"] >= 0.3
    assert steps["sigkill_group"] - steps["sigterm_group"] >= 0.3


def test_sigint_step_closes_stdin(tmp_path):
    # A CLI that ignores SIGINT but waits on stream input exits on stdin EOF.
    launch = make_launch(tmp_path, stdin="pipe", echo_stdin=1, ignore_sigint=1)
    res = proc.run(launch, JsonAdapter(), deadline_s=0.5, sigint_grace=5, term_grace=5)
    assert res.termination is not None and res.termination.ended_by == "sigint"
    assert res.exit_code == 0 and res.duration_s < 3


def test_grandchild_in_group_is_killed(tmp_path):
    launch = make_launch(tmp_path, fixture=FIX / "basic.jsonl", sleep=20, spawn_child=1)
    res = proc.run(launch, JsonAdapter(), deadline_s=0.5, **SHORT)
    t = res.termination
    assert t is not None and t.ended_by == "sigint"  # SIGINT goes to the leader only
    assert t.leftovers_killed and "sigkill_leftovers" in t.actions and t.group_empty
    assert gone(child_pid(res))


def test_leftover_holding_stdout_after_normal_exit(tmp_path):
    launch = make_launch(tmp_path, fixture=FIX / "basic.jsonl", spawn_child=1, child_keeps_stdout=1)
    res = proc.run(launch, JsonAdapter(), deadline_s=10, **SHORT)
    assert res.exit_code == 0 and res.stop_reason is None and not res.killed_by_manager
    t = res.termination
    assert t is not None and t.ended_by == "already_exited" and t.leftovers_killed and t.group_empty
    assert not res.pipe_leak
    assert res.duration_s < 5  # did not wait for the deadline
    assert gone(child_pid(res))


def test_clean_exit_during_post_exit_wait_is_not_a_timeout(tmp_path):
    # The leader exits 0 just before the deadline while an in-group leftover
    # holds stdout, so the deadline passes during the post-exit EOF wait.
    launch = make_launch(
        tmp_path, fixture=FIX / "basic.jsonl", spawn_child=1, child_keeps_stdout=1, sleep=0.5
    )
    res = proc.run(launch, JsonAdapter(), deadline_s=1.0, **SHORT)
    assert res.exit_code == 0 and res.duration_s > 1.0  # the deadline did pass
    assert res.stop_reason is None and not res.timed_out and not res.killed_by_manager
    assert res.termination is not None and res.termination.ended_by == "already_exited"
    c = classify(res.events, run_facts(res, harness="fake"), now=time.time())
    assert c.outcome is Outcome.SUCCEEDED
    assert gone(child_pid(res))


_ESCAPE_CLI = """
import os, subprocess, sys
child = subprocess.Popen(
    [sys.executable, "-I", "-S", "-c", "import time; time.sleep(15)"],
    stdin=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True,
)
with open(sys.argv[1], "w") as f:
    f.write(str(child.pid))
os._exit(0)
"""


def test_pipe_leak_from_escaped_descendant(tmp_path):
    # A descendant that left the worker group (setsid) keeps stdout open:
    # run must give up on EOF, report pipe_leak and return (§7.3).
    script = tmp_path / "escape_cli.py"
    script.write_text(_ESCAPE_CLI)
    pid_file = tmp_path / "escaped.pid"
    base = make_launch(tmp_path)
    launch = dataclasses.replace(base, argv=(sys.executable, str(script), str(pid_file)))
    try:
        res = proc.run(launch, JsonAdapter(), deadline_s=10, **SHORT)
        assert res.exit_code == 0 and res.stop_reason is None and not res.timed_out
        assert res.pipe_leak
        assert leak_signals(res).pipe_leak
        assert res.duration_s < proc.POST_EXIT_EOF_WAIT + proc.DRAIN_TIMEOUT + 3
        assert proc.live_pgids([res.pgid]) == []
    finally:
        with contextlib.suppress(OSError, ValueError):
            os.kill(int(pid_file.read_text()), signal.SIGKILL)


def test_precheck_problems_prevent_spawn(tmp_path, spawned):
    marker = tmp_path / "ran"
    problem = Problem(code="env_drift", detail="unexpected credential variable")
    launch = make_launch(tmp_path, fixture=FIX / "basic.jsonl", touch_file=marker)
    res = proc.run(launch, JsonAdapter(precheck=[problem]), deadline_s=5)
    assert not res.spawned and res.stop_reason is StopReason.PRECHECK
    assert res.problems == [problem]
    assert spawned == [] and not marker.exists()


def test_check_init_problem_stops_immediately(tmp_path):
    launch = make_launch(tmp_path, fixture=FIX / "bad_init.jsonl", sleep=20, ignore_sigint=1)
    res = proc.run(launch, JsonAdapter(), deadline_s=10, sigint_grace=30, term_grace=3)
    assert res.stop_reason is StopReason.INIT_CHECK and res.killed_by_manager and not res.timed_out
    assert Problem(code="tool_drift", detail="Bash") in res.problems
    t = res.termination
    assert t is not None and t.actions[0] == "sigterm_group" and "sigint_leader" not in t.actions
    assert t.ended_by == "sigterm"
    assert res.duration_s < 5  # did not wait the 30 s SIGINT grace


def test_max_tool_calls(tmp_path):
    launch = make_launch(
        tmp_path, fixture=FIX / "tools.jsonl", line_delay=0.2, sleep=20, sigint_line=SIGINT_RESULT
    )
    res = proc.run(launch, JsonAdapter(), deadline_s=10, max_tool_calls=2, **SHORT)
    assert res.stop_reason is StopReason.MAX_TOOL_CALLS and res.killed_by_manager
    assert res.tool_calls == 3
    assert res.termination is not None and res.termination.ended_by == "sigint"
    assert res.problems == []


def test_init_timeout_without_output(tmp_path):
    res = proc.run(make_launch(tmp_path, sleep=20), JsonAdapter(), deadline_s=10, init_timeout_s=0.3, **SHORT)
    assert res.stop_reason is StopReason.INIT_TIMEOUT and res.killed_by_manager and not res.timed_out
    assert res.problems == []  # no output at all: a hang, not a format change
    assert res.duration_s < 3


def test_init_timeout_with_unrecognised_output_is_a_problem(tmp_path):
    launch = make_launch(tmp_path, fixture=FIX / "no_init.jsonl", sleep=20)
    res = proc.run(launch, JsonAdapter(), deadline_s=10, init_timeout_s=0.4, **SHORT)
    assert res.stop_reason is StopReason.INIT_TIMEOUT
    assert [p.code for p in res.problems] == [pc.INIT_TIMEOUT]


def test_watched_file_changed(tmp_path):
    state = tmp_path / "state"
    settings, mcp = state / "settings.json", state / "mcp_config.json"
    launch = make_launch(
        tmp_path,
        fixture=FIX / "basic.jsonl",
        files={settings: "{}", mcp: "{}"},
        watched=(settings, mcp),
        touch_file=settings,
    )
    res = proc.run(launch, JsonAdapter(), deadline_s=10, **SHORT)
    assert res.changed_files == [str(settings)]
    assert res.problems == [Problem(code=pc.SETTINGS_CHANGED, detail=str(settings))]


def test_stderr_tail_is_bounded(tmp_path):
    adapter = JsonAdapter()
    launch = make_launch(tmp_path, fixture=FIX / "basic.jsonl", stderr="0123456789", stderr_repeat=20000)
    res = proc.run(launch, adapter, deadline_s=10, stderr_tail_bytes=1000, **SHORT)
    assert res.stderr_tail == "0123456789" * 100
    assert adapter.stderr_seen == res.stderr_tail


def test_stream_input_via_on_spawn(tmp_path):
    adapter = JsonAdapter()

    def on_spawn(running):
        running.send_line(adapter.encode_user_message("hello"))
        running.close_stdin()

    launch = make_launch(tmp_path, stdin="pipe", fixture=FIX / "basic.jsonl", echo_stdin=1)
    res = proc.run(launch, adapter, deadline_s=10, on_spawn=on_spawn, **SHORT)
    echoes = [e.raw for e in res.events if isinstance(e, Unknown)]
    assert echoes == [{"type": "echo", "line": adapter.encode_user_message("hello")}]
    assert res.exit_code == 0


def test_callback_error_kills_the_group(tmp_path, spawned):
    def boom(event):
        raise RuntimeError("callback failed")

    launch = make_launch(tmp_path, fixture=FIX / "basic.jsonl", sleep=20, spawn_child=1)
    t0 = time.monotonic()
    with pytest.raises(RuntimeError, match="callback failed"):
        proc.run(launch, JsonAdapter(), deadline_s=10, on_event=boom, sigint_grace=30, term_grace=3)
    assert time.monotonic() - t0 < 5
    (r,) = spawned
    assert r.poll() is not None
    assert proc.live_pgids([r.pgid]) == []


def test_spawn_failure_is_reported(tmp_path):
    launch = make_launch(tmp_path)
    launch = Launch(argv=(str(tmp_path / "missing-cli"),), env=launch.env, cwd=launch.cwd)
    res = proc.run(launch, JsonAdapter(), deadline_s=5)
    assert not res.spawned and res.stop_reason is StopReason.SPAWN_FAILED
    assert [p.code for p in res.problems] == [pc.SPAWN_FAILED]


# --------------------------------------------------------------------------
# spawn() / terminate() / live_pgids()


def test_spawn_send_line_and_lines(tmp_path):
    r = proc.spawn(make_launch(tmp_path, stdin="pipe", echo_stdin=1))
    with pytest.raises(ValueError):
        r.send_line("two\nlines")
    r.send_line('{"type": "user", "text": "hi"}')
    r.close_stdin()
    lines = list(r.lines(timeout=5))
    assert [json.loads(x) for x in lines] == [{"type": "echo", "line": '{"type": "user", "text": "hi"}'}]
    assert r.wait(5) == 0
    assert r.stdin_error is None


@pytest.mark.parametrize(
    "adapter", [ClaudeAdapter(protected_dirs=()), AgyAdapter()], ids=["claude", "agy"]
)
def test_real_adapter_messages_fit_send_line(tmp_path, adapter):
    """WorkerAdapter.encode_user_message gives one line without a newline; send_line adds it."""
    text = "첫 줄\n둘째 줄\r\n셋째"
    line = adapter.encode_user_message(text)
    r = proc.spawn(make_launch(tmp_path, stdin="pipe", echo_stdin=1))
    r.send_line(line)  # raises ValueError if the adapter left a newline in
    r.close_stdin()
    (echo,) = [json.loads(x) for x in r.lines(timeout=5)]
    assert echo == {"type": "echo", "line": line}  # arrived as exactly one line
    assert r.wait(5) == 0




def test_send_line_needs_a_pipe(tmp_path):
    r = proc.spawn(make_launch(tmp_path))
    with pytest.raises(ValueError):
        r.send_line("x")
    r.wait(5)


def test_lines_timeout(tmp_path):
    r = proc.spawn(make_launch(tmp_path, sleep=20))
    with pytest.raises(TimeoutError):
        next(r.lines(timeout=0.1))
    proc.terminate(r, **SHORT)


def test_terminate_already_exited(tmp_path):
    r = proc.spawn(make_launch(tmp_path, exit=4))
    assert r.wait(5) == 4
    t = proc.terminate(r)
    assert t.ended_by == "already_exited" and t.returncode == 4
    assert t.actions == ("leader_already_exited", "group_empty") and not t.leftovers_killed


def test_live_pgids(tmp_path):
    r = proc.spawn(make_launch(tmp_path, sleep=20))
    assert proc.live_pgids([r.pgid]) == [r.pgid]
    t = proc.terminate(r, **SHORT)
    assert t.group_empty and t.ended_by is not None
    assert proc.live_pgids([r.pgid]) == []


@pytest.mark.parametrize("bad", [0, 1, -5])
def test_live_pgids_refuses_dangerous_groups(bad):
    with pytest.raises(ValueError):
        proc.live_pgids([bad])


def test_live_pgids_refuses_own_group():
    with pytest.raises(ValueError):
        proc.live_pgids([os.getpgrp()])


# --------------------------------------------------------------------------
# write_launch_files()


def _mode(p: Path) -> int:
    return stat.S_IMODE(p.stat().st_mode)


def test_write_launch_files_modes(tmp_path):
    state = tmp_path / "state"
    a, b = state / "cfg" / "settings.json", state / "b.json"
    launch = make_launch(tmp_path, files={a: '{"x": 1}', b: "b"})
    assert proc.write_launch_files(launch) == [a, b]
    assert a.read_text() == '{"x": 1}' and b.read_text() == "b"
    assert _mode(state) == 0o700 and _mode(state / "cfg") == 0o700
    assert _mode(a) == 0o600 and _mode(b) == 0o600
    # Rewriting replaces the file and keeps it private; no temp files remain.
    proc.write_launch_files(make_launch(tmp_path, files={a: "{}"}))
    assert a.read_text() == "{}" and _mode(a) == 0o600
    assert sorted(p.name for p in (state / "cfg").iterdir()) == ["settings.json"]


def test_write_launch_files_refuses_inside_cwd(tmp_path):
    work = tmp_path / "work"
    with pytest.raises(UnsafePathError):
        proc.write_launch_files(make_launch(tmp_path, files={work / ".claude" / "settings.json": "{}"}))
    assert not (work / ".claude").exists()
    # Same path reached through a symlinked cwd.
    alias = tmp_path / "alias"
    alias.symlink_to(work)
    with pytest.raises(UnsafePathError):
        proc.write_launch_files(make_launch(tmp_path, cwd=alias, files={work / "x.json": "{}"}))


def test_run_reports_unsafe_launch_files(tmp_path, spawned):
    launch = make_launch(tmp_path, files={tmp_path / "work" / "settings.json": "{}"})
    res = proc.run(launch, JsonAdapter(), deadline_s=5)
    assert not res.spawned and res.stop_reason is StopReason.LAUNCH_FILES
    assert [p.code for p in res.problems] == [pc.LAUNCH_FILES_UNSAFE]
    assert spawned == []


def test_write_launch_files_refuses_symlinked_dir(tmp_path):
    real = tmp_path / "real"
    real.mkdir()
    (tmp_path / "link").symlink_to(real)
    with pytest.raises(UnsafePathError):
        proc.write_launch_files(make_launch(tmp_path, files={tmp_path / "link" / "settings.json": "{}"}))
    assert list(real.iterdir()) == []


def test_write_launch_files_refuses_symlinked_file(tmp_path):
    state = tmp_path / "state"
    state.mkdir()
    target = tmp_path / "precious"
    target.write_text("keep")
    (state / "settings.json").symlink_to(target)
    with pytest.raises(UnsafePathError):
        proc.write_launch_files(make_launch(tmp_path, files={state / "settings.json": "{}"}))
    assert target.read_text() == "keep"


def test_write_launch_files_refuses_relative_paths(tmp_path):
    with pytest.raises(UnsafePathError):
        proc.write_launch_files(make_launch(tmp_path, files={Path("state/settings.json"): "{}"}))
    with pytest.raises(UnsafePathError):
        proc.write_launch_files(make_launch(tmp_path, files={tmp_path / "a" / ".." / "b.json": "{}"}))


def test_spawn_pass_fds(tmp_path):
    read_fd, write_fd = os.pipe()  # O_CLOEXEC: only pass_fds makes it inheritable
    try:
        os.write(write_fd, b"handed\n")
        os.close(write_fd)
        write_fd = -1
        code = f"import os; print(os.read({read_fd}, 64).decode().strip())"
        launch = Launch(argv=(sys.executable, "-c", code), env={"PATH": "/usr/bin:/bin"}, cwd=tmp_path)
        r = proc.spawn(launch, pass_fds=(read_fd,))
        try:
            assert [ln.strip() for ln in r.lines(timeout=10)] == ["handed"]
            assert r.wait(timeout=10) == 0
        finally:
            r.close(timeout=1.0)
        # Without pass_fds the child does not inherit the fd.
        code = (
            f"import os\ntry:\n    os.fstat({read_fd}); print('open')\n"
            "except OSError:\n    print('closed')"
        )
        launch = Launch(argv=(sys.executable, "-c", code), env={"PATH": "/usr/bin:/bin"}, cwd=tmp_path)
        r = proc.spawn(launch)
        try:
            assert [ln.strip() for ln in r.lines(timeout=10)] == ["closed"]
        finally:
            r.wait(timeout=10)
            r.close(timeout=1.0)
    finally:
        os.close(read_fd)
        if write_fd >= 0:
            os.close(write_fd)


@pytest.mark.parametrize("bad", [(0,), (1,), (2,), (-1,), (True,), ("3",)])
def test_spawn_refuses_bad_pass_fds(tmp_path, bad):
    launch = Launch(argv=(sys.executable, "-c", "pass"), env={"PATH": "/usr/bin:/bin"}, cwd=tmp_path)
    with pytest.raises(ValueError):
        proc.spawn(launch, pass_fds=bad)
