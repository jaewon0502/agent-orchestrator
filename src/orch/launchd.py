"""LaunchAgents for the manager and its heartbeat watchdog (DESIGN §2.1, §19.4 item 1).

Two per-user agents in ``~/Library/LaunchAgents``:

- ``<prefix>.agent-orchestrator.manager``: ``python -m orch.manager``, ``KeepAlive`` and
  ``RunAtLoad``, so launchd starts it at login and again whenever it dies.
- ``<prefix>.agent-orchestrator.watchdog``: ``python -m orch.manager.watch`` every
  :data:`WATCHDOG_INTERVAL_S` seconds. It kills a manager whose heartbeat went stale so
  launchd restarts it; launchd alone only notices a manager that died (§2.1).

``ProcessType`` (P1a-DEFAULT): the manager is ``Interactive``. Every worker CLI, git,
docker and ssh client it starts is its child and inherits the job's scheduling class;
``Background`` would throttle their CPU and disk I/O, stretch attempts and trip their
deadlines, and slow the stop button. The watchdog is ``Background``: a short periodic
check that may run late without harm (the stale threshold is minutes, §19.4).

Environment: only ``PATH``, ``HOME``, ``LANG``, the docker client settings the R2
runners forward (``DOCKER_HOST``, ``DOCKER_CONTEXT``, ``DOCKER_CONFIG``,
``DOCKER_CERT_PATH``, ``DOCKER_TLS_VERIFY``) and ``ORCH_*`` overrides go into the plists,
and a value that looks like a secret is refused (§2.1: the manager keeps no secret in
its environment; it reads the keychain when it needs one). ``start_detached`` also keeps
``SSH_AUTH_SOCK`` (launchd agents get one from the login session; its path changes at
each login, so it is never written into a plist). Logs go to ``paths.logs`` with
``Umask`` 077, so launchd creates them 0600.

``PYTHONPATH``: none of the parent's. When ``sys.executable`` would not import this
orch without help (a source checkout run through PYTHONPATH or from its ``src``
directory), the job gets ``PYTHONPATH`` set to the one directory that holds the imported
``orch`` package, so the manager runs the same code as the CLI that registered it
(:func:`child_pythonpath`). That decision is a guess from this interpreter's own settings;
the import check decides. Before it writes the plists or starts a manager, the python
imports ``orch.manager`` and ``orch.manager.watch`` with exactly the job's environment
(working directory ``/``) and says which orch it got. When that is not this CLI's orch
(none, or another copy: the job sees another user site than this process, an older
install), the check runs once more with ``PYTHONPATH`` set to this orch's folder and the
jobs get that environment. When neither gets this orch, nothing is written or started
and the LaunchdError names the fix.

Label prefix (OWNER-OK 2026-12-06): ``io.github.<GitHub login>`` or ``local.<computer
name>``, detected by the setup guide, shown to the person (who may change it) and stored
in the local setup file (``orch.owner_names``). ``install``, ``uninstall`` and ``status``
use the prefix they are given, else the stored one; :data:`DEFAULT_LABEL_PREFIX` only
when neither exists (library callers and tests). The setup guide always passes the
stored prefix, so a person's install never gets the library default.

Labels do not depend on the state root, so an agent already registered under the same
label by another install (another ``ORCH_STATE_HOME``) is never replaced or booted out:
``install`` and ``uninstall`` refuse (its plist's ``WorkingDirectory`` is that root),
unless that root no longer exists, and say how to remove it by hand.

``start_detached`` is the "start it now" alternative of the setup guide when the
person does not want LaunchAgents: one manager in its own session, output appended to
a 0600 log file.

Tests build plist bytes and pass a fake ``run``; nothing here calls the real
``launchctl`` unless the person chose it in the setup guide.
"""

from __future__ import annotations

import functools
import importlib.machinery
import os
import plistlib
import re
import signal
import stat
import subprocess
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import orch
from orch import redact
from orch.human.server import SocketPathTooLong, check_socket_path
from orch.paths import Paths

