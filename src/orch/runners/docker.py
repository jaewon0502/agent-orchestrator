"""docker_local R2 backend: one throwaway container per job (§7.1 R2, §8.1, §17.1).

Container recipe (also used by docker_remote, orch.runners.remote):
- ``--network=none``, ``--user 65534:65534``, ``--cap-drop=ALL``,
  ``--security-opt=no-new-privileges``, ``--read-only`` root, no volumes, no
  env from the host, never ``--privileged``; memory (swap = memory), CPU and
  pid limits; ``--pull=never`` (the image is the person's ``r2_image``).
- Writable places are tmpfs: the workdir (owned by the test user, exec
  allowed so build outputs can run), ``/tmp`` (exec allowed: go test builds
  and runs its test binary there) and ``/out`` (JUnit files, size-capped).
- The entrypoint is ``sleep <job timeout + margin>`` under ``--init``, and the
  container is ``--rm``: if the manager dies, the container still ends and
  removes itself shortly after the job deadline.

Flow: create, start, check that each command's executable (and the module of
``python -m``) and the JUnit reader's tools are in the image (``command -v``
in ``sh``, before any worker file is in the container, so a missing tool is
the image's problem, never a task failure), stream the tree tar into the
workdir with ``docker exec -i ... tar -x`` (``docker cp`` cannot reach tmpfs
mounts), then one ``docker exec`` per command (argv, never a shell) with the
command's own env, then read its JUnit file back with ``docker exec ...
timeout 30 head -c`` (size-capped; only a regular file is read, and a read
that hangs anyway ends inside the container as the tests' problem; only
docker not answering is the backend's) before the next command runs. On
timeout the container is killed. ``cancel(job_id)`` (a stop, §11.2) kills it
too and starts no further step; the job then reports ``STOPPED_KO`` as an
infra error. ``docker rm -f`` runs whatever happens.

P1a-DEFAULT: HOME=/tmp and TMPDIR=/tmp in every exec (65534 has no home).
P0-CONFIRM: tmpfs ``uid=``/``gid=`` options and the limit flags on Docker
Desktop and on rootless docker (§17.1 checks limits at registration in P1c).
"""

from __future__ import annotations

import math
import re
import threading
import time
from collections.abc import Callable, Sequence
from dataclasses import dataclass

from orch.checks.criteria import CommandPlan
from orch.checks.junit import MAX_JUNIT_BYTES
from orch.runners.base import (
    STOPPED_KO,
    TAIL_BYTES,
    CommandResult,
    ExecFn,
    R2Job,
    R2Result,
    Runner,
    tail_text,
)

#: nobody:nogroup. Tests and the tree belong to this user inside the container.
TEST_UID = 65534
TEST_USER = f"{TEST_UID}:{TEST_UID}"
OUT_DIR = "/out"
OUT_TMPFS_MB = 64
#: Fixed env of every exec; CommandPlan.env is added after it.
BASE_EXEC_ENV = {"HOME": "/tmp", "TMPDIR": "/tmp"}

#: docker create/start/kill/rm.
CONTROL_TIMEOUT_S = 120.0
#: Streaming the tree tar in (and, remote, uploading it).
LOAD_TIMEOUT_S = 600.0
JUNIT_READ_TIMEOUT_S = 60.0
#: The container's own sleep outlives the job deadline by this much.
SELF_END_MARGIN_S = 300
#: Largest tree tar sent to a container.
MAX_TREE_BYTES = 1024 * 1024 * 1024

#: docker create stderr when a limit is not supported and was silently dropped.
_LIMIT_DISCARDED = (b"limitation discarded", b"does not support")


def container_name(job_id: str) -> str:
    return f"orch-r2-{job_id}"


def _cpus(value: float) -> str:
    return f"{value:g}"


