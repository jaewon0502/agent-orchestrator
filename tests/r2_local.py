"""Test-only R2 backends for orch.pipeline tests (and the wave-3 e2e harness).

NEVER use these outside tests. R2 exists to run worker code isolated
(DESIGN §7.1 R2: container, ``--network=none``, no credentials); these
backends run commands directly on the test machine. Nothing under ``src/``
imports this module, and no config value can select it.

- ``LocalR2Backend`` implements ``R2Backend`` by extracting the job's tree tar
  into a temp dir and running each command with ``subprocess``. The injected
  ``/out/junit-<random>.xml`` path is mapped to a temp dir, so the real
  pytest JUnit path (``--junitxml`` + ``junit_family=xunit1``) is exercised end
  to end. ``pytest`` as argv[0] runs as ``<this python> -m pytest``, so the
  pytest that runs the test suite is the one used.
- ``ScriptedBackend`` returns results from a function of the job (pure fakes).
- ``junit_xml`` writes pytest-style (xunit1) JUnit for scripted results.
"""

from __future__ import annotations

import os
import posixpath
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from collections.abc import Callable, Mapping
from dataclasses import dataclass, field
from pathlib import Path
from xml.sax.saxutils import quoteattr

from orch.checks.criteria import DEFAULT_JUNIT_DIR, CommandPlan
from orch.checks.junit import MAX_JUNIT_BYTES
from orch.runners.base import CommandResult, R2Job, R2Result, tail_text


@dataclass
class JobRecord:
    job_id: str
    names: list[str]  # tar member names
    argvs: list[tuple[str, ...]]
    tar_modes: dict[str, int] = field(default_factory=dict)
    links: dict[str, str] = field(default_factory=dict)


def _record(job: R2Job) -> JobRecord:
    rec = JobRecord(job_id=job.job_id, names=[], argvs=[p.argv for p in job.commands])
    with tarfile.open(job.tree_tar) as tf:
        for m in tf.getmembers():
            rec.names.append(m.name)
            rec.tar_modes[m.name] = m.mode
            if m.issym():
                rec.links[m.name] = m.linkname
    return rec


class LocalR2Backend:
    """Runs R2 jobs on the host, unisolated. Test-only (see module docstring)."""

    def __init__(self, *, job_env: Callable[[R2Job], Mapping[str, str]] | None = None) -> None:
        self.job_env = job_env
        self.jobs: list[JobRecord] = []
        self._lock = threading.Lock()

    def describe(self) -> dict[str, object]:
        return {"kind": "local_test_only"}

    def run(self, job: R2Job) -> R2Result:
        rec = _record(job)
        with self._lock:
            self.jobs.append(rec)
        tmp = Path(tempfile.mkdtemp(prefix="orch-r2-local-"))
        try:
            work, out, home = tmp / "work", tmp / "out", tmp / "home"
            for d in (work, out, home):
                d.mkdir()
            with tarfile.open(job.tree_tar) as tf:
                tf.extractall(work, filter="data")
            deadline = time.monotonic() + job.timeout_s
            results: list[CommandResult] = []
            for plan in job.commands:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    results.append(_timed_out(plan, 0.0))
                    break
                res = self._run_one(job, plan, work, out, home, remaining)
                results.append(res)
                if res.timed_out:
                    break
            return R2Result(job_id=job.job_id, results=tuple(results))
        finally:
            shutil.rmtree(tmp, ignore_errors=True)

    def _run_one(
        self, job: R2Job, plan: CommandPlan, work: Path, out: Path, home: Path, timeout: float
    ) -> CommandResult:
        if posixpath.dirname(plan.junit_path) != DEFAULT_JUNIT_DIR:
            raise ValueError(f"unexpected junit path {plan.junit_path}")
        local = out / posixpath.basename(plan.junit_path)
        argv = [a.replace(plan.junit_path, str(local)) for a in plan.argv]
        if argv[0] == "pytest":
            argv = [sys.executable, "-m", "pytest", *argv[1:]]
        env = {
            "PATH": os.environ.get("PATH", os.defpath),
            "HOME": str(home),
            "TMPDIR": str(home),
            "PYTHONDONTWRITEBYTECODE": "1",
            "PYTHONUTF8": "1",
        }
        # Same pytest as the suite: where pytest is only on PYTHONPATH (no install), keep it.
        if os.environ.get("PYTHONPATH"):
            env["PYTHONPATH"] = os.environ["PYTHONPATH"]
        env |= {k: v.replace(plan.junit_path, str(local)) for k, v in plan.env.items()}
        if self.job_env is not None:
            env |= dict(self.job_env(job))
        started = time.monotonic()
        proc = subprocess.Popen(
            argv,
            cwd=work,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
        try:
            stdout, stderr = proc.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            proc.communicate()
            return _timed_out(plan, time.monotonic() - started)
        junit: bytes | None = None
        junit_error: str | None = None
        if local.is_file():
            data = local.read_bytes()
            if len(data) > MAX_JUNIT_BYTES:
                junit_error = "JUnit 파일이 상한보다 큽니다"
            else:
                junit = data
        else:
            junit_error = "JUnit 파일이 만들어지지 않았습니다"
        return CommandResult(
            argv=plan.argv,
            exit_code=proc.returncode,
            timed_out=False,
            junit=junit,
            stdout_tail=tail_text(stdout),
            stderr_tail=tail_text(stderr),
            duration_s=time.monotonic() - started,
            junit_error=junit_error,
        )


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


# ---------------------------------------------------------------------------
# Scripted fakes


class ScriptedBackend:
    """R2Backend whose result is ``script(job, record)``; records every job (tar listing included)."""

    def __init__(self, script: Callable[[R2Job, JobRecord], R2Result]) -> None:
        self.script = script
        self.jobs: list[JobRecord] = []

    def describe(self) -> dict[str, object]:
        return {"kind": "scripted_test_only"}

    def run(self, job: R2Job) -> R2Result:
        rec = _record(job)
        self.jobs.append(rec)
        return self.script(job, rec)


def junit_xml(cases: Mapping[str, str], *, collection_errors: tuple[str, ...] = ()) -> bytes:
    """pytest xunit1 JUnit for ``{"tests/test_x.py::test_a": "passed"|"failed"|"error"|"skipped"}``."""
    body: list[str] = []
    for tid, status in cases.items():
        file, _, name = tid.partition("::")
        classname = file[:-3].replace("/", ".")
        attrs = f"classname={quoteattr(classname)} name={quoteattr(name)} file={quoteattr(file)}"
        inner = {
            "passed": "",
            "failed": '<failure message="assert False">trace</failure>',
            "error": '<error message="fixture broke">trace</error>',
            "skipped": '<skipped type="pytest.skip" message="skip">skip</skipped>',
        }[status]
        body.append(f"<testcase {attrs}>{inner}</testcase>")
    for file in collection_errors:
        classname = ""
        name = file[:-3].replace("/", ".")
        body.append(
            f"<testcase classname={quoteattr(classname)} name={quoteattr(name)}>"
            '<error message="collection failure">ImportError</error></testcase>'
        )
    xml = (
        '<?xml version="1.0" encoding="utf-8"?><testsuites><testsuite name="pytest">'
        + "".join(body)
        + "</testsuite></testsuites>"
    )
    return xml.encode("utf-8")


def command_result(
    plan: CommandPlan, junit: bytes | None, *, exit_code: int = 0, stdout: str = ""
) -> CommandResult:
    return CommandResult(
        argv=plan.argv,
        exit_code=exit_code,
        timed_out=False,
        junit=junit,
        stdout_tail=stdout,
        stderr_tail="",
        duration_s=0.01,
    )