__all__ = [
    "DEFAULT_LABEL_PREFIX",
    "IMPORT_CHECK_CODE",
    "IMPORT_CHECK_TIMEOUT_S",
    "LABEL_PREFIX_HINT_KO",
    "LAUNCHCTL",
    "MANAGER_MODULE",
    "WATCHDOG_INTERVAL_S",
    "WATCHDOG_MODULE",
    "InstallReport",
    "LaunchdError",
    "check_label_prefix",
    "child_pythonpath",
    "default_agents_dir",
    "first_error_line",
    "install",
    "labels",
    "launch_env",
    "log_error_line",
    "log_size",
    "manager_log",
    "manager_plist",
    "pth_dirs",
    "resolve_label_prefix",
    "site_search_path",
    "start_detached",
    "status",
    "uninstall",
    "watchdog_plist",
]

#: Absolute path: a PATH entry cannot stand in for launchctl.
LAUNCHCTL = "/bin/launchctl"
#: Module names the manager package provides (wave 3, W3-A).
MANAGER_MODULE = "orch.manager"
WATCHDOG_MODULE = "orch.manager.watch"
#: OWNER-OK 2026-12-06: library default only, used when no prefix is given and none is
#: stored (tests). People get ``io.github.<login>`` or ``local.<computer name>`` from setup.
DEFAULT_LABEL_PREFIX = "dev"
#: §19.4: the watchdog runs every 60 s.
WATCHDOG_INTERVAL_S = 60
PLIST_MODE = 0o644
LOG_MODE = 0o600
#: launchd ``Umask`` for the jobs: files they create (logs) are 0600.
JOB_UMASK = 0o077
_RUN_TIMEOUT_S = 30.0
_ENV_KEYS = ("PATH", "HOME", "LANG")
#: P1a-DEFAULT: the non-secret docker client settings ``runners.base`` forwards to docker
#: and ssh (a socket path or URL, a context name, directories, a flag). Without them a
#: docker reachable only through DOCKER_HOST (Podman, a remote engine) fails every R2 job.
_DOCKER_ENV_KEYS = ("DOCKER_HOST", "DOCKER_CONTEXT", "DOCKER_CONFIG", "DOCKER_CERT_PATH", "DOCKER_TLS_VERIFY")
#: Kept by ``start_detached`` only (module docstring).
_DETACHED_ENV_KEYS = ("SSH_AUTH_SOCK",)
_PLIST_READ_MAX = 1 << 20
_ORCH_ENV_RE = re.compile(r"^ORCH_[A-Z0-9_]{1,64}$")
#: P1a-DEFAULT: PATH when the installer's environment has none.
_FALLBACK_PATH = "/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin"
_LABEL_PREFIX_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9.-]{0,63}$")
LABEL_PREFIX_HINT_KO = "영문·숫자로 시작하고 영문·숫자·점(.)·하이픈(-)만 64자까지 씁니다"
#: What the import check runs (``python -c``): both modules the jobs start, then prints
#: the folder of the orch it imported (compared with this CLI's, module docstring).
IMPORT_CHECK_CODE = f"import {MANAGER_MODULE}, {WATCHDOG_MODULE}, orch; print(orch.__path__[0])"
#: P1a-DEFAULT: how long the import check may take (a cold interpreter start on a busy Mac).
IMPORT_CHECK_TIMEOUT_S = 30.0
#: P1a-DEFAULT: how much of a log's end :func:`log_error_line` reads.
_LOG_TAIL_BYTES = 16 * 1024
_LOG_TAIL_LINES = 40
_PTH_READ_MAX = 1 << 16
_ERROR_LINE_RE = re.compile(
    r"Error\b|Exception\b|Errno|Operation not permitted|Permission denied|No module named|Fatal Python error"
)

Runner = Callable[..., "subprocess.CompletedProcess[Any]"]


class LaunchdError(Exception):
    """Install could not go ahead. ``message_ko`` is short Korean for the person."""

    def __init__(self, message_ko: str) -> None:
        super().__init__(message_ko)
        self.message_ko = message_ko


@dataclass(frozen=True, slots=True)
class InstallReport:
    plists: tuple[Path, ...]
    commands: tuple[tuple[str, ...], ...]  # every launchctl argv that ran, in order
    errors: tuple[str, ...] = ()  # Korean, one per failed bootstrap
    loaded: Mapping[str, bool] = field(default_factory=dict)
    #: Plists of this install under an older label prefix, booted out and removed (DN-28).
    removed: tuple[Path, ...] = ()

    @property
    def ok(self) -> bool:
        return not self.errors


# --------------------------------------------------------------------------- plist content