def create_args(job: R2Job) -> list[str]:
    """``docker create`` arguments (after the docker executable)."""
    sleep_s = int(math.ceil(job.timeout_s)) + SELF_END_MARGIN_S
    return [
        "create",
        "--rm",
        "--pull=never",
        "--name",
        container_name(job.job_id),
        "--label",
        f"orch.job={job.job_id}",
        "--network=none",
        "--user",
        TEST_USER,
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
        "--read-only",
        "--init",
        "--tmpfs",
        f"{job.workdir}:rw,exec,nosuid,nodev,uid={TEST_UID},gid={TEST_UID},mode=0700",
        "--tmpfs",
        "/tmp:rw,exec,nosuid,nodev,mode=1777",
        "--tmpfs",
        f"{OUT_DIR}:rw,noexec,nosuid,nodev,size={OUT_TMPFS_MB}m,uid={TEST_UID},gid={TEST_UID},mode=0700",
        "--memory",
        f"{job.memory_mb}m",
        "--memory-swap",
        f"{job.memory_mb}m",
        "--cpus",
        _cpus(job.cpus),
        "--pids-limit",
        str(job.pids_limit),
        "--workdir",
        job.workdir,
        "--entrypoint",
        "sleep",
        job.image,
        str(sleep_s),
    ]


def load_args(job: R2Job) -> list[str]:
    """Extract the tar on stdin into the workdir, as the test user."""
    return [
        "exec",
        "-i",
        "--user",
        TEST_USER,
        "--workdir",
        job.workdir,
        container_name(job.job_id),
        "tar",
        "-x",
        "-f",
        "-",
        "-C",
        job.workdir,
    ]


def exec_args(job: R2Job, plan: CommandPlan) -> list[str]:
    """Run one command: argv as given, env only from BASE_EXEC_ENV and the plan."""
    args = ["exec", "--user", TEST_USER, "--workdir", job.workdir]
    for key, value in (BASE_EXEC_ENV | plan.env).items():
        args += ["-e", f"{key}={value}"]  # always KEY=VALUE: a bare KEY would copy the host value
    return [*args, container_name(job.job_id), *plan.argv]


#: Exit code of the JUnit read when the path is missing or not a regular file.
JUNIT_NOT_FILE = 3
#: P1a-DEFAULT: the JUnit read is bounded inside the container, well under
#: JUNIT_READ_TIMEOUT_S. A process the tests left running can still swap a FIFO in
#: after ``test -f``; that read then ends here as the tests' problem, and only docker
#: or ssh not answering reaches the outer limit (infra).
JUNIT_READ_INNER_S = 30
#: Exit codes of a read the inner ``timeout`` ended (coreutils 124; busybox's
#: SIGTERM or a SIGKILL show as 128 + the signal).
_JUNIT_READ_CUT = (124, 128 + 15, 128 + 9)
_JUNIT_READ_SCRIPT = (
    f'test -f "$1" || exit {JUNIT_NOT_FILE}; exec timeout {JUNIT_READ_INNER_S} head -c "$2" -- "$1"'
)
#: Exit code of the image probe when the executable is not found.
EXE_MISSING = 3
_PROBE_SCRIPT = f'command -v "$1" >/dev/null 2>&1 || exit {EXE_MISSING}'
#: The JUnit read's own tools (``timeout`` and ``head``, called as the read calls them).
READER_PROBE_SCRIPT = f"timeout 5 head -c 1 -- /dev/null >/dev/null 2>&1 || exit {EXE_MISSING}"
#: ``<python> -m <module>``: is the module importable in the image (found, not run)?
_MODULE_PROBE_SCRIPT = f'command -v "$1" >/dev/null 2>&1 || exit {EXE_MISSING}; exec "$1" -c "$3" "$2"'
_MODULE_PROBE_CODE = (
    "import sys, importlib.util as u\n"
    "try:\n    found = u.find_spec(sys.argv[1]) is not None\n"
    "except Exception:\n    found = False\n"
    f"sys.exit(0 if found else {EXE_MISSING})\n"
)
_PYTHON_EXE = re.compile(r"python(?:\d+(?:\.\d+)?)?")
_MODULE_NAME = re.compile(r"[A-Za-z_]\w*(?:\.[A-Za-z_]\w*)*")


def junit_read_args(job: R2Job, plan: CommandPlan) -> list[str]:
    """Print at most MAX_JUNIT_BYTES + 1 bytes of the JUnit file (more means too large).

    Only a regular file is read (``test -f``): a FIFO or a device at the path
    could otherwise stall or flood the read.
    """
    return [
        "exec",
        "--user",
        TEST_USER,
        container_name(job.job_id),
        "sh",
        "-c",
        _JUNIT_READ_SCRIPT,
        "sh",
        plan.junit_path,
        str(MAX_JUNIT_BYTES + 1),
    ]


