"""Tests for orch.runners: R2 docker_local and docker_remote command construction (§7.1 R2, §17.1).

docker and ssh are faked through ``exec_fn``; nothing here talks to a Docker
daemon or a VM. One opt-in test (``ORCH_DOCKER_TESTS=1``) runs a real container.
"""

from __future__ import annotations

import io
import json
import os
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import warnings
from dataclasses import dataclass, field
from pathlib import Path

import pytest

import orch.runners.docker as docker_mod
from orch.checks.criteria import CommandPlan, random_junit_path
from orch.checks.junit import parse_junit
from orch.runners import DockerLocalBackend, R2Job, RemoteDockerBackend, subprocess_exec
from orch.runners.docker import create_args, exec_args
from orch.runners.remote import EXIT_MARKER, check_control_dir

JUNIT = b'<testsuite><testcase classname="a" name="t"/></testsuite>'
REMOTE_DIR = "/tmp/orch-r2.AbCdEf1234"


def make_tar(tmp_path: Path, files: dict[str, bytes] | None = None) -> Path:
    files = files or {"tests/test_a.py": b"def test_a():\n    assert True\n"}
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as tf:
        for name, data in files.items():
            info = tarfile.TarInfo(name)
            info.size = len(data)
            tf.addfile(info, io.BytesIO(data))
    path = tmp_path / "tree.tar"
    path.write_bytes(buf.getvalue())
    return path


def make_job(tmp_path: Path, *plans: CommandPlan, **kw) -> R2Job:
    plans = plans or (CommandPlan(argv=("pytest", "-q"), junit_path="/out/junit-1.xml"),)
    args = dict(
        job_id="A1-acc",
        tree_tar=make_tar(tmp_path),
        commands=plans,
        timeout_s=600,
        memory_mb=2048,
        cpus=2,
        pids_limit=512,
        image="example/r2:1",
    )
    return R2Job(**(args | kw))


#: Remote test commands are wrapped in ``sh -c '<docker ...>; rc=$?; echo <marker>...'``.
_WRAP_SPLIT = "; rc=$?; "


def remote_inner(command: str) -> tuple[str, str | None]:
    """(inner command, nonce) of a remote command string; nonce None when not wrapped."""
    words = shlex.split(command)
    if words[:2] == ["sh", "-c"] and _WRAP_SPLIT in words[2]:
        inner, _, tail = words[2].partition(_WRAP_SPLIT)
        nonce = tail.split(EXIT_MARKER, 1)[1].split(":", 1)[0]
        return inner, nonce
    return command, None


@dataclass
class Call:
    argv: list[str]
    input: bytes | None
    timeout: float
    max_capture: int | None = None

    def docker_args(self) -> list[str]:
        """Arguments after the docker executable, for local and remote calls alike."""
        if self.argv[0] == "ssh":
            words = shlex.split(remote_inner(self.argv[-1])[0])
            return words[1:] if words[0] == "docker" else words
        return self.argv[1:]

    @property
    def nonce(self) -> str | None:
        return remote_inner(self.argv[-1])[1] if self.argv[0] == "ssh" else None


class FakeClock:
    def __init__(self) -> None:
        self.t = 1000.0

    def __call__(self) -> float:
        return self.t