def check_label_prefix(prefix: str) -> str:
    """``prefix`` when launchd labels can start with it; LaunchdError otherwise."""
    # fullmatch: with match, "$" would also accept a trailing newline.
    if not isinstance(prefix, str) or not _LABEL_PREFIX_RE.fullmatch(prefix):
        raise LaunchdError(f"launchd 라벨 앞부분이 올바르지 않습니다: {prefix!r} ({LABEL_PREFIX_HINT_KO})")
    return prefix


def labels(prefix: str = DEFAULT_LABEL_PREFIX) -> tuple[str, str]:
    """(manager label, watchdog label)."""
    check_label_prefix(prefix)
    return f"{prefix}.agent-orchestrator.manager", f"{prefix}.agent-orchestrator.watchdog"


def resolve_label_prefix(paths: Paths | None, label_prefix: str | None = None) -> str:
    """The prefix given, else the one setup stored for ``paths``, else the library default."""
    if label_prefix is not None:
        return check_label_prefix(label_prefix)
    if paths is not None:
        from orch.owner_names import load_label_prefix  # owner_names imports this module

        stored = load_label_prefix(paths)
        if stored is not None:
            return stored
    return DEFAULT_LABEL_PREFIX


def default_agents_dir(home: str | os.PathLike[str] | None = None) -> Path:
    return Path(home or Path.home()) / "Library" / "LaunchAgents"


def manager_log(paths: Paths) -> Path:
    """Where the manager's stdout and stderr go when launchd or start_detached runs it."""
    return paths.logs / "manager.out.log"


def _watchdog_log(paths: Paths) -> Path:
    return paths.logs / "watchdog.out.log"


def _same_dir(a: str, b: Path) -> bool:
    try:
        return Path(a).resolve() == b
    except (OSError, RuntimeError, ValueError):
        return False


def child_pythonpath(orch_dir: str | os.PathLike[str] | None, search_path: Sequence[str]) -> str | None:
    """PYTHONPATH for a ``python -m orch.manager`` child so it imports the ``orch`` package
    in ``orch_dir`` (the directory of its ``__init__.py``); None when it needs none.

    ``search_path``: where that python looks without PYTHONPATH (:func:`site_search_path`;
    the job's working directory, the state root, holds no orch). When the first ``orch``
    there is not this one (none, or another copy, such as an older install), the parent of
    ``orch_dir`` alone is the answer. P1a-DEFAULT: the job runs the code of the CLI that
    set it up, never another copy that happens to be installed.
    No process is started: this is a guess, and :func:`install` and :func:`start_detached`
    check it with the job's own environment, correcting it when it is wrong (module
    docstring).
    """
    if orch_dir is None:
        return None
    pkg = Path(orch_dir).resolve()
    try:
        spec = importlib.machinery.PathFinder.find_spec("orch", [p for p in search_path if p])
    except (ImportError, OSError, ValueError):
        spec = None
    locations = list(spec.submodule_search_locations or ()) if spec is not None else []
    if any(_same_dir(loc, pkg) for loc in locations):
        return None
    return str(pkg.parent)


def pth_dirs(sitedir: str) -> list[str]:
    """Directories the ``.pth`` files of ``sitedir`` add to ``sys.path`` at start, as
    ``site`` reads them (sorted names; comment and blank lines skipped; only existing
    paths). ``import`` lines are not run, so a path they would add is not seen."""
    try:
        names = sorted(n for n in os.listdir(sitedir) if n.endswith(".pth") and not n.startswith("."))
    except OSError:
        return []
    out: list[str] = []
    for name in names:
        try:
            with open(os.path.join(sitedir, name), encoding="utf-8-sig", errors="replace") as f:
                lines = f.read(_PTH_READ_MAX).splitlines()
        except OSError:
            continue
        for line in lines:
            if not line.strip() or line.startswith("#") or line.startswith(("import ", "import\t")):
                continue
            path = os.path.join(sitedir, line.rstrip())
            if os.path.exists(path):
                out.append(path)
    return out


def site_search_path() -> list[str]:
    """Where a fresh ``sys.executable`` with no PYTHONPATH finds packages: the standard
    library, the user site when this python enables it, and the site directories with
    what their ``.pth`` files add. Built from the interpreter's configuration, never from
    this process's ``sys.path``, which PYTHONPATH, ``-m`` from a source directory or a
    test runner may have changed."""
    import site
    import sysconfig

    out: list[str] = []
    for key in ("stdlib", "platstdlib"):
        try:
            out.append(sysconfig.get_path(key))
        except KeyError:
            pass
    sitedirs = [site.getusersitepackages()] if site.ENABLE_USER_SITE else []
    for d in (*sitedirs, *site.getsitepackages()):
        if os.path.isdir(d):
            out += [d, *pth_dirs(d)]
    return list(dict.fromkeys(p for p in out if p))