def probe_args(job: R2Job, plan: CommandPlan) -> list[str]:
    """Is ``plan.argv[0]`` an executable in the image, with the command's own env (PATH)?"""
    args = ["exec", "--user", TEST_USER, "--workdir", job.workdir]
    for key, value in (BASE_EXEC_ENV | plan.env).items():
        args += ["-e", f"{key}={value}"]
    return [*args, container_name(job.job_id), "sh", "-c", _PROBE_SCRIPT, "sh", plan.argv[0]]


def python_module(argv: Sequence[str]) -> str | None:
    """The module of ``<python> -m <module> ...``, else None."""
    if len(argv) < 3 or argv[1] != "-m" or not _MODULE_NAME.fullmatch(argv[2]):
        return None
    return argv[2] if _PYTHON_EXE.fullmatch(argv[0].rsplit("/", 1)[-1]) else None


def module_probe_args(job: R2Job, plan: CommandPlan, module: str) -> list[str]:
    """Can ``plan.argv[0]`` find ``module`` (``find_spec``: located, not run)? Same env as the command."""
    args = probe_args(job, plan)
    i = args.index(_PROBE_SCRIPT)
    return [*args[:i], _MODULE_PROBE_SCRIPT, "sh", plan.argv[0], module, _MODULE_PROBE_CODE]


def reader_probe_args(job: R2Job) -> list[str]:
    """Do the JUnit read's tools work in the image (same user and env as ``junit_read_args``)?"""
    return ["exec", "--user", TEST_USER, container_name(job.job_id), "sh", "-c", READER_PROBE_SCRIPT]


def _short(err: bytes) -> str:
    return " ".join(tail_text(err, 400).split())[-300:]


class InfraError(Exception):
    """The backend failed, not the tests. ``str(e)`` is Korean."""


@dataclass
class JobContext:
    job: R2Job
    name: str
    remote_dir: str | None = None


def read_tree(job: R2Job) -> bytes:
    size = job.tree_tar.stat().st_size
    if size > MAX_TREE_BYTES:
        raise InfraError(f"테스트할 파일 묶음이 너무 큽니다 ({size}바이트)")
    return job.tree_tar.read_bytes()