@dataclass
class FakeExec:
    """Answers docker (and ssh-wrapped docker) like a healthy host. Override per subcommand."""

    clock: FakeClock | None = None
    overrides: dict = field(default_factory=dict)
    calls: list[Call] = field(default_factory=list)
    test_seconds: float = 0.0

    def __call__(self, argv, *, input=None, timeout, max_capture=None):
        call = Call(list(argv), input, timeout, max_capture)
        self.calls.append(call)
        rc, out, err = self.answer(call)
        if call.nonce is not None:
            # The VM's shell writes the test command's exit code after it ends.
            err += f"{EXIT_MARKER}{call.nonce}:{rc}\n".encode()
        return rc, out, err

    def answer(self, call: Call) -> tuple[int, bytes, bytes]:
        args = call.docker_args()
        key = self.key(args)
        if key in self.overrides:
            result = self.overrides[key]
            if isinstance(result, BaseException):
                raise result
            if callable(result):
                return result(call)
            return result
        if key == "mktemp":
            return 0, (REMOTE_DIR + "\n").encode(), b""
        if key == "exec-cmd" and self.clock is not None:
            self.clock.t += self.test_seconds
        if key == "exec-head":
            return 0, JUNIT, b""
        if key == "exec-cmd":
            return 0, b"1 passed\n", b""
        return 0, b"", b""

    @staticmethod
    def key(args: list[str]) -> str:
        if args[:2] == ["sh", "-c"] and "find /tmp" in args[2]:
            return "sweep"
        if args[0] != "exec":
            return args[0]
        if "tar" in args:
            return "exec-tar"
        if docker_mod.READER_PROBE_SCRIPT in args:
            return "exec-reader"
        if any("head -c" in a for a in args):
            return "exec-head"
        if any("command -v" in a for a in args):
            return "exec-probe"
        return "exec-cmd"

    def keys(self) -> list[str]:
        return [self.key(c.docker_args()) for c in self.calls]


# ---------------------------------------------------------------------------
# R2Job


@pytest.mark.parametrize("job_id", ["../x", "-x", "a b", "a;b", "", "x" * 64])
def test_job_id_is_validated(tmp_path, job_id):
    with pytest.raises(ValueError):
        make_job(tmp_path, job_id=job_id)


@pytest.mark.parametrize("image", ["--privileged", "-v/:/h", "img with space", "", "img;id"])
def test_image_cannot_be_an_option(tmp_path, image):
    with pytest.raises(ValueError):
        make_job(tmp_path, image=image)


@pytest.mark.parametrize("workdir", ["/", "/tmp", "/out", "/etc/x", "work", "/work/../etc", "/a b"])
def test_workdir_is_validated(tmp_path, workdir):
    with pytest.raises(ValueError):
        make_job(tmp_path, workdir=workdir)


@pytest.mark.parametrize("kw", [{"timeout_s": 0}, {"memory_mb": 10}, {"cpus": 0}, {"pids_limit": 1}])
def test_limits_are_validated(tmp_path, kw):
    with pytest.raises(ValueError):
        make_job(tmp_path, **kw)


# ---------------------------------------------------------------------------
# docker_local


def test_create_flags_are_exact(tmp_path):
    job = make_job(tmp_path, timeout_s=600, memory_mb=2048, cpus=1.5, pids_limit=256)
    assert create_args(job) == [
        "create",
        "--rm",
        "--pull=never",
        "--name",
        "orch-r2-A1-acc",
        "--label",
        "orch.job=A1-acc",
        "--network=none",
        "--user",
        "65534:65534",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
        "--read-only",
        "--init",
        "--tmpfs",
        "/work:rw,exec,nosuid,nodev,uid=65534,gid=65534,mode=0700",
        "--tmpfs",
        "/tmp:rw,exec,nosuid,nodev,mode=1777",
        "--tmpfs",
        "/out:rw,noexec,nosuid,nodev,size=64m,uid=65534,gid=65534,mode=0700",
        "--memory",
        "2048m",
        "--memory-swap",
        "2048m",
        "--cpus",
        "1.5",
        "--pids-limit",
        "256",
        "--workdir",
        "/work",
        "--entrypoint",
        "sleep",
        "example/r2:1",
        "900",
    ]