def _orch_dir() -> Path | None:
    """The resolved folder of the imported orch package (None when it has no path)."""
    locations = list(getattr(orch, "__path__", ()))
    if not locations:
        return None
    try:
        return Path(locations[0]).resolve()
    except (OSError, RuntimeError, ValueError):
        return None


@functools.cache
def _child_pythonpath() -> str | None:
    """:func:`child_pythonpath` for the imported orch and ``sys.executable`` (decided once)."""
    return child_pythonpath(_orch_dir(), site_search_path())


def _env_value(key: str, value: str) -> str:
    """``value`` when it may go into a job's environment; LaunchdError otherwise."""
    if "\x00" in value or "\n" in value:
        raise LaunchdError(f"환경변수 {key} 값에 쓸 수 없는 글자가 있습니다")
    if redact.find(value):
        raise LaunchdError(f"환경변수 {key} 값이 비밀값처럼 보여 launchd 설정에 넣지 않았습니다")
    return value


def launch_env(environ: Mapping[str, str] | None = None, *, extra_keys: Sequence[str] = ()) -> dict[str, str]:
    """PATH, HOME, LANG, the docker client settings, ``extra_keys`` and ORCH_* overrides
    of ``environ``, and PYTHONPATH when ``sys.executable`` needs it to import this orch
    (:func:`child_pythonpath`; never ``environ``'s own); nothing else.

    Raises LaunchdError when a kept value looks like a secret (orch.redact).
    """
    env = dict(os.environ if environ is None else environ)
    out: dict[str, str] = {}
    for key in (*_ENV_KEYS, *_DOCKER_ENV_KEYS, *extra_keys):
        value = env.get(key)
        if value:
            out[key] = value
    out.setdefault("PATH", _FALLBACK_PATH)
    out.setdefault("LANG", "en_US.UTF-8")
    for key in sorted(env):
        if _ORCH_ENV_RE.match(key) and env[key]:
            out[key] = env[key]
    out.pop("PYTHONPATH", None)  # extra_keys cannot bring the parent's back
    root = _child_pythonpath()
    if root:
        out["PYTHONPATH"] = root
    for key, value in out.items():
        _env_value(key, value)
    return out


def _check_python(python: str) -> str:
    if not python or not os.path.isabs(python):
        raise LaunchdError("관리 프로그램을 돌릴 python 경로는 절대 경로여야 합니다")
    return python


# --------------------------------------------------------------------------- errors in output


def first_error_line(text: str) -> str | None:
    """The first line of ``text`` that reads as an error (an exception line, errno text,
    'No module named'); a traceback header and its indented frame lines are skipped."""
    for raw in text.splitlines():
        line = raw.strip()
        if not line or raw[:1].isspace() or line.startswith("Traceback"):
            continue
        if _ERROR_LINE_RE.search(line):
            return line
    return None


def _last_line(text: str) -> str | None:
    lines = [ln.strip() for ln in text.splitlines() if ln.strip()]
    return lines[-1] if lines else None


def log_size(path: Path) -> int:
    """Bytes in the log at ``path`` now (0 when missing, unreadable or not a regular file):
    where the next run's lines start, for :func:`log_error_line`."""
    try:
        st = os.stat(path, follow_symlinks=False)
    except OSError:
        return 0
    return st.st_size if stat.S_ISREG(st.st_mode) else 0