class DockerFlow(Runner):
    """The job flow; subclasses decide where ``docker`` runs (hooks ``_docker``,
    ``_prepare``, ``_load_tree``, ``_finish``)."""

    kind = "docker"

    def __init__(
        self,
        exec_fn: ExecFn | None = None,
        *,
        clock: Callable[[], float] = time.monotonic,
        docker: Sequence[str] = ("docker",),
    ) -> None:
        super().__init__(exec_fn, clock=clock)
        self.docker = tuple(docker)
        #: Running jobs by id, and the ids a stop cancelled (any thread; see ``cancel``).
        self._jobs: dict[str, JobContext] = {}
        self._cancelled: set[str] = set()
        self._jobs_lock = threading.Lock()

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
        """Run ``docker <args>``. ``test_command``: the exit code belongs to worker
        code and must never be read as a backend failure; only a tail of its
        output is kept."""
        capture = TAIL_BYTES if test_command else None
        return self.exec([*self.docker, *args], input=input, timeout=timeout, max_capture=capture)

    def _prepare(self, ctx: JobContext) -> None:
        """Before the container exists (remote: temp dir and upload)."""

    def _load_tree(self, ctx: JobContext) -> tuple[int, bytes, bytes]:
        return self._docker(ctx, load_args(ctx.job), input=read_tree(ctx.job), timeout=LOAD_TIMEOUT_S)

    def _finish(self, ctx: JobContext) -> str | None:
        """After the container is removed. Returns a cleanup error (Korean) or None."""
        return None

    # -- flow --------------------------------------------------------------

    def describe(self) -> dict[str, object]:
        return {"kind": self.kind, "docker": list(self.docker)}

    def run(self, job: R2Job) -> R2Result:
        ctx = JobContext(job=job, name=container_name(job.job_id))
        results: list[CommandResult] = []
        infra: str | None = None
        with self._jobs_lock:
            self._jobs[job.job_id] = ctx
        try:
            self._run_commands(ctx, results)
        except InfraError as e:
            infra = str(e)
        except TimeoutError:
            infra = "R2 실행 장소가 제때 응답하지 않았습니다"
        except OSError as e:
            infra = f"R2 실행 장소를 쓸 수 없습니다 ({type(e).__name__})"
        finally:
            cleanup = self._cleanup(ctx)
            with self._jobs_lock:
                self._jobs.pop(job.job_id, None)
                cancelled = job.job_id in self._cancelled
                self._cancelled.discard(job.job_id)
        if cancelled:
            infra = STOPPED_KO  # what ran after the kill says nothing about the tests
        return R2Result(job_id=job.job_id, results=tuple(results), infra_error=infra, cleanup_error=cleanup)

    def cancel(self, job_id: str) -> bool:
        """Stop a running job (§11.2): no further step starts and its container is
        killed, which ends the running ``docker exec``; ``run`` then removes the
        container and the temp files as usual and reports an infra error. Any
        thread; returns False when no such job runs here."""
        with self._jobs_lock:
            ctx = self._jobs.get(job_id)
            if ctx is None:
                return False
            self._cancelled.add(job_id)
        self._kill(ctx)
        return True

    def _check_cancelled(self, ctx: JobContext) -> None:
        with self._jobs_lock:
            if ctx.job.job_id in self._cancelled:
                raise InfraError(STOPPED_KO)

    def _control(self, ctx: JobContext, args: Sequence[str], what_ko: str) -> bytes:
        rc, out, err = self._docker(ctx, args, timeout=CONTROL_TIMEOUT_S)
        if rc != 0:
            raise InfraError(f"{what_ko}: {_short(err)}")
        return err

    def _run_commands(self, ctx: JobContext, results: list[CommandResult]) -> None:
        job = ctx.job
        deadline = self.clock() + job.timeout_s
        self._check_cancelled(ctx)
        self._prepare(ctx)
        # A container left by a crashed run with the same job id would block the name.
        self._docker(ctx, ["rm", "-f", ctx.name], timeout=CONTROL_TIMEOUT_S)
        self._check_cancelled(ctx)
        err = self._control(ctx, create_args(job), "R2 컨테이너를 만들지 못했습니다")
        if any(s in err.lower() for s in _LIMIT_DISCARDED):
            # P1a-DEFAULT: a container without its limits is not an R2 runner.
            raise InfraError(f"R2 컨테이너에 메모리·CPU·pid 제한이 걸리지 않습니다: {_short(err)}")
        self._control(ctx, ["start", ctx.name], "R2 컨테이너를 시작하지 못했습니다")
        self._probe(ctx)
        self._check_cancelled(ctx)
        rc, _, err = self._load_tree(ctx)
        if rc != 0:
            raise InfraError(f"테스트할 파일을 컨테이너에 넣지 못했습니다: {_short(err)}")

        for plan in job.commands:
            self._check_cancelled(ctx)
            remaining = deadline - self.clock()
            if remaining <= 0:
                results.append(_timed_out(plan, 0.0))
                self._kill(ctx)
                return
            started = self.clock()
            try:
                rc, out, err = self._docker(ctx, exec_args(job, plan), timeout=remaining, test_command=True)
            except TimeoutError:
                results.append(_timed_out(plan, self.clock() - started))
                self._kill(ctx)
                return
            duration = self.clock() - started
            # Read now, before the next command's code can touch /out.
            junit, junit_error = self._read_junit(ctx, plan)
            results.append(
                CommandResult(
                    argv=plan.argv,
                    exit_code=rc,
                    timed_out=False,
                    junit=junit,
                    stdout_tail=tail_text(out),
                    stderr_tail=tail_text(err),
                    duration_s=duration,
                    junit_error=junit_error,
                )
            )

    def _probe(self, ctx: JobContext) -> None:
        """Before the tree is loaded (no worker file in the container yet): every
        command's executable must be in the image, so must the module of
        ``<python> -m <module>``, and the JUnit read's ``timeout`` and ``head``.
        P1a-DEFAULT: a relative path (``./run.sh``) needs the tree and is not
        checked. Runner plug-ins and packages that live in the tree
        (``jest-junit``, ``npx vitest`` from node_modules) cannot be checked
        before the tree is there; the image conformance test at registration
        is P1c (§14 P1a)."""
        seen: set[tuple[str, str | None, tuple[tuple[str, str], ...]]] = set()
        for plan in ctx.job.commands:
            exe = plan.argv[0]
            module = python_module(plan.argv)
            key = (exe, module, tuple(sorted(plan.env.items())))
            if key in seen or ("/" in exe and not exe.startswith("/")):
                continue
            seen.add(key)
            rc, _, _ = self._docker(ctx, probe_args(ctx.job, plan), timeout=CONTROL_TIMEOUT_S)
            if rc == EXE_MISSING:
                raise InfraError(f"R2 이미지에 테스트 실행 파일이 없습니다: {exe[:80]} (r2_image 확인 필요)")
            if module is not None:
                args = module_probe_args(ctx.job, plan, module)
                rc, _, _ = self._docker(ctx, args, timeout=CONTROL_TIMEOUT_S)
                if rc == EXE_MISSING:
                    raise InfraError(
                        f"R2 이미지의 {exe[:40]}에 테스트 러너 모듈이 없습니다: {module[:80]} "
                        "(r2_image 확인 필요)"
                    )
        rc, _, _ = self._docker(ctx, reader_probe_args(ctx.job), timeout=CONTROL_TIMEOUT_S)
        if rc == EXE_MISSING:
            raise InfraError(
                "R2 이미지에서 timeout·head를 쓸 수 없어 JUnit 파일을 읽지 못합니다 (r2_image 확인 필요)"
            )

    def _read_junit(self, ctx: JobContext, plan: CommandPlan) -> tuple[bytes | None, str | None]:
        # The read is bounded inside the container (JUNIT_READ_INNER_S), so a timeout
        # here is docker or ssh not answering: TimeoutError reaches run() as infra.
        rc, out, _ = self._docker(ctx, junit_read_args(ctx.job, plan), timeout=JUNIT_READ_TIMEOUT_S)
        if rc in _JUNIT_READ_CUT:
            return None, f"JUnit 파일을 {JUNIT_READ_INNER_S}초 안에 읽지 못했습니다"
        if rc != 0:
            return None, "JUnit 파일이 만들어지지 않았습니다"
        if len(out) > MAX_JUNIT_BYTES:
            return None, f"JUnit 파일이 상한 {MAX_JUNIT_BYTES}바이트보다 큽니다"
        return out, None

    def _kill(self, ctx: JobContext) -> None:
        try:
            self._docker(ctx, ["kill", ctx.name], timeout=CONTROL_TIMEOUT_S)
        except (TimeoutError, OSError, InfraError):
            pass  # rm -f follows

    def _cleanup(self, ctx: JobContext) -> str | None:
        problems = []
        try:
            rc, _, err = self._docker(ctx, ["rm", "-f", ctx.name], timeout=CONTROL_TIMEOUT_S)
            if rc != 0 and b"no such container" not in err.lower():
                problems.append(f"R2 컨테이너를 지우지 못했습니다: {_short(err)}")
        except (TimeoutError, OSError, InfraError) as e:
            problems.append(f"R2 컨테이너를 지우지 못했습니다 ({type(e).__name__})")
        try:
            finish = self._finish(ctx)
        except (TimeoutError, OSError, InfraError) as e:
            finish = f"R2 임시 파일을 지우지 못했습니다 ({type(e).__name__})"
        if finish:
            problems.append(finish)
        return "; ".join(problems) or None


def _timed_out(plan: CommandPlan, duration: float) -> CommandResult:
    return CommandResult(
        argv=plan.argv,
        exit_code=None,
        timed_out=True,
        junit=None,
        stdout_tail="",
        stderr_tail="",
        duration_s=duration,
    )


class DockerLocalBackend(DockerFlow):
    """docker_local: Docker on the Mac. Only used when hosts.toml enables it
    explicitly, because using it starts the Docker VM (§17.1)."""

    kind = "docker_local"