def test_local_flow_order_and_results(tmp_path):
    fake = FakeExec()
    job = make_job(tmp_path)
    res = DockerLocalBackend(fake).run(job)
    assert res.infra_error is None and res.cleanup_error is None
    assert fake.keys() == [
        "rm", "create", "start", "exec-probe", "exec-reader", "exec-tar", "exec-cmd", "exec-head", "rm",
    ]  # fmt: skip
    assert all(c.argv[0] == "docker" for c in fake.calls)
    # Tree goes in over stdin, extracted as the test user into the workdir.
    tar_call = fake.calls[5]
    assert tar_call.input == job.tree_tar.read_bytes()
    assert tar_call.argv[1:] == [
        "exec", "-i", "--user", "65534:65534", "--workdir", "/work", "orch-r2-A1-acc",
        "tar", "-x", "-f", "-", "-C", "/work",
    ]  # fmt: skip
    head = fake.calls[7].argv
    assert head[-2:] == ["/out/junit-1.xml", str(docker_mod.MAX_JUNIT_BYTES + 1)]
    assert fake.calls[-1].argv == ["docker", "rm", "-f", "orch-r2-A1-acc"]
    (r,) = res.results
    assert r.exit_code == 0 and not r.timed_out and r.junit == JUNIT and r.junit_error is None
    assert r.stdout_tail == "1 passed\n"
    assert parse_junit(r.junit).collected == 1


def test_no_host_env_no_volumes_no_privilege(tmp_path, monkeypatch):
    monkeypatch.setenv("CLAUDE_CODE_OAUTH_TOKEN", "sk-ant-oat01-secret")
    monkeypatch.setenv("GEMINI_API_KEY", "gm-secret")
    fake = FakeExec()
    plan = CommandPlan(
        argv=("npx", "jest"),
        env={"JEST_JUNIT_OUTPUT_FILE": "/out/j.xml", "CI": "true"},
        junit_path="/out/j.xml",
    )
    DockerLocalBackend(fake).run(make_job(tmp_path, plan))
    flat = [a for c in fake.calls for a in c.argv]
    assert not any("secret" in a for a in flat)
    for banned in ("--privileged", "-v", "--volume", "--mount", "--env-file", "--network=host", "--pid=host"):
        assert banned not in flat
    create = next(c.argv for c in fake.calls if c.docker_args()[0] == "create")
    assert "-e" not in create and "--env" not in create
    cmd = next(c.argv for c in fake.calls if FakeExec.key(c.docker_args()) == "exec-cmd")
    assert cmd == ["docker", *exec_args(make_job(tmp_path, plan), plan)]
    env_values = [cmd[i + 1] for i, a in enumerate(cmd) if a == "-e"]
    assert env_values == ["HOME=/tmp", "TMPDIR=/tmp", "JEST_JUNIT_OUTPUT_FILE=/out/j.xml", "CI=true"]
    assert cmd[-3:] == ["orch-r2-A1-acc", "npx", "jest"]


def test_create_failure_is_infra_and_still_removes(tmp_path):
    fake = FakeExec(overrides={"create": (125, b"", b"Unable to find image 'example/r2:1' locally")})
    res = DockerLocalBackend(fake).run(make_job(tmp_path))
    assert res.results == ()
    assert "만들지 못했습니다" in res.infra_error and "Unable to find image" in res.infra_error
    assert fake.keys()[-1] == "rm"


def test_dropped_limits_are_infra(tmp_path):
    warn = b"WARNING: Your kernel does not support memory limit capabilities. Limitation discarded.\n"
    fake = FakeExec(overrides={"create": (0, b"cid\n", warn)})
    res = DockerLocalBackend(fake).run(make_job(tmp_path))
    assert "제한이 걸리지 않습니다" in res.infra_error
    assert "start" not in fake.keys() and fake.keys()[-1] == "rm"


def test_tree_load_failure_is_infra(tmp_path):
    fake = FakeExec(overrides={"exec-tar": (2, b"", b"tar: Unexpected EOF")})
    res = DockerLocalBackend(fake).run(make_job(tmp_path))
    assert "넣지 못했습니다" in res.infra_error
    assert "exec-cmd" not in fake.keys() and fake.keys()[-1] == "rm"


