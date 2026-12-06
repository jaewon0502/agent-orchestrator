"""R2 job model and the host-command seam shared by the R2 backends (§7.1 R2, §8.1).

An R2 job is: a tar of the files to test (built by the caller from the
candidate tree), the commands to run (``CommandPlan``, argv only), and the
container limits. A backend returns exit codes, output tails and the JUnit
bytes of each command; the manager never runs worker code itself (§7.1).

Backends reach docker and ssh only through ``exec_fn(argv, *, input=None,
timeout) -> (rc, stdout, stderr)``, which raises ``TimeoutError`` when
``timeout`` passes. Test commands also pass ``max_capture`` (bytes kept per
stream): only a tail of their output is kept, so the manager does not hold
what a chatty test prints. Tests inject a fake and never touch docker or ssh.
"""

from __future__ import annotations

import os
import posixpath
import re
import signal
import subprocess
import threading
import time
from collections.abc import Callable, Sequence
from dataclasses import dataclass, replace
from pathlib import Path
from typing import Protocol

from orch.checks.criteria import CommandPlan

#: exec_fn(argv, *, input=None, timeout[, max_capture]) -> (returncode, stdout, stderr);
#: raises TimeoutError.
ExecFn = Callable[..., tuple[int, bytes, bytes]]

#: Bytes of stdout/stderr kept in a CommandResult.
TAIL_BYTES = 8 * 1024
#: Bytes of each stream ``subprocess_exec`` keeps in memory (the last ones).
MAX_CAPTURE_BYTES = 32 * 1024 * 1024
#: After the process exits, how long to wait for its pipes to close. ssh with
#: ControlPersist can leave a background master holding them.
_PIPE_GRACE_S = 2.0

_JOB_ID = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,62}$")
#: Image reference: no leading '-', so it can never be read as a docker option.
_IMAGE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._/:@+-]{0,254}$")
_WORKDIR = re.compile(r"^/[A-Za-z0-9._/-]{1,200}$")
_SYSTEM_DIRS = frozenset(
    {
        "",
        "out",
        "tmp",
        "proc",
        "sys",
        "dev",
        "etc",
        "usr",
        "bin",
        "sbin",
        "lib",
        "lib64",
        "var",
        "run",
        "root",
    }
)

#: Host environment the docker/ssh client itself may see. Nothing here reaches
#: a container: containers get only the ``-e`` values the backend writes.
_HOST_ENV_KEEP = (
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "XDG_RUNTIME_DIR",
    "DOCKER_HOST",
    "DOCKER_CONTEXT",
    "DOCKER_CONFIG",
    "DOCKER_CERT_PATH",
    "DOCKER_TLS_VERIFY",
    "SSH_AUTH_SOCK",
)


@dataclass(frozen=True, kw_only=True)
class R2Job:
    job_id: str
    tree_tar: Path
    commands: tuple[CommandPlan, ...]
    timeout_s: float
    memory_mb: int
    cpus: float
    pids_limit: int
    image: str  # hosts.toml r2_image: built by the person with the test toolchain
    workdir: str = "/work"

    def __post_init__(self) -> None:
        if not _JOB_ID.match(self.job_id):
            raise ValueError(f"bad job_id {self.job_id!r}")
        if not _IMAGE.match(self.image):
            raise ValueError(f"bad image reference {self.image!r}")
        if not _WORKDIR.match(self.workdir) or ".." in self.workdir.split("/"):
            raise ValueError(f"bad workdir {self.workdir!r}")
        top = posixpath.normpath(self.workdir).split("/")[1]
        if top in _SYSTEM_DIRS:
            raise ValueError(f"workdir must not be under /{top} (it becomes a tmpfs)")
        if self.timeout_s <= 0 or self.memory_mb < 64 or self.cpus <= 0 or self.pids_limit < 16:
            raise ValueError("timeout_s, memory_mb (>= 64), cpus and pids_limit (>= 16) must be positive")
        object.__setattr__(self, "commands", tuple(self.commands))
        object.__setattr__(self, "tree_tar", Path(self.tree_tar))


@dataclass(frozen=True, kw_only=True)
class CommandResult:
    argv: tuple[str, ...]
    exit_code: int | None  # None: timed out or never started
    timed_out: bool
    junit: bytes | None
    stdout_tail: str
    stderr_tail: str
    duration_s: float
    #: Why ``junit`` is None although the command ran (missing, too large). Korean.
    junit_error: str | None = None


@dataclass(frozen=True, kw_only=True)
class R2Result:
    job_id: str
    results: tuple[CommandResult, ...]
    #: The backend failed (docker or ssh), not the tests. Not a task failure (§5). Korean.
    infra_error: str | None = None
    #: The container or remote temp dir could not be removed. Results stay valid. Korean.
    cleanup_error: str | None = None


class R2Backend(Protocol):
    def run(self, job: R2Job) -> R2Result: ...

    def describe(self) -> dict[str, object]: ...


#: The result of a job ended (or never started) by a stop request (§11.2). Korean.
STOPPED_KO = "정지 요청으로 검사를 멈췄습니다"
#: How often a running job looks at its stop request.
STOP_POLL_S = 0.2