def log_error_line(path: Path, *, start: int = 0) -> str | None:
    """Of the last lines written to the log at ``path`` after byte ``start``: the first
    error line (:func:`first_error_line`), else the last line; redacted. None when nothing
    was written there. A symlink is not followed; only the end of the log is read."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
    except OSError:
        return None
    try:
        with os.fdopen(fd, "rb") as f:
            st = os.fstat(f.fileno())
            if not stat.S_ISREG(st.st_mode):
                return None
            size = st.st_size
            start = start if 0 <= start <= size else 0  # truncated since: read it all
            begin = max(start, size - _LOG_TAIL_BYTES)
            f.seek(begin)
            data = f.read(size - begin)
    except OSError:
        return None
    lines = data.decode("utf-8", "replace").splitlines()
    if begin > start:
        lines = lines[1:]  # the read started inside a line
    tail = "\n".join(lines[-_LOG_TAIL_LINES:])
    line = first_error_line(tail) or _last_line(tail)
    return redact.redact(line) if line else None


# --------------------------------------------------------------------------- import check


def _import_refusal_ko(python: str, why: str) -> str:
    # The fix first, then why and the long path: callers may cut the line (the home
    # screen at 200 characters). A uv environment has no pip.
    return (
        "관리 프로그램을 돌릴 python이 이 orch를 불러오지 못합니다. 그 python 환경에 orch를 설치하고 "
        "다시 하세요(uv 환경: uv pip install --python <그 python> -e <orch 저장소>, "
        f"그 밖: <그 python> -m pip install -e <orch 저장소>). 까닭: {why}. python: {python}"
    )


def _text(data: Any) -> str:
    return data.decode("utf-8", "replace") if isinstance(data, bytes) else (data or "")


def _import_once(run: Runner, python: str, env: Mapping[str, str]) -> tuple[str | None, str, bool]:
    """One import check run: (the orch folder it printed or None, why not, whether the
    python ran at all)."""
    try:
        cp = run(
            [python, "-c", IMPORT_CHECK_CODE],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=IMPORT_CHECK_TIMEOUT_S,
            check=False,
            env=dict(env),
            cwd="/",
        )
    except subprocess.TimeoutExpired:
        return None, f"{int(IMPORT_CHECK_TIMEOUT_S)}초 안에 끝나지 않았습니다", False
    except (OSError, subprocess.SubprocessError) as e:
        return None, f"실행하지 못했습니다 ({getattr(e, 'strerror', None) or type(e).__name__})", False
    if cp.returncode != 0:
        err = _text(cp.stderr)
        return None, first_error_line(err) or _last_line(err) or f"종료 코드 {cp.returncode}", True
    found = _last_line(_text(cp.stdout))
    return found, "" if found else "어느 orch를 불러왔는지 알려 주지 않았습니다", True


def _check_import(run: Runner, python: str, env: Mapping[str, str]) -> dict[str, str]:
    """The environment the jobs get: ``env`` when ``python`` imports the manager and the
    watchdog from this CLI's orch with exactly it, in ``/``, as the jobs will; else ``env``
    with PYTHONPATH set to this orch's folder when that does (one more run). LaunchdError
    when neither does, or the python cannot run (module docstring).

    P1a-DEFAULT: the job runs the code of the CLI that set it up, never another copy;
    a printed folder is compared resolved, so a symlinked site directory is the same orch.
    """
    want = _orch_dir()
    found, why, ran = _import_once(run, python, env)
    if found is not None and (want is None or _same_dir(found, want)):
        return dict(env)
    if ran and want is not None and env.get("PYTHONPATH") != str(want.parent):
        retry = {**env, "PYTHONPATH": _env_value("PYTHONPATH", str(want.parent))}
        found, why, _ = _import_once(run, python, retry)
        if found is not None and _same_dir(found, want):
            return retry
    if found is not None:
        why = f"다른 위치의 orch를 불러옵니다({found}). 이 orch: {want}"
    raise LaunchdError(_import_refusal_ko(python, redact.redact(why)[:200]))


def _popen_run(popen: Callable[..., Any]) -> Runner:
    """``subprocess.run`` look-alike on ``popen`` (own session; the group is killed on
    timeout): a caller whose ``popen`` refuses process starts refuses the check too."""

    def run(
        argv: Sequence[str], *, timeout: float | None = None, **kw: Any
    ) -> subprocess.CompletedProcess[Any]:
        kw.pop("check", None)
        if kw.pop("capture_output", False):
            kw["stdout"] = kw["stderr"] = subprocess.PIPE
        proc = popen(list(argv), start_new_session=True, close_fds=True, **kw)
        try:
            out, err = proc.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
            proc.communicate()
            raise
        return subprocess.CompletedProcess(list(argv), proc.returncode, out, err)

    return run


def _plist(d: Mapping[str, Any]) -> bytes:
    return plistlib.dumps(dict(d), fmt=plistlib.FMT_XML, sort_keys=True)


def manager_plist(
    paths: Paths,
    *,
    python: str,
    env: Mapping[str, str],
    label: str | None = None,
) -> bytes:
    """The manager agent: KeepAlive, RunAtLoad, ProcessType Interactive (module docstring)."""
    log = str(manager_log(paths))
    return _plist(
        {
            "Label": label or labels()[0],
            "ProgramArguments": [_check_python(python), "-m", MANAGER_MODULE],
            "RunAtLoad": True,
            "KeepAlive": True,
            "ProcessType": "Interactive",
            "WorkingDirectory": str(paths.state_root),
            "StandardOutPath": log,
            "StandardErrorPath": log,
            "EnvironmentVariables": dict(env),
            "Umask": JOB_UMASK,
        }
    )


def watchdog_plist(
    paths: Paths,
    *,
    python: str,
    env: Mapping[str, str],
    label: str | None = None,
    interval_s: int = WATCHDOG_INTERVAL_S,
) -> bytes:
    """The heartbeat watchdog: StartInterval, ProcessType Background (module docstring)."""
    if type(interval_s) is not int or interval_s < 10:
        raise LaunchdError("감시 간격은 10초 이상 정수여야 합니다")
    log = str(_watchdog_log(paths))
    return _plist(
        {
            "Label": label or labels()[1],
            "ProgramArguments": [_check_python(python), "-m", WATCHDOG_MODULE],
            "StartInterval": interval_s,
            # P1a-DEFAULT: first check one interval after load; the manager has just started.
            "RunAtLoad": False,
            "ProcessType": "Background",
            "WorkingDirectory": str(paths.state_root),
            "StandardOutPath": log,
            "StandardErrorPath": log,
            "EnvironmentVariables": dict(env),
            "Umask": JOB_UMASK,
        }
    )


# --------------------------------------------------------------------------- files


def _ensure_log(path: Path) -> None:
    """Create the log file 0600 if missing (never truncates, never follows a symlink)."""
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_NOFOLLOW | os.O_CLOEXEC, LOG_MODE)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise LaunchdError(f"기록 파일 자리에 일반 파일이 아닌 것이 있습니다: {path}")
        if stat.S_IMODE(st.st_mode) != LOG_MODE:
            os.fchmod(fd, LOG_MODE)
    finally:
        os.close(fd)


def _write_atomic(path: Path, data: bytes, mode: int) -> None:
    """Write ``path`` through a fresh temp file and rename; a symlink at ``path`` is replaced,
    never followed."""
    tmp = path.with_name(f".{path.name}.{os.getpid()}.tmp")
    try:
        os.unlink(tmp)
    except FileNotFoundError:
        pass
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC, mode)
    try:
        os.fchmod(fd, mode)
        view = memoryview(data)
        while view:
            n = os.write(fd, view)
            view = view[n:]
        os.fsync(fd)
    except BaseException:
        os.close(fd)
        os.unlink(tmp)
        raise
    os.close(fd)
    os.replace(tmp, path)


def _run(run: Runner, argv: Sequence[str]) -> subprocess.CompletedProcess[Any]:
    return run(
        list(argv),
        stdin=subprocess.DEVNULL,
        capture_output=True,
        timeout=_RUN_TIMEOUT_S,
        check=False,
        env={"PATH": "/usr/bin:/bin:/usr/sbin:/sbin"},
    )


def _uid(uid: int | None) -> int:
    return os.getuid() if uid is None else int(uid)


def _check_state_root(paths: Paths) -> None:
    """No manager can serve a socket path too long for sun_path; refuse to start one."""
    try:
        check_socket_path(paths.human_socket)
    except SocketPathTooLong as e:
        raise LaunchdError(e.message_ko) from None


def _plist_state_root(path: Path) -> str | None:
    """``WorkingDirectory`` of an existing plist (the state root of the install that wrote
    it), or None when there is none or it cannot be read (a symlink is not followed)."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC)
    except OSError:
        return None
    try:
        with os.fdopen(fd, "rb") as f:
            data = f.read(_PLIST_READ_MAX + 1)
        if len(data) > _PLIST_READ_MAX:
            return None
        d = plistlib.loads(data)
    except Exception:
        return None
    wd = d.get("WorkingDirectory") if isinstance(d, dict) else None
    return wd if isinstance(wd, str) and wd else None