def test_command_timeout_kills_and_removes(tmp_path):
    plans = [CommandPlan(argv=(f"cmd{i}",), junit_path=f"/out/{i}.xml") for i in range(2)]
    fake = FakeExec(overrides={"exec-cmd": TimeoutError()})
    res = DockerLocalBackend(fake).run(make_job(tmp_path, *plans))
    (r,) = res.results
    assert r.timed_out and r.exit_code is None and r.junit is None
    assert fake.keys()[-3:] == ["exec-cmd", "kill", "rm"]
    assert res.infra_error is None


def test_job_deadline_spans_commands(tmp_path):
    clock = FakeClock()
    plans = [CommandPlan(argv=(f"cmd{i}",), junit_path=f"/out/{i}.xml") for i in range(3)]
    fake = FakeExec(clock=clock, test_seconds=100)
    res = DockerLocalBackend(fake, clock=clock).run(make_job(tmp_path, *plans, timeout_s=150))
    timeouts = [c.timeout for c in fake.calls if FakeExec.key(c.docker_args()) == "exec-cmd"]
    assert timeouts == [150, 50]
    assert [r.timed_out for r in res.results] == [False, False, True]
    assert res.results[0].duration_s == 100
    assert fake.keys()[-2:] == ["kill", "rm"]


def test_unexpected_error_still_removes(tmp_path):
    fake = FakeExec(overrides={"start": RuntimeError("boom")})
    with pytest.raises(RuntimeError):
        DockerLocalBackend(fake).run(make_job(tmp_path))
    assert fake.keys()[-1] == "rm"


def test_missing_docker_binary_is_infra(tmp_path):
    def missing(argv, *, input=None, timeout, max_capture=None):
        raise FileNotFoundError(argv[0])

    res = DockerLocalBackend(missing).run(make_job(tmp_path))
    assert "FileNotFoundError" in res.infra_error
    assert "FileNotFoundError" in res.cleanup_error


def test_junit_missing_or_too_large(tmp_path, monkeypatch):
    fake = FakeExec(overrides={"exec-head": (1, b"", b"head: cannot open")})
    (r,) = DockerLocalBackend(fake).run(make_job(tmp_path)).results
    assert r.junit is None and "만들어지지" in r.junit_error

    monkeypatch.setattr(docker_mod, "MAX_JUNIT_BYTES", 10)
    fake = FakeExec(overrides={"exec-head": (0, b"x" * 11, b"")})
    (r,) = DockerLocalBackend(fake).run(make_job(tmp_path)).results
    assert r.junit is None and "상한" in r.junit_error
    head = next(c.argv for c in fake.calls if FakeExec.key(c.docker_args()) == "exec-head")
    assert head[-1] == "11"  # reads at most cap + 1 bytes


def test_junit_read_after_each_command(tmp_path):
    plans = [CommandPlan(argv=(f"cmd{i}",), junit_path=f"/out/{i}.xml") for i in range(2)]
    fake = FakeExec()
    res = DockerLocalBackend(fake).run(make_job(tmp_path, *plans))
    assert fake.keys()[-5:-1] == ["exec-cmd", "exec-head", "exec-cmd", "exec-head"]
    assert [r.argv for r in res.results] == [("cmd0",), ("cmd1",)]


def test_missing_container_on_final_rm_is_fine(tmp_path):
    fake = FakeExec()
    gone = (1, b"", b"Error response from daemon: No such container: orch-r2-A1-acc")
    fake.overrides["rm"] = gone
    res = DockerLocalBackend(fake).run(make_job(tmp_path))
    assert res.cleanup_error is None
    fake = FakeExec(overrides={"rm": (1, b"", b"permission denied")})
    assert "지우지 못했습니다" in DockerLocalBackend(fake).run(make_job(tmp_path)).cleanup_error


def test_describe_local():
    assert DockerLocalBackend(FakeExec()).describe() == {"kind": "docker_local", "docker": ["docker"]}


# ---------------------------------------------------------------------------
# docker_remote


