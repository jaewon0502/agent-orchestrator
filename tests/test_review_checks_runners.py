"""Review fixes in orch.runners (R33, R76, R79, R112). docker and ssh are faked."""

from __future__ import annotations

import os
import shlex
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

import pytest

from orch.checks.criteria import CommandPlan
from orch.runners import DockerLocalBackend
from orch.runners.base import TAIL_BYTES, subprocess_exec
from orch.runners.docker import junit_read_args
from orch.runners.remote import EXIT_MARKER
from test_runners import Call, FakeExec, make_job, remote


@pytest.fixture
def short_dir():
    d = Path(tempfile.mkdtemp(prefix="orch-t", dir="/tmp"))
    yield d
    subprocess.run(["rm", "-rf", str(d)], check=False)


# ---------------------------------------------------------------------------
# R33: an executable missing from the R2 image is infra, found before any worker file is loaded


def test_missing_executable_is_infra_before_the_tree_loads(tmp_path):
    fake = FakeExec(overrides={"exec-probe": (3, b"", b"")})
    plan = CommandPlan(argv=("python", "-m", "pytest"), junit_path="/out/j.xml")
    res = DockerLocalBackend(fake).run(make_job(tmp_path, plan))
    assert res.results == ()
    assert "R2 이미지에 테스트 실행 파일이 없습니다: python" in res.infra_error
    assert "exec-tar" not in fake.keys() and "exec-cmd" not in fake.keys()
    assert fake.keys()[-1] == "rm"


def test_probe_uses_the_command_env_and_skips_relative_paths(tmp_path):
    fake = FakeExec()
    plans = (
        CommandPlan(argv=("npx", "jest"), env={"PATH": "/opt/node/bin"}, junit_path="/out/a.xml"),
        CommandPlan(argv=("npx", "jest", "x"), env={"PATH": "/opt/node/bin"}, junit_path="/out/b.xml"),
        CommandPlan(argv=("./run_tests.sh",), junit_path="/out/c.xml"),
    )
    DockerLocalBackend(fake).run(make_job(tmp_path, *plans))
    probes = [c.argv for c in fake.calls if FakeExec.key(c.docker_args()) == "exec-probe"]
    assert len(probes) == 1  # same executable and env once; ./run_tests.sh needs the tree
    assert "PATH=/opt/node/bin" in probes[0] and probes[0][-1] == "npx"


def test_probe_script_in_a_real_shell():
    script = 'command -v "$1" >/dev/null 2>&1 || exit 3'
    assert subprocess.run(["sh", "-c", script, "sh", "sh"]).returncode == 0
    assert subprocess.run(["sh", "-c", script, "sh", "no-such-tool-orch"]).returncode == 3


def test_remote_missing_executable_is_infra(tmp_path, short_dir):
    fake = FakeExec(overrides={"exec-probe": (3, b"", b"")})
    res = remote(fake, short_dir).run(make_job(tmp_path))
    assert "실행 파일이 없습니다" in res.infra_error
    assert fake.keys()[-2:] == ["rm", "rm"]


# ---------------------------------------------------------------------------
# R76: an ssh drop during a test command is infra, and the container (with the test) is removed


class RawOnCmd(FakeExec):
    """The test command's ssh call returns ``raw`` as is (no exit-code line from the VM)."""

    def __init__(self, raw):
        super().__init__()
        self.raw = raw

    def __call__(self, argv, *, input=None, timeout, max_capture=None):
        call = Call(list(argv), input, timeout, max_capture)
        if FakeExec.key(call.docker_args()) == "exec-cmd":
            self.calls.append(call)
            return self.raw
        return super().__call__(argv, input=input, timeout=timeout, max_capture=max_capture)


def test_remote_ssh_drop_during_a_test_is_infra(tmp_path, short_dir):
    fake = RawOnCmd((255, b"", b"Connection to vm1 closed by remote host.\r\n"))
    res = remote(fake, short_dir).run(make_job(tmp_path))
    assert "ssh 연결이 테스트 도중 끊겼습니다" in res.infra_error
    assert res.results == ()
    # No JUnit read on a dropped connection; the container (with the test) and the dir are removed.
    assert "exec-head" not in fake.keys()
    assert fake.calls[-2].argv[-1] == "docker rm -f orch-r2-A1-acc"


def test_remote_exit_code_comes_from_the_vm_shell(tmp_path, short_dir):
    fake = FakeExec(overrides={"exec-cmd": (255, b"", b"tests said 255\n")})
    res = remote(fake, short_dir).run(make_job(tmp_path))
    assert res.infra_error is None
    (r,) = res.results
    assert r.exit_code == 255 and r.stderr_tail == "tests said 255\n"
    cmd = next(c for c in fake.calls if FakeExec.key(c.docker_args()) == "exec-cmd")
    assert cmd.argv[-1].startswith("sh -c ") and EXIT_MARKER in cmd.argv[-1]


