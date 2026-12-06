"""CLI version and feature detection (DESIGN §4.7, §14 P0, §19.4 item 2).

Detection is free: it runs only ``<exe> --version``, ``<exe> --help`` and any
listed sub-command help such as ``agy usage --help``. Each command gets a
minimal environment (PATH, an empty temporary HOME, the capability's
auto-update switches), no stdin, a time limit, and its own process group that
is killed afterwards.

A version outside ``Capability.tested_versions`` or a missing required flag is
a Problem: the adapter refuses to start (§4.7). The caller may pass an
``allowed_versions`` set: versions orch followed after its free checks
(``orch.cliver``, owner decision 2026-12-06). Detection stays pure; it reads no
state of its own.

Flag names: flags from the top-level ``--help`` are plain (``--json-schema``).
Flags from extra help commands are prefixed with the sub-command words, e.g.
``("usage", "--help")`` yields ``"usage --json"``, so a sub-command flag never
satisfies a top-level requirement. Only flags in the help's option column count
(``base.flags_from_help`` strict mode): a flag merely mentioned in another
option's description or in a usage line does not satisfy a requirement.
"""

from __future__ import annotations

import hashlib
import os
import re
import shutil
import signal
import subprocess
import tempfile
from collections.abc import Callable, Iterable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from orch import problem_codes as pc
from orch.adapters.base import (
    Capability,
    Detection,
    flags_from_help,
    parse_version,
    version_in_range,
    version_text,
)
from orch.envbuild import DEFAULT_PATH
from orch.redact import redact
from orch.types import Problem

# Problem codes live in orch.problem_codes (group DETECT); these names stay importable.
EXE_RELATIVE = pc.EXE_RELATIVE
EXE_MISSING = pc.EXE_MISSING
EXE_NOT_EXECUTABLE = pc.EXE_NOT_EXECUTABLE
EXE_LAUNCH_FAILED = pc.EXE_LAUNCH_FAILED
TIMEOUT = pc.DETECT_TIMEOUT
NONZERO_EXIT = pc.NONZERO_EXIT
VERSION_UNPARSABLE = pc.VERSION_UNPARSABLE
VERSION_OUT_OF_RANGE = pc.VERSION_OUT_OF_RANGE
TESTED_VERSIONS_INVALID = pc.TESTED_VERSIONS_INVALID
MISSING_FLAGS = pc.MISSING_FLAGS

VERSION_ARGS = ("--version",)
HELP_ARGS = ("--help",)

_ANSI_RE = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")

Runner = Callable[..., Any]


@dataclass(frozen=True, kw_only=True)
class CommandRun:
    """Output of one detection command."""

    args: tuple[str, ...]  # arguments after the executable
    returncode: int | None  # None: timed out or could not start
    stdout: str = ""
    stderr: str = ""
    timed_out: bool = False

    @property
    def text(self) -> str:
        """stdout and stderr together; agy prints its help on stderr."""
        return "\n".join(t for t in (self.stdout, self.stderr) if t)


@dataclass(frozen=True, kw_only=True)
class Probe:
    detection: Detection
    runs: tuple[CommandRun, ...] = ()


def run_in_new_group(argv: Sequence[str], *, timeout: float | None = None, **kwargs: Any) -> Any:
    """``subprocess.run`` look-alike that kills the whole process group.

    ``subprocess.run`` kills only the direct child on timeout, so a CLI's own
    children could outlive detection. Accepts the keyword arguments detect()
    passes (env, cwd, stdin, capture_output, check).
    """
    kwargs.pop("check", None)
    if kwargs.pop("capture_output", False):
        kwargs["stdout"] = kwargs["stderr"] = subprocess.PIPE
    with subprocess.Popen(list(argv), start_new_session=True, **kwargs) as proc:
        try:
            stdout, stderr = proc.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            # The leader is not reaped yet, so the group id still names this group.
            _kill_group(proc.pid)
            proc.wait()
            raise
    return subprocess.CompletedProcess(list(argv), proc.returncode, stdout, stderr)