@pytest.fixture
def short_dir():
    """ssh control sockets need a short path; pytest's tmp_path is too long on macOS."""
    d = Path(tempfile.mkdtemp(prefix="orch-t", dir="/tmp"))
    yield d
    shutil.rmtree(d, ignore_errors=True)


def remote(fake, short_dir, **kw) -> RemoteDockerBackend:
    return RemoteDockerBackend("vm1", control_dir=short_dir / "ssh", exec_fn=fake, **kw)


def test_ssh_argv(short_dir):
    b = remote(FakeExec(), short_dir)
    assert b.ssh_argv("echo hi") == [
        "ssh",
        "-o", "BatchMode=yes",
        "-o", "ConnectTimeout=10",
        "-o", "ServerAliveInterval=15",
        "-o", "ControlMaster=auto",
        "-o", f"ControlPath={short_dir}/ssh/ssh-%C",
        "-o", "ControlPersist=60",
        "-o", "ForwardAgent=no",
        "-o", "ForwardX11=no",
        "-o", "ClearAllForwardings=yes",
        "vm1", "--", "echo hi",
    ]  # fmt: skip
    b = remote(FakeExec(), short_dir, identity_file=Path("/keys/orch"))
    argv = b.ssh_argv("x")
    assert argv[argv.index("-i") + 1] == "/keys/orch" and "IdentitiesOnly=yes" in argv


def test_remote_flow(tmp_path, short_dir):
    fake = FakeExec()
    job = make_job(tmp_path)
    res = remote(fake, short_dir).run(job)
    assert res.infra_error is None and res.cleanup_error is None
    assert (short_dir / "ssh").is_dir() and (short_dir / "ssh").stat().st_mode & 0o777 == 0o700
    assert fake.keys() == [
        "sweep",
        "mktemp",
        "cat",
        "rm",
        "create",
        "start",
        "exec-probe",
        "exec-reader",
        "exec-tar",
        "exec-cmd",
        "exec-head",
        "rm",
        "rm",
    ]
    for c in fake.calls:
        assert c.argv[0] == "ssh" and c.argv[-3:-1] == ["vm1", "--"]
    commands = [c.argv[-1] for c in fake.calls]
    assert commands[1] == "mktemp -d /tmp/orch-r2.XXXXXXXXXX"
    assert commands[2] == f"cat > {REMOTE_DIR}/tree.tar" and fake.calls[2].input == job.tree_tar.read_bytes()
    assert commands[8].endswith(f" < {REMOTE_DIR}/tree.tar") and fake.calls[8].input is None
    assert commands[-1] == f"rm -rf -- {REMOTE_DIR}"
    assert res.results[0].junit == JUNIT


