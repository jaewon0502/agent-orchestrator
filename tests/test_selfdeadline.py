"""orch.selfdeadline with real processes and the fake CLI (DESIGN §2.1, §7.3, §14 P1a).

"관리 프로그램을 멈춰도 작업자가 마감에 스스로 끝난다": the wrapper ends the whole
worker group at its own deadline, or as soon as the manager (its parent) is gone,
and leaves nothing running. Waits poll with generous bounds; no fixed sleeps decide
a result.
"""

from __future__ import annotations

import contextlib
import json
import os
import signal
import subprocess
import sys
import time
from pathlib import Path

import pytest

from orch import selfdeadline
from orch.selfdeadline import UsageError, parse_args

SCRIPT = Path(selfdeadline.__file__).resolve()
FAKE = Path(__file__).resolve().parent / "fakes" / "fake_cli.py"
BASE_ENV = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "FAKE_MAX_LIFETIME": "20"}


def wrapper_argv(report: Path, *, deadline: float, parent: int | str, grace: float = 0.3, cmd=None):
    return [
        sys.executable,
        "-I",
        "-S",
        str(SCRIPT),
        "--deadline",
        f"{deadline:.3f}",
        "--parent",
        str(parent),
        "--report",
        str(report),
        "--grace",
        str(grace),
        "--",
        *(cmd or [sys.executable, str(FAKE)]),
    ]


def wait_until(pred, timeout: float = 15.0, what: str = "condition"):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        value = pred()
        if value:
            return value
        time.sleep(0.02)
    raise AssertionError(f"timed out waiting for {what}")


def alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def group_alive(pgid: int) -> bool:
    try:
        os.killpg(pgid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True  # macOS: a group of zombies answers EPERM
    return True


def report(path: Path) -> dict | None:
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None


def child_pid_from(text: str) -> int:
    for line in text.splitlines():
        with contextlib.suppress(ValueError):
            obj = json.loads(line)
            if isinstance(obj, dict) and obj.get("type") == "child":
                return obj["pid"]
    raise AssertionError("no child line")


@pytest.fixture
def groups():
    """Process groups a test started; any still alive at the end fail the test."""
    started: list[int] = []
    yield started
    leaked = []
    for pgid in started:
        end = time.monotonic() + 3
        while group_alive(pgid) and time.monotonic() < end:  # zombies awaiting their reaper
            time.sleep(0.02)
        if group_alive(pgid):
            leaked.append(pgid)
            with contextlib.suppress(OSError):
                os.killpg(pgid, signal.SIGKILL)
    assert not leaked, f"process groups left running: {leaked}"


def start(tmp_path: Path, groups: list[int], *, deadline: float, grace: float = 0.3, cmd=None, **fake):
    rep = tmp_path / "report.json"
    out = tmp_path / "stdout.txt"
    env = dict(BASE_ENV)
    env.update({f"FAKE_{k.upper()}": str(v) for k, v in fake.items()})
    with open(out, "wb") as f:
        p = subprocess.Popen(
            wrapper_argv(rep, deadline=deadline, parent=os.getpid(), grace=grace, cmd=cmd),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=f,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
    groups.append(p.pid)
    return p, rep, out


# --------------------------------------------------------------------------- argument parsing


def test_parse_args():
    o = parse_args(
        ["--deadline", "12.5", "--parent", "42", "--report", "/r.json", "--unset", "A", "--setenv", "B=x=y"]
        + ["--", "cli", "-p", "--", "x"]
    )
    assert (o.deadline, o.parent, o.report, o.grace) == (12.5, 42, "/r.json", selfdeadline.DEFAULT_GRACE_S)
    assert o.argv == ["cli", "-p", "--", "x"]  # only the first -- belongs to the wrapper
    assert o.unset == ("A",) and o.setenv == (("B", "x=y"),)


@pytest.mark.parametrize(
    "args",
    [
        ["--deadline", "1", "--parent", "42", "--report", "/r"],  # no --
        ["--deadline", "1", "--parent", "42", "--report", "/r", "--"],  # no command
        ["--parent", "42", "--report", "/r", "--", "x"],  # no deadline
        ["--deadline", "1", "--parent", "1", "--report", "/r", "--", "x"],  # launchd as parent
        ["--deadline", "1", "--parent", "42", "--report", "rel.json", "--", "x"],  # relative report
        ["--deadline", "nan", "--parent", "42", "--report", "/r", "--", "x"],
        ["--deadline", "1", "--deadline", "2", "--parent", "42", "--report", "/r", "--", "x"],
        ["--deadline", "1", "--parent", "42", "--report", "/r", "--grace", "-1", "--", "x"],
        ["--deadline", "1", "--parent", "42", "--report", "/r", "--bogus", "1", "--", "x"],
        ["--deadline", "1", "--parent", "42", "--report", "/r", "--setenv", "NOEQ", "--", "x"],
        ["--deadline", "1", "--parent", "42", "--report", "/r", "--grace"],
    ],
)
def test_parse_args_refuses(args):
    with pytest.raises(UsageError):
        parse_args(args)


def test_usage_error_exit_code(tmp_path):
    res = subprocess.run([sys.executable, "-I", "-S", str(SCRIPT), "--parent", "42"], capture_output=True)
    assert res.returncode == selfdeadline.EXIT_USAGE
    assert b"selfdeadline: usage" in res.stderr and res.stdout == b""


# --------------------------------------------------------------------------- pass-through


def test_normal_exit_passes_code_and_stdout(tmp_path, groups):
    fixture = tmp_path / "f.jsonl"
    fixture.write_text('{"type": "a"}\n{"type": "b"}\n', encoding="utf-8")
    p, rep, out = start(tmp_path, groups, deadline=time.time() + 60, fixture=fixture, exit=3)
    assert p.wait(15) == 3
    assert out.read_text(encoding="utf-8") == '{"type": "a"}\n{"type": "b"}\n'  # the wrapper adds nothing
    r = report(rep)
    assert r["reason"] == "child_exit" and r["child_exit"] == 3 and r["signal"] is None
    assert r["parent_gone"] is False and r["wrapper_pid"] == p.pid
    assert oct(rep.stat().st_mode & 0o777) == "0o600"
    assert not group_alive(p.pid)


def test_child_signal_death_is_reraised(tmp_path, groups):
    p, rep, _ = start(tmp_path, groups, deadline=time.time() + 60, sleep=20)
    r = wait_until(lambda: (x := report(rep)) and x.get("child_pid") and x, what="running report")
    assert r["reason"] == "running"
    os.kill(r["child_pid"], signal.SIGTERM)
    assert p.wait(15) == -signal.SIGTERM
    r = report(rep)
    assert r["reason"] == "child_exit" and r["signal"] == signal.SIGTERM and r["child_exit"] is None


def test_environment_passes_exactly(tmp_path, groups):
    """The CLI gets the launch environment, without the interpreter's own additions."""
    rep = tmp_path / "r.json"
    argv = wrapper_argv(rep, deadline=time.time() + 60, parent=os.getpid(), cmd=["/usr/bin/env"])
    sep = argv.index("--")
    argv[sep:sep] = ["--unset", "LC_CTYPE", "--unset", "__CF_USER_TEXT_ENCODING", "--setenv", "LANG=C"]
    p = subprocess.Popen(
        argv, env={"PATH": "/usr/bin:/bin", "ONLY": "1"}, stdout=subprocess.PIPE, start_new_session=True
    )
    groups.append(p.pid)
    out, _ = p.communicate(timeout=15)
    assert p.returncode == 0
    assert sorted(out.decode().splitlines()) == ["LANG=C", "ONLY=1", "PATH=/usr/bin:/bin"]


def test_manager_sigint_is_forwarded(tmp_path, groups):
    """proc.terminate sends SIGINT to the leader only; the wrapper passes it to the CLI."""
    line = '{"type": "result", "text": "interrupted"}'
    ready = tmp_path / "ready.jsonl"
    ready.write_text('{"type": "ready"}\n', encoding="utf-8")
    p, rep, out = start(
        tmp_path, groups, deadline=time.time() + 60, sleep=20, sigint_line=line, fixture=ready
    )
    # The fake prints its fixture after installing its SIGINT handler.
    wait_until(lambda: "ready" in out.read_text(encoding="utf-8"), what="fake ready")
    os.kill(p.pid, signal.SIGINT)
    assert p.wait(15) == 130  # fake_cli exits 130 on SIGINT
    assert out.read_text(encoding="utf-8").splitlines() == ['{"type": "ready"}', line]
    r = report(rep)
    assert r["reason"] == "child_exit" and r["child_exit"] == 130 and r["forwarded"] == ["SIGINT"]


def test_spawn_failure(tmp_path, groups):
    p, rep, _ = start(tmp_path, groups, deadline=time.time() + 60, cmd=[str(tmp_path / "missing-cli")])
    _, err = p.communicate(timeout=15)
    assert p.returncode == selfdeadline.EXIT_SPAWN_FAILED
    assert b"cannot start" in err
    assert report(rep)["reason"] == "spawn_failed"


# --------------------------------------------------------------------------- own deadline


def test_deadline_stops_cli_that_honors_sigint_and_kills_grandchild(tmp_path, groups):
    """A manager that never stops the worker: it still ends at its own deadline."""
    line = '{"type": "result", "text": "interrupted"}'
    p, rep, out = start(
        tmp_path, groups, deadline=time.time() + 1.5, sleep=20, spawn_child=1, sigint_line=line
    )
    p.wait(15)
    assert p.returncode == -signal.SIGKILL  # the final group kill ends the wrapper too, last
    grandchild = child_pid_from(out.read_text(encoding="utf-8"))
    wait_until(lambda: not alive(grandchild), what="grandchild gone")
    assert line in out.read_text(encoding="utf-8")
    r = report(rep)
    assert r["reason"] == "deadline" and r["stages"] == ["sigint"] and r["child_exit"] == 130
    wait_until(lambda: not group_alive(p.pid), what="group empty")


def test_deadline_escalates_to_sigterm_and_sigkill(tmp_path, groups):
    p, rep, out = start(
        tmp_path,
        groups,
        deadline=time.time() + 1.5,
        grace=0.3,
        sleep=20,
        spawn_child=1,
        ignore_sigint=1,
        ignore_sigterm=1,  # inherited by the grandchild too
    )
    p.wait(15)
    assert p.returncode == -signal.SIGKILL
    grandchild = child_pid_from(out.read_text(encoding="utf-8"))
    wait_until(lambda: not alive(grandchild), what="grandchild gone")
    r = report(rep)
    assert r["reason"] == "deadline" and r["stages"] == ["sigint", "sigterm", "sigkill"]
    assert r["signal"] == signal.SIGKILL
    wait_until(lambda: not group_alive(p.pid), what="group empty")


# --------------------------------------------------------------------------- parent gone


_PARENT_SCRIPT = """
import json, os, subprocess, sys
argv = json.loads(sys.argv[1])
argv[argv.index("PARENT")] = str(os.getpid())
with open(sys.argv[2], "wb") as out:
    p = subprocess.Popen(argv, env=json.loads(sys.argv[3]), stdin=subprocess.DEVNULL, stdout=out,
                         stderr=subprocess.DEVNULL, start_new_session=True)
print(p.pid, flush=True)
sys.stdin.read()  # wait until killed
"""


@pytest.mark.parametrize("ignore_sigint", [False, True])
def test_parent_gone_ends_the_group(tmp_path, groups, ignore_sigint):
    """A stopped (dead) manager: the wrapper notices within about a second and cleans up."""
    rep = tmp_path / "r.json"
    out = tmp_path / "out.txt"
    env = dict(BASE_ENV, FAKE_SLEEP="20", FAKE_SPAWN_CHILD="1")
    if ignore_sigint:
        env["FAKE_IGNORE_SIGINT"] = "1"
    argv = wrapper_argv(rep, deadline=time.time() + 60, parent="PARENT", grace=0.3)
    manager = subprocess.Popen(
        [sys.executable, "-I", "-S", "-c", _PARENT_SCRIPT, json.dumps(argv), str(out), json.dumps(env)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        start_new_session=True,
    )
    groups.append(manager.pid)
    assert manager.stdout is not None
    wrapper = int(manager.stdout.readline())
    groups.append(wrapper)
    wait_until(lambda: (x := report(rep)) and x.get("child_pid"), what="running report")
    grandchild = wait_until(lambda: _maybe_child(out), what="grandchild line")

    manager.kill()
    manager.wait(10)
    manager.stdin.close()
    manager.stdout.close()

    wait_until(lambda: not alive(wrapper), what="wrapper gone")
    wait_until(lambda: not alive(grandchild), what="grandchild gone")
    wait_until(lambda: not group_alive(wrapper), what="worker group empty")
    r = report(rep)
    assert r["reason"] == "parent_gone"
    assert r["stages"] == (["sigint", "sigterm"] if ignore_sigint else ["sigint"])


def _maybe_child(out: Path) -> int | None:
    try:
        return child_pid_from(out.read_text(encoding="utf-8"))
    except (OSError, AssertionError):
        return None


_NOT_LEADER_SCRIPT = """
import json, os, subprocess, sys
argv = json.loads(sys.argv[1])
argv[argv.index("PARENT")] = str(os.getpid())
p = subprocess.Popen(argv, env=json.loads(sys.argv[2]), stdin=subprocess.DEVNULL,
                     stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)  # same group as this script
print(p.wait(), flush=True)
print("caller alive", flush=True)
"""


def test_wrapper_that_is_not_group_leader_never_signals_the_callers_group(tmp_path, groups):
    """Started without its own session, the wrapper stops only its CLI, not its caller."""
    rep = tmp_path / "r.json"
    env = dict(BASE_ENV, FAKE_SLEEP="20", FAKE_IGNORE_SIGINT="1")
    argv = wrapper_argv(rep, deadline=time.time() + 1.5, parent="PARENT", grace=0.3)
    caller = subprocess.Popen(
        [sys.executable, "-I", "-S", "-c", _NOT_LEADER_SCRIPT, json.dumps(argv), json.dumps(env)],
        stdout=subprocess.PIPE,
        start_new_session=True,
    )
    groups.append(caller.pid)
    out, _ = caller.communicate(timeout=20)
    lines = out.decode().splitlines()
    assert lines[-1] == "caller alive"
    assert int(lines[0]) == -signal.SIGTERM  # the CLI ignored SIGINT and died of the plain SIGTERM
    r = report(rep)
    assert r["reason"] == "deadline" and r["stages"] == ["sigint", "sigterm"]
