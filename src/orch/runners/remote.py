"""docker_remote, minimal P1a round trip (§14 P1a, §17.1 docker_remote).

Same container recipe as docker_local (orch.runners.docker), run on one
pre-provisioned VM named statically in hosts.toml. The manager talks to it
only over ssh:

    ssh -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15
        -o ControlMaster=auto -o ControlPath=<state>/ssh-%C -o ControlPersist=60
        [hardening] <target> -- <one command string>

ssh always hands the command to the remote shell, so every remote command
string is built with ``shlex.quote`` on every argument (``shlex.join``); the
only unquoted shell syntax is a ``<``/``>`` redirection whose path is itself
quoted, and ``sh -c`` scripts that are themselves fixed strings. Round trip:
``mktemp -d`` on the VM, tree tar over ssh stdin into it, container from it,
JUnit bytes back over ssh stdout, then the container and the temp dir are
removed whatever happened.

ssh exits 255 both when ssh fails and when a test exits 255 on purpose, so a
test command's exit code comes from the VM's own shell instead: ``sh -c
'<docker exec ...>; echo <marker><nonce>:$?'`` writes it to stderr after the
command ended, with a nonce the manager makes per call (code in the
container cannot see the VM's process list, so it cannot forge the line). A
test command without that line lost its ssh connection: an infra error, and
the container (and the test still running in it) is removed.
P1a-DEFAULT: before ``mktemp`` each job removes ``/tmp/orch-r2.*`` dirs older
than ``STALE_DIR_MINUTES`` that an earlier cleanup could not remove (a temp
dir is only read while its tree loads, within minutes of its creation).

P1a-DEFAULT: P1a connects as the hosts.toml ``ssh_target`` account, which
must be able to run docker (rootless docker per §17.1 is recommended: a docker
group member is root on the VM). The restricted ``orch-mgr`` account with
``restrict,command=`` and the root-owned ``orch-agent-ctl`` helper (§17.1,
§19.4 item 3) are P1c; so are registration checks, remote admission and
ssh-drop tests (§14 P1a).
P1a-DEFAULT: hardening options added to the ssh argv: no agent, X11 or port
forwarding (a VM root must not reach the Mac's agent).
"""

from __future__ import annotations

import os
import re
import secrets
import shlex
import time
from collections.abc import Callable, Sequence
from pathlib import Path

from orch.runners.base import TAIL_BYTES, ExecFn
from orch.runners.docker import (
    CONTROL_TIMEOUT_S,
    LOAD_TIMEOUT_S,
    STAGE_SSH,
    DockerFlow,
    InfraError,
    JobContext,
    Preflight,
    load_args,
    read_tree,
)

#: ``mktemp -d`` template on the VM; its output must match _REMOTE_DIR before
#: anything (``rm -rf`` included) uses it.
REMOTE_TMP_TEMPLATE = "/tmp/orch-r2.XXXXXXXXXX"
_REMOTE_DIR = re.compile(r"^/tmp/orch-r2\.[A-Za-z0-9]{10}$")
TREE_NAME = "tree.tar"
#: ssh exits 255 when ssh itself failed (connection, auth, host key).
SSH_FAILED = 255
#: Prefix of the exit-code line the VM's shell writes after a test command.
EXIT_MARKER = "orch-r2-exit:"
_EXIT_LINE = re.compile(re.escape(EXIT_MARKER.encode()) + rb"([0-9a-f]{32}):(\d{1,3})\n?\Z")
#: Remote temp dirs older than this are left over from a failed cleanup.
STALE_DIR_MINUTES = 120
_SWEEP_SCRIPT = (
    "find /tmp -maxdepth 1 -type d -name 'orch-r2.??????????' "
    f"-mmin +{STALE_DIR_MINUTES} -exec rm -rf -- {{}} + 2>/dev/null; exit 0"
)

_TARGET = re.compile(r"^[A-Za-z0-9_][A-Za-z0-9_.@:\[\]-]{0,253}$")
#: macOS sun_path is 104 bytes. ssh first binds "<ControlPath>.<16 random chars>".
_SUN_PATH_MAX = 104
_CONTROL_SOCKET_LEN = len("/ssh-") + 40 + 17  # %C is a 40-char hex hash


def check_control_dir(control_dir: Path) -> Path:
    """ControlPath goes into an ``-o`` value and a unix socket name: absolute,
    no whitespace, quotes or ``%``, and short enough for the socket."""
    text = os.fspath(control_dir)
    if not os.path.isabs(text) or re.search(r"[\s\"'%\\]", text):
        raise ValueError("control_dir must be an absolute path without spaces, quotes or '%'")
    if len(os.fsencode(text)) + _CONTROL_SOCKET_LEN >= _SUN_PATH_MAX:
        raise ValueError(f"control_dir is too long for an ssh control socket: {text}")
    return Path(text)