def test_remote_quotes_every_argument_in_a_real_shell(tmp_path, short_dir):
    """Run each remote command string through a local /bin/sh standing in for the
    VM's shell; a fake docker records the argv it receives."""
    log = tmp_path / "docker.log"
    fake_docker = tmp_path / "fake_docker.py"
    fake_docker.write_text(
        "import json, sys\n"
        "args = sys.argv[1:]\n"
        "data = sys.stdin.buffer.read() if args[:2] == ['exec', '-i'] else b''\n"
        f"open({str(log)!r}, 'a').write(json.dumps({{'args': args, 'stdin': len(data)}}) + '\\n')\n"
        "if args[0] == 'exec' and 'head' in args:\n"
        '    sys.stdout.write(\'<testsuite><testcase classname="a" name="t"/></testsuite>\')\n'
    )
    work = tmp_path / "cwd"
    work.mkdir()

    def shell(argv, *, input=None, timeout, max_capture=None):
        assert argv[0] == "ssh" and argv[-2] == "--"
        p = subprocess.run(
            ["/bin/sh", "-c", argv[-1]], input=input, capture_output=True, cwd=work, timeout=30
        )
        return p.returncode, p.stdout, p.stderr

    # Injection payloads that would run if unquoted (no stray quote, so a broken
    # quoting still parses and executes them), then quote characters on their own.
    plan = CommandPlan(
        argv=(
            "python",
            "tests/a b.py",
            "$(touch PWNED)",
            "`touch PWNED2`",
            ";",
            "touch",
            "PWNED4",
            "x > y",
            "*",
        ),
        env={"X": "$(touch PWNED3)"},
        junit_path="/out/junit a.xml",
    )
    quotes = CommandPlan(argv=("it's", '"', "\\", "$HOME", "\n"), env={"Y": "'q'"}, junit_path="/out/q.xml")
    job = make_job(tmp_path, plan, quotes)
    backend = RemoteDockerBackend(
        "vm1", control_dir=short_dir / "ssh", exec_fn=shell, docker=(sys.executable, str(fake_docker))
    )
    try:
        res = backend.run(job)
    finally:
        for d in Path("/tmp").glob("orch-r2.*"):
            if (d / "tree.tar").exists() and (d / "tree.tar").read_bytes() == job.tree_tar.read_bytes():
                subprocess.run(["rm", "-rf", str(d)], check=False)
    assert res.infra_error is None and res.cleanup_error is None, res
    assert list(work.iterdir()) == []  # nothing was executed by the shell
    seen = [json.loads(line)["args"] for line in log.read_text().splitlines()]
    assert [a for a in seen if FakeExec.key(a) == "exec-cmd"] == [
        exec_args(job, plan),
        exec_args(job, quotes),
    ]
    tar = next(json.loads(line) for line in log.read_text().splitlines() if "tar" in json.loads(line)["args"])
    assert tar["stdin"] == len(job.tree_tar.read_bytes())
    assert [a[-2] for a in seen if FakeExec.key(a) == "exec-head"] == ["/out/junit a.xml", "/out/q.xml"]
    assert all(r.junit is not None and r.exit_code == 0 for r in res.results)


def test_remote_cleanup_after_failure(tmp_path, short_dir):
    fake = FakeExec(overrides={"create": (125, b"", b"no such image")})
    res = remote(fake, short_dir).run(make_job(tmp_path))
    assert "만들지 못했습니다" in res.infra_error
    assert fake.keys()[-2:] == ["rm", "rm"]
    assert fake.calls[-2].argv[-1] == "docker rm -f orch-r2-A1-acc"
    assert fake.calls[-1].argv[-1] == f"rm -rf -- {REMOTE_DIR}"


def test_remote_bad_mktemp_output_is_never_removed(tmp_path, short_dir):
    fake = FakeExec(overrides={"mktemp": (0, b"/\n", b"")})
    res = remote(fake, short_dir).run(make_job(tmp_path))
    assert "임시 디렉터리" in res.infra_error
    assert not any(c.argv[-1].startswith("rm -rf") for c in fake.calls)


def test_remote_ssh_failure_is_infra(tmp_path, short_dir):
    fake = FakeExec(overrides={"create": (255, b"", b"ssh: connect to host vm1 port 22: Connection refused")})
    res = remote(fake, short_dir).run(make_job(tmp_path))
    assert "ssh" in res.infra_error


def test_remote_exit_255_from_tests_is_not_infra(tmp_path, short_dir):
    """Worker code exiting 255 must stay a test failure, not an uncounted infra error (§5)."""
    fake = FakeExec(overrides={"exec-cmd": (255, b"", b"")})
    res = remote(fake, short_dir).run(make_job(tmp_path))
    assert res.infra_error is None
    assert res.results[0].exit_code == 255


def test_remote_timeout_kills_and_cleans(tmp_path, short_dir):
    fake = FakeExec(overrides={"exec-cmd": TimeoutError()})
    res = remote(fake, short_dir).run(make_job(tmp_path))
    assert res.results[0].timed_out
    assert fake.keys()[-3:] == ["kill", "rm", "rm"]