def _check_label_owner(path: Path, label: str, paths: Paths, uid: int | None) -> None:
    """Refuse when ``label`` is registered by another install (another state root).

    P1a-DEFAULT: a plist whose state root no longer exists (deleted, moved, or on a volume
    that is not mounted) is a leftover: no manager can start from it, so it is replaced.
    """
    wd = _plist_state_root(path)
    if wd is None or wd == str(paths.state_root):
        return
    if os.path.realpath(wd) == os.path.realpath(paths.state_root):
        return
    if os.path.isabs(wd) and not os.path.lexists(wd):
        return
    raise LaunchdError(
        f"launchd 라벨 {label}을 다른 설치(상태 폴더 {wd})가 쓰고 있어 건드리지 않았습니다. "
        "이 설치는 launchd에 등록하지 말고 지금 띄우기를 쓰세요. "
        f"그 설치를 더 쓰지 않으면 'launchctl bootout gui/{_uid(uid)}/{label}'로 내리고 "
        f"{path}를 지운 뒤 다시 하세요"
    )


def _same_state_root(wd: str | None, paths: Paths) -> bool:
    if wd is None:
        return False
    return wd == str(paths.state_root) or os.path.realpath(wd) == os.path.realpath(paths.state_root)


def stale_labels(paths: Paths, keep: Sequence[str], agents_dir: Path) -> list[str]:
    """Labels of this install (its plist's WorkingDirectory is this state root) under
    another prefix than ``keep``: left behind when the person changed the prefix (DN-28)."""
    suffixes = tuple(label.split(".agent-orchestrator.", 1)[1] for label in labels())
    out: list[str] = []
    for path in sorted(agents_dir.glob("*.agent-orchestrator.*.plist")):
        label = path.name.removesuffix(".plist")
        if label in keep or label.rsplit(".", 1)[-1] not in suffixes or path.is_symlink():
            continue
        if _same_state_root(_plist_state_root(path), paths):
            out.append(label)
    return out