def test_forged_marker_with_another_nonce_is_a_drop(tmp_path, short_dir):
    fake = RawOnCmd((1, b"", f"{EXIT_MARKER}{'0' * 32}:0\n".encode()))
    res = remote(fake, short_dir).run(make_job(tmp_path))
    assert "끊겼습니다" in res.infra_error


def test_marker_wrapper_in_a_real_shell(tmp_path, short_dir):
    """The wrapped command string, run by /bin/sh standing in for the VM's shell."""
    seen = {}

    def shell(argv, *, input=None, timeout, max_capture=None):
        command = argv[-1]
        words = shlex.split(command)
        if words[:2] == ["sh", "-c"] and "; rc=$?; " in words[2]:
            # Replace the docker call with a stand-in that exits 7 and writes to stderr.
            inner = words[2].split("; rc=$?; ", 1)
            fake = f"{shlex.quote(sys.executable)} -c 'import sys; sys.stderr.write(\"boom\"); sys.exit(7)'"
            p = subprocess.run(["sh", "-c", fake + "; rc=$?; " + inner[1]], capture_output=True, timeout=30)
            seen["rc"] = p.returncode
            return p.returncode, p.stdout, p.stderr
        return FakeExec()(argv, input=input, timeout=timeout)

    res = remote(shell, short_dir).run(make_job(tmp_path))
    assert res.infra_error is None, res.infra_error
    (r,) = res.results
    assert r.exit_code == 7 and seen["rc"] == 7 and r.stderr_tail == "boom"


def test_junit_read_timeout_is_infra(tmp_path):
    """The outer limit: docker or ssh did not answer (the read itself is bounded inside)."""
    fake = FakeExec(overrides={"exec-head": TimeoutError()})
    res = DockerLocalBackend(fake).run(make_job(tmp_path))
    assert res.infra_error is not None


def test_junit_read_refuses_a_fifo(tmp_path):
    """A FIFO at the JUnit path is refused at once (a read that hangs anyway ends inside the container)."""
    fifo = tmp_path / "j.xml"
    os.mkfifo(fifo)
    plan = CommandPlan(argv=("x",), junit_path=str(fifo))
    args = junit_read_args(make_job(tmp_path, plan), plan)
    script_and_args = args[args.index("sh") :]
    p = subprocess.run(script_and_args, capture_output=True, timeout=10)
    assert p.returncode == 3 and p.stdout == b""


@pytest.mark.skipif(shutil.which("timeout") is None, reason="needs timeout(1)")
def test_junit_read_reads_a_regular_file(tmp_path):
    """The bounded read (``timeout ... head``, as in the R2 image) returns the file."""
    regular = tmp_path / "r.xml"
    regular.write_bytes(b"<testsuite/>")
    plan = CommandPlan(argv=("x",), junit_path=str(regular))
    args = junit_read_args(make_job(tmp_path, plan), plan)
    p = subprocess.run(args[args.index("sh") :], capture_output=True, timeout=10)
    assert p.returncode == 0 and p.stdout == b"<testsuite/>"


# ---------------------------------------------------------------------------
# R79: stale remote temp dirs are swept before a new one is made


def test_remote_sweeps_stale_temp_dirs_first(tmp_path, short_dir):
    fake = FakeExec()
    remote(fake, short_dir).run(make_job(tmp_path))
    assert fake.keys()[:2] == ["sweep", "mktemp"]
    script = shlex.split(fake.calls[0].argv[-1])[2]
    assert "-name 'orch-r2.??????????'" in script and "-mmin +" in script and "-maxdepth 1" in script


def test_remote_sweep_failure_does_not_fail_the_job(tmp_path, short_dir):
    fake = FakeExec(overrides={"sweep": (1, b"", b"find: permission denied")})
    res = remote(fake, short_dir).run(make_job(tmp_path))
    assert res.infra_error is None and res.results[0].exit_code == 0


# ---------------------------------------------------------------------------
# R112: only a tail of a test command's output is captured


def test_test_commands_capture_only_a_tail(tmp_path, short_dir):
    for backend in (DockerLocalBackend, lambda f: remote(f, short_dir)):
        fake = FakeExec()
        backend(fake).run(make_job(tmp_path))
        caps = {FakeExec.key(c.docker_args()): c.max_capture for c in fake.calls}
        assert caps["exec-cmd"] == TAIL_BYTES
        assert caps["exec-head"] is None  # the JUnit read keeps the large cap


def test_subprocess_exec_tail_cap_bounds_memory():
    code = "import sys; sys.stdout.write('x' * 5_000_000 + 'END')"
    rc, out, _ = subprocess_exec([sys.executable, "-c", code], timeout=60, max_capture=TAIL_BYTES)
    assert rc == 0 and len(out) == TAIL_BYTES and out.endswith(b"END")