@pytest.mark.parametrize("target", ["-oProxyCommand=x", "a b", "vm;id", ""])
def test_remote_target_is_validated(tmp_path, target):
    with pytest.raises(ValueError):
        RemoteDockerBackend(target, control_dir=tmp_path, exec_fn=FakeExec())


def test_control_dir_is_validated():
    with pytest.raises(ValueError):
        check_control_dir(Path("rel/ssh"))
    with pytest.raises(ValueError):
        check_control_dir(Path("/a b/ssh"))
    with pytest.raises(ValueError):
        check_control_dir(Path("/x%h/ssh"))
    with pytest.raises(ValueError):
        check_control_dir(Path("/" + "d" * 60))
    assert check_control_dir(Path("/s/ssh")) == Path("/s/ssh")


def test_describe_remote(short_dir):
    assert remote(FakeExec(), short_dir).describe() == {
        "kind": "docker_remote",
        "target": "vm1",
        "docker": ["docker"],
    }


# ---------------------------------------------------------------------------
# subprocess_exec (default exec_fn)


def test_subprocess_exec_env_input_and_tail(monkeypatch):
    monkeypatch.setenv("CLAUDE_CODE_OAUTH_TOKEN", "secret")
    code = "import os,sys; d=sys.stdin.read(); print(sorted(os.environ)); sys.stderr.write('E'*5000 + d)"
    rc, out, err = subprocess_exec([sys.executable, "-c", code], input=b"END", timeout=30, max_capture=100)
    assert rc == 0
    assert b"CLAUDE_CODE_OAUTH_TOKEN" not in out and b"PATH" in out
    assert len(err) == 100 and err.endswith(b"END")


def test_subprocess_exec_timeout_kills():
    started = time.monotonic()
    with pytest.raises(TimeoutError):
        subprocess_exec([sys.executable, "-c", "import time; time.sleep(60)"], timeout=0.5)
    assert time.monotonic() - started < 30


# ---------------------------------------------------------------------------
# Real Docker (opt-in)

#: Any local image with python; ORCH_R2_IMAGE overrides it (R2 uses --pull=never).
DOCKER_IMAGE = os.environ.get("ORCH_R2_IMAGE") or "python:3.12-slim"

JUNIT_WRITER = r"""
import os, socket, sys
checks = {"uid": os.getuid() == 65534, "cwd": os.getcwd() == "/work"}
checks["tree"] = os.path.exists("tests/test_a.py")
try:
    open("/etc/x", "w")
    checks["readonly_root"] = False
except OSError:
    checks["readonly_root"] = True
try:
    socket.create_connection(("1.1.1.1", 53), timeout=2)
    checks["no_network"] = False
except OSError:
    checks["no_network"] = True
checks["no_host_env"] = "CLAUDE_CODE_OAUTH_TOKEN" not in os.environ
cases = "".join(
    f'<testcase classname="r2" name="{k}">' + ("" if v else "<failure message='x'/>") + "</testcase>"
    for k, v in checks.items()
)
open(sys.argv[1], "w").write(f"<testsuite>{cases}</testsuite>")
"""


# The `docker` marker is not registered in pyproject (owned elsewhere); keep the
# selection mark without the unknown-mark warning.
with warnings.catch_warnings():
    warnings.simplefilter("ignore", pytest.PytestUnknownMarkWarning)
    docker_mark = pytest.mark.docker