# --------------------------------------------------------------------------- launchctl


def install(
    paths: Paths,
    *,
    python: str,
    run: Runner = subprocess.run,
    agents_dir: str | os.PathLike[str] | None = None,
    environ: Mapping[str, str] | None = None,
    uid: int | None = None,
    label_prefix: str | None = None,
) -> InstallReport:
    """Write both plists (0644) and load them with ``launchctl bootstrap gui/<uid> <plist>``.

    ``label_prefix``: None is the stored prefix (:func:`resolve_label_prefix`).

    P1a-DEFAULT: an agent of this install already loaded under the same label is booted
    out first, so a second install picks up the new plist (``bootstrap`` refuses a loaded
    label). Agents of this install under an older prefix are booted out and their plists
    removed first (DN-28), so two managers never watch one state root. Raises LaunchdError
    before writing anything when the inputs are unusable, the state root cannot hold the
    socket, another install owns the labels, or ``python`` cannot import the manager of
    this orch with the jobs' environment (the check runs through ``run``; module docstring).
    """
    mgr_label, wd_label = labels(resolve_label_prefix(paths, label_prefix))
    env = launch_env(environ)
    plists = {
        mgr_label: manager_plist(paths, python=python, env=env, label=mgr_label),
        wd_label: watchdog_plist(paths, python=python, env=env, label=wd_label),
    }
    _check_state_root(paths)
    adir = Path(agents_dir) if agents_dir is not None else default_agents_dir()
    for label in plists:
        _check_label_owner(adir / f"{label}.plist", label, paths, uid)
    checked = _check_import(run, python, env)
    if checked != env:  # the check had to add this orch's folder (module docstring)
        env = checked
        plists = {
            mgr_label: manager_plist(paths, python=python, env=env, label=mgr_label),
            wd_label: watchdog_plist(paths, python=python, env=env, label=wd_label),
        }
    paths.ensure()
    _ensure_log(manager_log(paths))
    _ensure_log(_watchdog_log(paths))
    adir.mkdir(parents=True, exist_ok=True)
    domain = f"gui/{_uid(uid)}"
    written: list[Path] = []
    commands: list[tuple[str, ...]] = []
    errors: list[str] = []
    loaded: dict[str, bool] = {}
    removed: list[Path] = []
    for old in stale_labels(paths, tuple(plists), adir):
        argv = (LAUNCHCTL, "bootout", f"{domain}/{old}")
        commands.append(argv)
        try:
            _run(run, argv)
        except (OSError, subprocess.SubprocessError):
            pass
        try:
            os.unlink(adir / f"{old}.plist")
            removed.append(adir / f"{old}.plist")
        except FileNotFoundError:
            pass
    for label, data in plists.items():
        path = adir / f"{label}.plist"
        _write_atomic(path, data, PLIST_MODE)
        written.append(path)
        bootout = (LAUNCHCTL, "bootout", f"{domain}/{label}")
        commands.append(bootout)
        _run(run, bootout)  # not loaded yet is fine
        boot = (LAUNCHCTL, "bootstrap", domain, str(path))
        commands.append(boot)
        try:
            cp = _run(run, boot)
            ok = cp.returncode == 0
        except (OSError, subprocess.SubprocessError):
            ok = False
            cp = None
        loaded[label] = ok
        if not ok:
            rc = "?" if cp is None else cp.returncode
            errors.append(f"{label}: launchctl bootstrap 실패 (종료 코드 {rc})")
    return InstallReport(
        plists=tuple(written),
        commands=tuple(commands),
        errors=tuple(errors),
        loaded=loaded,
        removed=tuple(removed),
    )