class RemoteDockerBackend(DockerFlow):
    kind = "docker_remote"

    def __init__(
        self,
        target: str,
        *,
        control_dir: Path,
        exec_fn: ExecFn | None = None,
        clock: Callable[[], float] = time.monotonic,
        docker: Sequence[str] = ("docker",),
        identity_file: Path | None = None,
        connect_timeout_s: int = 10,
    ) -> None:
        super().__init__(exec_fn, clock=clock, docker=docker)
        if not _TARGET.match(target):
            raise ValueError(f"bad ssh target {target!r}")
        self.target = target
        self.control_dir = check_control_dir(control_dir)
        self.identity_file = identity_file
        self.connect_timeout_s = int(connect_timeout_s)

    def describe(self) -> dict[str, object]:
        return {"kind": self.kind, "target": self.target, "docker": list(self.docker)}

    def preflight(
        self, image: str, *, heads: Sequence[str] = (), tmp_dir: Path | str | None = None
    ) -> Preflight:
        """``DockerFlow.preflight`` over ssh (``BatchMode``, the same options as a job): an
        ssh failure is the ``ssh`` step, and ``rootless`` says whether the VM's docker
        makes the ssh account root there (§17.1)."""
        try:
            self.control_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        except OSError as e:
            return Preflight(
                ok=False,
                stage=STAGE_SSH,
                detail_ko=f"ssh 제어 디렉터리를 만들지 못했습니다 ({type(e).__name__})",
            )
        return super().preflight(image, heads=heads, tmp_dir=tmp_dir)

    def ssh_argv(self, command: str) -> list[str]:
        argv = [
            "ssh",
            "-o",
            "BatchMode=yes",
            "-o",
            f"ConnectTimeout={self.connect_timeout_s}",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ControlMaster=auto",
            "-o",
            f"ControlPath={self.control_dir}/ssh-%C",
            "-o",
            "ControlPersist=60",
            "-o",
            "ForwardAgent=no",
            "-o",
            "ForwardX11=no",
            "-o",
            "ClearAllForwardings=yes",
        ]
        if self.identity_file is not None:
            argv += ["-i", os.fspath(self.identity_file), "-o", "IdentitiesOnly=yes"]
        return [*argv, self.target, "--", command]

    def _ssh(self, command: str, *, input: bytes | None = None, timeout: float) -> tuple[int, bytes, bytes]:
        """255 means ssh failed (test commands go through ``_test_command`` instead)."""
        rc, out, err = self.exec(self.ssh_argv(command), input=input, timeout=timeout)
        if rc == SSH_FAILED:
            raise InfraError("원격 실행 장소에 ssh로 연결하지 못했습니다")
        return rc, out, err

    def _test_command(self, command: str, *, timeout: float) -> tuple[int, bytes, bytes]:
        """Run a test command; its exit code comes from the marker line (module docstring).

        Worker code could exit 255 on purpose to turn its own failure into an
        uncounted infra error (§5), so ssh's exit code is never read here.
        """
        nonce = secrets.token_hex(16)
        script = f'{command}; rc=$?; echo "{EXIT_MARKER}{nonce}:$rc" >&2; exit $rc'
        rc, out, err = self.exec(
            self.ssh_argv(shlex.join(["sh", "-c", script])), timeout=timeout, max_capture=TAIL_BYTES
        )
        m = _EXIT_LINE.search(err)
        if m is None or m.group(1).decode() != nonce:
            raise InfraError("원격 실행 장소와의 ssh 연결이 테스트 도중 끊겼습니다")
        return int(m.group(2)), out, err[: m.start()]

    # -- hooks -------------------------------------------------------------

    def _docker(
        self,
        ctx: JobContext,
        args: Sequence[str],
        *,
        input: bytes | None = None,
        timeout: float,
        test_command: bool = False,
    ) -> tuple[int, bytes, bytes]:
        command = shlex.join([*self.docker, *args])
        if test_command:
            if input is not None:
                raise ValueError("a test command gets no stdin")
            return self._test_command(command, timeout=timeout)
        return self._ssh(command, input=input, timeout=timeout)

    def _prepare(self, ctx: JobContext) -> None:
        self.control_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        self._ssh(shlex.join(["sh", "-c", _SWEEP_SCRIPT]), timeout=CONTROL_TIMEOUT_S)
        rc, out, _ = self._ssh(shlex.join(["mktemp", "-d", REMOTE_TMP_TEMPLATE]), timeout=CONTROL_TIMEOUT_S)
        path = out.decode("utf-8", errors="replace").strip()
        if rc != 0 or not _REMOTE_DIR.match(path):
            raise InfraError("원격 임시 디렉터리를 만들지 못했습니다")
        ctx.remote_dir = path
        data = read_tree(ctx.job)
        rc, _, _ = self._ssh(
            "cat > " + shlex.quote(f"{path}/{TREE_NAME}"), input=data, timeout=LOAD_TIMEOUT_S
        )
        if rc != 0:
            raise InfraError("테스트할 파일을 원격 실행 장소로 보내지 못했습니다")

    def _load_tree(self, ctx: JobContext) -> tuple[int, bytes, bytes]:
        assert ctx.remote_dir is not None
        command = (
            shlex.join([*self.docker, *load_args(ctx.job)])
            + " < "
            + shlex.quote(f"{ctx.remote_dir}/{TREE_NAME}")
        )
        return self._ssh(command, timeout=LOAD_TIMEOUT_S)

    def _finish(self, ctx: JobContext) -> str | None:
        if ctx.remote_dir is None:
            return None
        try:
            rc, _, _ = self._ssh(shlex.join(["rm", "-rf", "--", ctx.remote_dir]), timeout=CONTROL_TIMEOUT_S)
        except InfraError:
            rc = SSH_FAILED
        if rc != 0:
            return "원격 임시 디렉터리를 지우지 못했습니다"
        return None