@docker_mark
@pytest.mark.skipif(
    os.environ.get("ORCH_DOCKER_TESTS") != "1", reason="set ORCH_DOCKER_TESTS=1 to use Docker"
)
def test_real_docker_round_trip(tmp_path, monkeypatch):
    monkeypatch.setenv("CLAUDE_CODE_OAUTH_TOKEN", "not-a-real-token")
    if subprocess.run(["docker", "image", "inspect", DOCKER_IMAGE], capture_output=True).returncode != 0:
        pytest.skip(f"run `docker pull {DOCKER_IMAGE}` first (R2 uses --pull=never)")
    path = random_junit_path()
    plan = CommandPlan(argv=("python", "-c", JUNIT_WRITER, path), junit_path=path)
    job = make_job(tmp_path, plan, job_id=f"t{os.getpid()}", image=DOCKER_IMAGE, timeout_s=120, memory_mb=256)
    res = DockerLocalBackend().run(job)
    assert res.infra_error is None and res.cleanup_error is None, res
    (r,) = res.results
    assert r.exit_code == 0, r.stderr_tail
    report = parse_junit(r.junit)
    assert {c.id: c.status.value for c in report.cases} == {
        f"r2::{k}": "passed" for k in ("uid", "cwd", "tree", "readonly_root", "no_network", "no_host_env")
    }
    left = subprocess.run(
        ["docker", "ps", "-aq", "--filter", f"label=orch.job={job.job_id}"], capture_output=True, text=True
    )
    assert left.stdout.strip() == ""


REMOTE_TARGET = os.environ.get("ORCH_R2_SSH_TARGET", "")


@docker_mark
@pytest.mark.skipif(
    os.environ.get("ORCH_DOCKER_TESTS") != "1" or not REMOTE_TARGET or not os.environ.get("ORCH_R2_IMAGE"),
    reason="set ORCH_DOCKER_TESTS=1, ORCH_R2_SSH_TARGET (a VM that runs docker) and ORCH_R2_IMAGE",
)
def test_real_remote_docker_round_trip(tmp_path, monkeypatch):
    """docker_remote end to end: tree over ssh, container on the VM, JUnit back, nothing left."""
    monkeypatch.setenv("CLAUDE_CODE_OAUTH_TOKEN", "not-a-real-token")
    control = Path(tempfile.mkdtemp(prefix="orch-t-", dir="/tmp"))
    control.chmod(0o700)
    own_dirs: list[str] = []

    def exec_fn(argv, **kw):
        # The job's own remote dir is what its `mktemp -d` printed (R114: other jobs on a
        # shared VM may have their own /tmp/orch-r2.* dirs at the same time).
        rc, out, err = subprocess_exec(argv, **kw)
        if argv and str(argv[-1]).startswith("mktemp"):
            own_dirs.append(out.decode().strip())
        return rc, out, err

    try:
        backend = RemoteDockerBackend(REMOTE_TARGET, control_dir=control, exec_fn=exec_fn)
        path = random_junit_path()
        plan = CommandPlan(argv=("python", "-c", JUNIT_WRITER, path), junit_path=path)
        job = make_job(
            tmp_path, plan, job_id=f"r{os.getpid()}", image=DOCKER_IMAGE, timeout_s=120, memory_mb=256
        )
        res = backend.run(job)
        assert res.infra_error is None and res.cleanup_error is None, res
        (r,) = res.results
        assert r.exit_code == 0, r.stderr_tail
        report = parse_junit(r.junit)
        assert {c.id: c.status.value for c in report.cases} == {
            f"r2::{k}": "passed" for k in ("uid", "cwd", "tree", "readonly_root", "no_network", "no_host_env")
        }
        left = subprocess.run(
            backend.ssh_argv(shlex.join(["docker", "ps", "-aq", "--filter", f"label=orch.job={job.job_id}"])),
            capture_output=True,
            text=True,
            timeout=30,
        )
        assert left.returncode == 0 and left.stdout.strip() == ""
        (own_dir,) = own_dirs
        assert own_dir.startswith("/tmp/orch-r2.")
        tmp_left = subprocess.run(
            backend.ssh_argv(shlex.join(["test", "!", "-e", own_dir])),
            capture_output=True,
            text=True,
            timeout=30,
        )
        assert tmp_left.returncode == 0, f"{own_dir} left on the VM"
    finally:
        subprocess.run(
            ["ssh", "-o", f"ControlPath={control}/ssh-%C", "-O", "exit", REMOTE_TARGET], capture_output=True
        )
        shutil.rmtree(control, ignore_errors=True)