class StopFlag(Protocol):
    def is_set(self) -> bool: ...


class StoppableBackend:
    """An R2 backend whose jobs end when ``stop`` is set (§11.2 full stop: "실행 중
    원격 작업 취소"; also a card stop and the manager's shutdown).

    A job asked after the stop does not start. A running job is cancelled through
    the backend's ``cancel(job_id)`` (docker kill; the backend's own cleanup still
    runs), from a small watcher thread, so the thread that set the stop never waits
    on docker or ssh. A result that ends after the stop is an infra error, never a
    task failure: worker code killed half-way says nothing about the change.
    """

    def __init__(self, backend: R2Backend, stop: StopFlag, *, poll_s: float = STOP_POLL_S) -> None:
        self.backend = backend
        self.stop = stop
        self.poll_s = poll_s

    def describe(self) -> dict[str, object]:
        return self.backend.describe()

    def run(self, job: R2Job) -> R2Result:
        if self.stop.is_set():
            return R2Result(job_id=job.job_id, results=(), infra_error=STOPPED_KO)
        done = threading.Event()

        def watch() -> None:
            while not done.wait(self.poll_s):
                if self.stop.is_set():
                    cancel = getattr(self.backend, "cancel", None)
                    if cancel is not None:
                        try:
                            cancel(job.job_id)
                        except Exception:  # the job's own timeout and cleanup still apply
                            pass
                    return

        watcher = threading.Thread(target=watch, name=f"orch-r2-stop-{job.job_id}", daemon=True)
        watcher.start()
        try:
            result = self.backend.run(job)
        finally:
            done.set()
        if self.stop.is_set() and result.infra_error is None:
            result = replace(result, infra_error=STOPPED_KO)
        return result


def tail_text(data: bytes, limit: int = TAIL_BYTES) -> str:
    return data[-limit:].decode("utf-8", errors="replace")


# ---------------------------------------------------------------------------
# Default exec_fn


class _Tail:
    """Keeps the last ``limit`` bytes written."""

    def __init__(self, limit: int) -> None:
        self.limit = limit
        self.buf = bytearray()

    def add(self, chunk: bytes) -> None:
        self.buf += chunk
        if len(self.buf) > self.limit:
            del self.buf[: len(self.buf) - self.limit]


def _pump(stream, sink: _Tail) -> None:
    try:
        while chunk := stream.read(65536):
            sink.add(chunk)
    except (OSError, ValueError):
        pass


def _feed(stream, data: bytes) -> None:
    try:
        stream.write(data)
    except (BrokenPipeError, OSError, ValueError):
        pass
    finally:
        try:
            stream.close()
        except OSError:
            pass


def host_env() -> dict[str, str]:
    """The allowlisted host environment for the docker/ssh client (no credentials)."""
    return {k: os.environ[k] for k in _HOST_ENV_KEEP if k in os.environ}


def subprocess_exec(
    argv: Sequence[str],
    *,
    input: bytes | None = None,
    timeout: float,
    max_capture: int = MAX_CAPTURE_BYTES,
) -> tuple[int, bytes, bytes]:
    """Run a host command (docker or ssh) with an allowlisted env.

    Keeps the last ``max_capture`` bytes of each stream. On timeout kills the
    command's process group and raises ``TimeoutError``. A container or remote
    process the command started keeps running; the backend removes it.
    """
    proc = subprocess.Popen(
        list(argv),
        stdin=subprocess.PIPE if input is not None else subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=host_env(),
        start_new_session=True,
        close_fds=True,
    )
    out, err = _Tail(max_capture), _Tail(max_capture)
    threads = [
        threading.Thread(target=_pump, args=(proc.stdout, out), daemon=True),
        threading.Thread(target=_pump, args=(proc.stderr, err), daemon=True),
    ]
    if input is not None:
        threads.append(threading.Thread(target=_feed, args=(proc.stdin, input), daemon=True))
    for t in threads:
        t.start()
    try:
        rc = proc.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass
        proc.wait()
        for t in threads:
            t.join(_PIPE_GRACE_S)
        raise TimeoutError(f"{argv[0]} did not finish in {timeout:.0f}s") from None
    for t in threads:
        t.join(_PIPE_GRACE_S)
    return rc, bytes(out.buf), bytes(err.buf)


class Runner:
    """Base for backends: an injectable ``exec_fn`` and clock."""

    def __init__(self, exec_fn: ExecFn | None = None, *, clock: Callable[[], float] = time.monotonic) -> None:
        self.exec_fn: ExecFn = exec_fn or subprocess_exec
        self.clock = clock

    def exec(
        self,
        argv: Sequence[str],
        *,
        input: bytes | None = None,
        timeout: float,
        max_capture: int | None = None,
    ) -> tuple[int, bytes, bytes]:
        if max_capture is None:
            return self.exec_fn(list(argv), input=input, timeout=timeout)
        return self.exec_fn(list(argv), input=input, timeout=timeout, max_capture=max_capture)