def uninstall(
    paths: Paths,
    *,
    run: Runner = subprocess.run,
    agents_dir: str | os.PathLike[str] | None = None,
    uid: int | None = None,
    label_prefix: str | None = None,
) -> InstallReport:
    """``launchctl bootout`` both agents and remove their plists. The manager stops with it.

    ``label_prefix``: None is the stored prefix. Raises LaunchdError, before touching
    anything, when another install registered them.
    """
    adir = Path(agents_dir) if agents_dir is not None else default_agents_dir()
    names = labels(resolve_label_prefix(paths, label_prefix))
    for label in names:
        _check_label_owner(adir / f"{label}.plist", label, paths, uid)
    domain = f"gui/{_uid(uid)}"
    commands: list[tuple[str, ...]] = []
    removed: list[Path] = []
    for label in names:
        argv = (LAUNCHCTL, "bootout", f"{domain}/{label}")
        commands.append(argv)
        try:
            _run(run, argv)
        except (OSError, subprocess.SubprocessError):
            pass
        path = adir / f"{label}.plist"
        try:
            os.unlink(path)  # unlink never follows a symlink
            removed.append(path)
        except FileNotFoundError:
            pass
    return InstallReport(plists=tuple(removed), commands=tuple(commands))


def status(
    *,
    run: Runner = subprocess.run,
    uid: int | None = None,
    label_prefix: str | None = None,
    paths: Paths | None = None,
) -> dict[str, bool]:
    """label -> loaded, by ``launchctl print gui/<uid>/<label>`` exit status.

    ``label_prefix``: None is the prefix stored for ``paths``."""
    domain = f"gui/{_uid(uid)}"
    out: dict[str, bool] = {}
    for label in labels(resolve_label_prefix(paths, label_prefix)):
        try:
            cp = _run(run, (LAUNCHCTL, "print", f"{domain}/{label}"))
            out[label] = cp.returncode == 0
        except (OSError, subprocess.SubprocessError):
            out[label] = False
    return out


# --------------------------------------------------------------------------- start now


def start_detached(
    paths: Paths,
    *,
    python: str,
    popen: Callable[..., Any] = subprocess.Popen,
    environ: Mapping[str, str] | None = None,
) -> int:
    """Start ``python -m orch.manager`` in its own session; returns its pid.

    stdin is /dev/null and stdout/stderr append to :func:`manager_log` (0600), so the
    manager keeps running after the terminal closes. A second manager exits on its own
    (the manager lock, §2.1). Raises LaunchdError, starting nothing, when ``python``
    cannot import the manager of this orch with that environment (checked through
    ``popen``; the manager gets the environment the check settled on).
    """
    env = launch_env(environ, extra_keys=_DETACHED_ENV_KEYS)
    _check_python(python)
    _check_state_root(paths)
    env = _check_import(_popen_run(popen), python, env)
    paths.ensure()
    log = manager_log(paths)
    _ensure_log(log)
    fd = os.open(log, os.O_WRONLY | os.O_APPEND | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        proc = popen(
            [python, "-m", MANAGER_MODULE],
            stdin=subprocess.DEVNULL,
            stdout=fd,
            stderr=fd,
            cwd=str(paths.state_root),
            env=env,
            start_new_session=True,
            close_fds=True,
        )
    finally:
        os.close(fd)
    return int(proc.pid)