def _kill_group(pgid: int) -> None:
    try:
        os.killpg(pgid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        pass


def _decode(data: Any) -> str:
    if data is None:
        return ""
    if isinstance(data, bytes):
        data = data.decode("utf-8", errors="replace")
    return _ANSI_RE.sub("", data)


def resolve_exe(exe: str, *, env_path: str | None = None) -> tuple[str | None, Problem | None]:
    """Absolute, symlink-free path of ``exe`` (the pinned binary, §4.7).

    Absolute paths are used as given. Bare names are looked up on ``env_path``
    (default: the manager's PATH). Relative paths are refused, including a
    bare name found through a relative PATH entry.
    """
    if os.path.isabs(exe):
        found: str | None = exe
    elif os.sep in exe or (os.altsep and os.altsep in exe):
        return None, Problem(code=pc.EXE_RELATIVE, detail=f"relative path refused: {exe}")
    else:
        found = shutil.which(exe, path=env_path if env_path is not None else os.environ.get("PATH", ""))
        if found is None:
            return None, Problem(code=pc.EXE_MISSING, detail=f"{exe} not found on PATH")
        if not os.path.isabs(found):
            return None, Problem(code=pc.EXE_RELATIVE, detail=f"{exe} found through a relative PATH entry")
    path = Path(found)
    if not path.exists():
        return None, Problem(code=pc.EXE_MISSING, detail=f"{found} does not exist")
    real = os.path.realpath(path)
    if not os.path.isfile(real) or not os.access(real, os.X_OK):
        return None, Problem(code=pc.EXE_NOT_EXECUTABLE, detail=f"{real} is not an executable file")
    return real, None


def _minimal_env(capability: Capability, home: str, env_path: str) -> dict[str, str]:
    env = dict(capability.autoupdate_env)
    env.update({"PATH": env_path, "HOME": home})
    return env


def _run_one(
    run: Runner, exe: str, args: tuple[str, ...], env: Mapping[str, str], cwd: str, timeout_s: float
) -> tuple[CommandRun, Problem | None]:
    cmd = " ".join(args)
    try:
        cp = run(
            [exe, *args],
            env=dict(env),
            cwd=cwd,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=timeout_s,
            check=False,
        )
    except subprocess.TimeoutExpired:
        problem = Problem(code=pc.DETECT_TIMEOUT, detail=f"`{cmd}` did not finish in {timeout_s:g}s")
        return CommandRun(args=args, returncode=None, timed_out=True), problem
    except OSError as e:
        problem = Problem(code=pc.EXE_LAUNCH_FAILED, detail=f"`{cmd}`: {type(e).__name__}: {e.strerror or e}")
        return CommandRun(args=args, returncode=None), problem
    out = CommandRun(
        args=args, returncode=cp.returncode, stdout=_decode(cp.stdout), stderr=_decode(cp.stderr)
    )
    if cp.returncode != 0:
        first = next((ln.strip() for ln in out.stderr.splitlines() if ln.strip()), "")
        detail = f"`{cmd}` exited {cp.returncode}"
        if first:
            detail += ": " + redact(first)[:200]
        return out, Problem(code=pc.NONZERO_EXIT, detail=detail)
    return out, None


def _prefix(args: tuple[str, ...]) -> str:
    """Sub-command words of a help argv: ("usage", "--help") -> "usage"."""
    return " ".join(a for a in args if not a.startswith("-"))


def probe(
    capability: Capability,
    exe: str,
    *,
    run: Runner = run_in_new_group,
    timeout_s: float = 15,
    extra_help: Iterable[Sequence[str]] = (),
    env_path: str | None = None,
    allowed_versions: Iterable[str] = (),
) -> Probe:
    """Run the detection commands and keep their output (see detect())."""
    required = tuple(capability.required_flags)
    resolved, problem = resolve_exe(exe, env_path=env_path)
    if resolved is None:
        det = Detection(
            harness=capability.harness,
            exe=exe,
            version=None,
            flags=frozenset(),
            missing_flags=required,
            in_tested_range=False,
            problems=(problem or Problem(code=pc.EXE_MISSING, detail=exe),),
        )
        return Probe(detection=det)

    path_value = env_path if env_path is not None else os.environ.get("PATH") or DEFAULT_PATH
    commands = [VERSION_ARGS, HELP_ARGS, *(tuple(a) for a in extra_help)]
    runs: list[CommandRun] = []
    problems: list[Problem] = []
    with tempfile.TemporaryDirectory(prefix="orch-detect-home-", ignore_cleanup_errors=True) as home:
        env = _minimal_env(capability, home, path_value)
        for args in commands:
            out, problem = _run_one(run, resolved, args, env, home, timeout_s)
            runs.append(out)
            if problem is not None:
                problems.append(problem)

    version_run = runs[0]
    parsed = parse_version(version_run.stdout) or parse_version(version_run.stderr)
    version = ".".join(map(str, parsed)) if parsed else None
    if parsed is None and version_run.returncode == 0:
        first = version_run.text.strip().splitlines()[:1]
        detail = redact(first[0])[:200] if first else "empty"
        problems.append(Problem(code=pc.VERSION_UNPARSABLE, detail=detail))

    # Only flags printed by help are seen. P0-CONFIRM: hidden flags such as claude's
    # documented `--max-turns` (absent from `claude --help` 2.1.336) cannot be required here;
    # their support is checked by the paid conformance run instead.
    flags: set[str] = set()
    for out in runs[1:]:
        if out.returncode != 0:
            continue
        prefix = _prefix(out.args)
        found = flags_from_help(out.text)
        flags |= {f"{prefix} {f}" for f in found} if prefix else found

    in_range = False
    allowed = {version_text(v) for v in allowed_versions} - {None}
    in_allowed = False
    try:
        in_range = version_in_range(parsed, capability.tested_versions)
    except ValueError as e:
        problems.append(Problem(code=pc.TESTED_VERSIONS_INVALID, detail=str(e)))
    else:
        in_allowed = parsed is not None and not in_range and version in allowed
        if parsed is not None and not in_range and not in_allowed:
            problems.append(
                Problem(
                    code=pc.VERSION_OUT_OF_RANGE,
                    detail=f"{version} outside {capability.tested_versions}; refuse to start (§4.7)",
                )
            )

    missing = tuple(f for f in required if f not in flags)
    if missing:
        problems.append(Problem(code=pc.MISSING_FLAGS, detail=", ".join(missing)))

    det = Detection(
        harness=capability.harness,
        exe=resolved,
        version=version,
        flags=frozenset(flags),
        missing_flags=missing,
        in_tested_range=in_range,
        problems=tuple(problems),
        in_allowed_set=in_allowed,
    )
    return Probe(detection=det, runs=tuple(runs))


def detect(
    capability: Capability,
    exe: str,
    *,
    run: Runner = run_in_new_group,
    timeout_s: float = 15,
    extra_help: Iterable[Sequence[str]] = (),
    env_path: str | None = None,
    allowed_versions: Iterable[str] = (),
) -> Detection:
    """Detect the version and flags of one CLI binary (§4.7, §14 P0).

    ``run`` has the ``subprocess.run`` calling convention; the default also
    kills the process group. ``env_path`` is the PATH given to the CLI and used
    to resolve a bare name (default: the manager's PATH). ``allowed_versions``:
    versions accepted besides ``tested_versions`` (``Detection.in_allowed_set``);
    every other refusal stays.
    """
    return probe(
        capability,
        exe,
        run=run,
        timeout_s=timeout_s,
        extra_help=extra_help,
        env_path=env_path,
        allowed_versions=allowed_versions,
    ).detection


def read_version(
    capability: Capability,
    exe: str,
    *,
    run: Runner = run_in_new_group,
    timeout_s: float = 15,
    env_path: str | None = None,
) -> tuple[str | None, tuple[Problem, ...]]:
    """``<exe> --version`` alone, in detection's minimal environment.

    Returns the canonical ``X.Y.Z`` (None when it cannot be read) and the problems.
    ``orch.cliver`` uses it to check that a copied binary still runs.
    """
    resolved, problem = resolve_exe(exe, env_path=env_path)
    if resolved is None:
        return None, (problem or Problem(code=pc.EXE_MISSING, detail=exe),)
    path_value = env_path if env_path is not None else os.environ.get("PATH") or DEFAULT_PATH
    with tempfile.TemporaryDirectory(prefix="orch-detect-home-", ignore_cleanup_errors=True) as home:
        out, problem = _run_one(
            run, resolved, VERSION_ARGS, _minimal_env(capability, home, path_value), home, timeout_s
        )
    if problem is not None:
        return None, (problem,)
    version = version_text(parse_version(out.stdout) or parse_version(out.stderr))
    if version is None:
        first = out.text.strip().splitlines()[:1]
        detail = redact(first[0])[:200] if first else "empty"
        return None, (Problem(code=pc.VERSION_UNPARSABLE, detail=detail),)
    return version, ()


def _normalize_help(text: str) -> str:
    lines = [ln.rstrip() for ln in text.replace("\r\n", "\n").split("\n")]
    return "\n".join(lines).strip() + "\n"


def help_snapshot(probe_result: Probe) -> dict[str, str]:
    """sha256 of each successful help output, keyed by its argv ("--help", "usage --help").

    Store it with the active version; a later conformance run compares with
    help_changes() to notice a changed CLI surface (§4.7).
    """
    snap: dict[str, str] = {}
    for out in probe_result.runs[1:]:
        if out.returncode == 0:
            digest = hashlib.sha256(_normalize_help(out.text).encode("utf-8")).hexdigest()
            snap[" ".join(out.args)] = "sha256:" + digest
    return snap


def help_changes(old: Mapping[str, str], new: Mapping[str, str]) -> tuple[str, ...]:
    """Help commands whose hash differs, or that appear in only one snapshot."""
    return tuple(sorted(k for k in old.keys() | new.keys() if old.get(k) != new.get(k)))
