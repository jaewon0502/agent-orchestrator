"""agy login homes (owner decision 2026-12-07, DESIGN §6.3, §17.6, §19.1).

agy 1.5.25 keeps its login per HOME: in the paid P0 run of 2026-12-07 every launch with
a fresh HOME printed "Authentication required. Please visit the URL to log in" and
waited 60 s on an OAuth code. So agy runs with HOME set to a persistent, orch-owned
login home under the private state root (``Paths.agy_home(n)``, 0700, outside any
repository), never the person's HOME and never a fresh per-attempt HOME. The person logs
in once per home (``orch-p0 agy-login``, or the setup guide's agy step); workers,
judges, the manager's login check and the P0 checks then reuse it, one agy process per
home at a time (per_home, DN-20).

Here: the homes' paths and creation, the interactive login (agy itself on the person's
terminal; orch never reads the token), and the free status check (``agy usage
--output-format json``, an account query without a model turn) with a runner that stops
agy as soon as it asks for a login instead of waiting out its OAuth prompt.
"""

from __future__ import annotations

import contextlib
import os
import signal
import stat
import subprocess
import threading
import time
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from orch import homelock
from orch.adapters import agy as agy_mod
from orch.paths import Paths

#: P1a-DEFAULT: login homes when policy.toml has no ``[agy] login_homes``.
DEFAULT_LOGIN_HOMES = 1
#: The person's to-do when no home is logged in (manager, P0 checks, setup guide).
LOGIN_COMMAND = "orch-p0 agy-login"
LOGIN_TODO_KO = f"agy 로그인 필요: {LOGIN_COMMAND}"
#: P1a-DEFAULT: how long one free status query may take.
STATUS_TIMEOUT_S = 60.0
#: How often the account-query runner looks at agy's stderr for the login prompt.
_POLL_S = 0.1

Runner = Callable[..., Any]  # subprocess.run calling convention


class LoginHomeUnsafe(PermissionError):
    """A login home path exists but is not a private directory of this user."""


def login_homes(paths: Paths, count: int = DEFAULT_LOGIN_HOMES) -> tuple[Path, ...]:
    """Login homes 1..``count`` (``Paths.agy_login_homes``)."""
    return paths.agy_login_homes(count)


def home_number(paths: Paths, home: Path) -> int | None:
    """``n`` of ``agy-homes/<n>``, None for any other path."""
    try:
        rel = Path(home).relative_to(paths.agy_homes)
    except ValueError:
        return None
    return int(rel.name) if len(rel.parts) == 1 and rel.name.isdigit() else None


def ensure_login_home(home: Path, *, uid: int | None = None) -> Path:
    """Create ``home`` and its parents with mode 0700 and refuse one that is a symlink,
    not a directory, another user's, or open to group or others (§19.1)."""
    uid = os.getuid() if uid is None else uid
    home = Path(os.path.abspath(home))
    # mkdir(parents=True) would give missing parents the umask's mode (0755 for the state
    # root when the login comes before `orch init`): each missing one is made 0700 here.
    for d in [*reversed(home.parents), home]:
        if not os.path.lexists(d):
            with contextlib.suppress(FileExistsError):
                d.mkdir(mode=0o700)
    for d in (home.parent, home):
        st = os.lstat(d)
        if not stat.S_ISDIR(st.st_mode) or st.st_uid != uid:
            raise LoginHomeUnsafe(f"agy login home is not a directory of this user: {d}")
        if stat.S_IMODE(st.st_mode) & 0o077:
            os.chmod(d, 0o700)
    return home


def home_ready(home: Path, *, uid: int | None = None) -> bool:
    """``home`` exists as this user's directory (not a symlink). Says nothing of the login."""
    uid = os.getuid() if uid is None else uid
    try:
        st = os.lstat(home)
    except OSError:
        return False
    return stat.S_ISDIR(st.st_mode) and st.st_uid == uid


def agy_env(home: Path, environ: Mapping[str, str], *, interactive: bool = False) -> dict[str, str]:
    """Environment of an agy run in a login home: PATH, LANG, HOME and auto-update off
    (§4.7); ``interactive`` adds TERM for agy's own login screen."""
    env = {
        "PATH": environ.get("PATH") or "/usr/bin:/bin",
        "HOME": str(home),
        "LANG": environ.get("LANG") or "en_US.UTF-8",
        **agy_mod.AUTOUPDATE_ENV,
    }
    if interactive:
        env["TERM"] = environ.get("TERM") or "xterm-256color"
    return env


def login_argv(exe: str) -> tuple[str, ...]:
    """agy itself, interactive: its "Authentication required" text says "Run 'agy' to log
    in" (1.5.25). P0-CONFIRM: that a plain interactive start offers the login and spends
    nothing until the person types a prompt."""
    return (exe,)


def login_plan_ko(exe: str, home: Path, n: int) -> list[str]:
    """What ``orch-p0 agy-login`` says before it starts agy."""
    return [
        f"agy 로그인 홈 {n}: {home}",
        "이 폴더를 HOME으로 두고 agy를 대화형으로 띄웁니다. 작업자·판정자·P0 점검이 이 로그인을 함께 씁니다.",
        f"실행: HOME={home} {exe}",
        "agy가 보여 주는 안내대로 브라우저에서 Google 계정으로 로그인하고 받은 코드를 붙여 넣으세요.",
        "로그인이 끝나면 프롬프트는 입력하지 말고(모델 사용량이 듭니다) agy를 닫으세요(Ctrl+C).",
        "orch는 로그인 토큰을 읽지 않습니다. 닫은 뒤 무료 agy usage로 로그인됐는지 확인합니다.",
    ]


def run_login(
    exe: str,
    home: Path,
    *,
    environ: Mapping[str, str],
    run: Runner = subprocess.run,
) -> int:
    """Start agy on the person's terminal with HOME = ``home`` (stdin, stdout and stderr
    inherited) and return its exit code. orch reads nothing agy writes there. Raises
    ``homelock.HomeBusy`` while another orch run uses the home (DN-20)."""
    ensure_login_home(home)
    with homelock.hold(home):
        cp = run(
            list(login_argv(exe)), env=agy_env(home, environ, interactive=True), cwd=str(home), check=False
        )
    return int(getattr(cp, "returncode", 1) or 0)


# ------------------------------------------------------------------ the free status check


def run_account_query(
    argv: Sequence[str],
    *,
    timeout: float | None = None,
    popen: Callable[..., Any] = subprocess.Popen,
    **kwargs: Any,
) -> Any:
    """``subprocess.run`` look-alike for agy's account queries (``agy usage``, ``agy
    models``): its own process group, killed whole on timeout, and stopped at once when
    agy's stderr shows the login prompt (``agy.LOGIN_PROMPT_RE``): agy 1.5.25 would
    otherwise wait 60 s for an OAuth code. The stderr it returns holds the prompt, so
    ``agy.classify_usage_run`` reads the run as not logged in.
    """
    kwargs.pop("check", None)
    if kwargs.pop("capture_output", False):
        kwargs["stdout"] = kwargs["stderr"] = subprocess.PIPE
    out: list[bytes] = []
    err: list[bytes] = []
    with popen(list(argv), start_new_session=True, close_fds=True, **kwargs) as proc:
        readers = [
            threading.Thread(target=_drain, args=(proc.stdout, out), daemon=True),
            threading.Thread(target=_drain, args=(proc.stderr, err), daemon=True),
        ]
        for t in readers:
            t.start()
        deadline = None if timeout is None else time.monotonic() + timeout
        while proc.poll() is None:
            if agy_mod.LOGIN_PROMPT_RE.search(b"".join(err).decode("utf-8", "replace")):
                _kill_group(proc.pid, signal.SIGTERM)
                try:
                    proc.wait(2.0)
                except subprocess.TimeoutExpired:
                    _kill_group(proc.pid, signal.SIGKILL)
                break
            if deadline is not None and time.monotonic() >= deadline:
                _kill_group(proc.pid, signal.SIGKILL)
                proc.wait()
                raise subprocess.TimeoutExpired(list(argv), timeout or 0.0)
            time.sleep(_POLL_S)
        proc.wait()
        for t in readers:
            t.join(timeout=2.0)
    stdout, stderr = b"".join(out), b"".join(err)
    return subprocess.CompletedProcess(list(argv), proc.returncode, stdout, stderr)


def account_query_runner(popen: Callable[..., Any]) -> Runner:
    """``run_account_query`` on an injected ``popen`` (the CLI context's)."""

    def run(argv: Sequence[str], **kwargs: Any) -> Any:
        return run_account_query(argv, popen=popen, **kwargs)

    return run


def _drain(stream: Any, sink: list[bytes]) -> None:
    if stream is None:
        return
    read = getattr(stream, "read1", None) or stream.read
    try:
        while chunk := read(1 << 16):
            sink.append(chunk if isinstance(chunk, bytes) else str(chunk).encode("utf-8", "replace"))
    except (OSError, ValueError):
        pass


def _kill_group(pgid: int, sig: int) -> None:
    try:
        os.killpg(pgid, sig)
    except (ProcessLookupError, PermissionError):
        pass


@dataclass(frozen=True, slots=True)
class HomeStatus:
    """One login home: "ok" (logged in), "auth" (not logged in, or no home yet) or
    "error" (cannot tell: a timeout, a network error, an answer it cannot read)."""

    home: Path
    state: str
    reason_ko: str = ""

    @property
    def ok(self) -> bool:
        return self.state == "ok"


def query_home(
    exe: str,
    home: Path,
    *,
    argv_for: Callable[[str], tuple[str, ...]] = agy_mod.AgyAdapter.usage_argv,
    environ: Mapping[str, str],
    run: Runner = run_account_query,
    timeout: float = STATUS_TIMEOUT_S,
) -> tuple[int, str, str]:
    """One account query in ``home``: (exit code, stdout, stderr). Raises what ``run``
    raises (``subprocess.TimeoutExpired``, ``OSError``) and ``homelock.HomeBusy`` (an
    ``OSError``) while another orch run uses the home (DN-20)."""
    with homelock.hold(home):
        cp = run(
            list(argv_for(exe)),
            stdin=subprocess.DEVNULL,
            capture_output=True,
            env=agy_env(home, environ),
            cwd=str(home),
            timeout=timeout,
            check=False,
        )
    return cp.returncode, _text(cp.stdout), _text(cp.stderr)


def home_status(
    exe: str,
    home: Path,
    *,
    environ: Mapping[str, str],
    run: Runner = run_account_query,
    timeout: float = STATUS_TIMEOUT_S,
) -> HomeStatus:
    """Is ``home`` logged in? The free ``agy usage --output-format json`` there, read with
    the manager's rule (``agy.classify_usage_run``). A home that does not exist is "auth"
    without running agy."""
    if not home_ready(home):
        return HomeStatus(home, "auth", "로그인 홈이 아직 없습니다")
    try:
        code, out, err = query_home(exe, home, environ=environ, run=run, timeout=timeout)
    except subprocess.TimeoutExpired:
        return HomeStatus(home, "error", f"agy usage가 {int(timeout)}초 안에 답하지 않음")
    except homelock.HomeBusy:
        return HomeStatus(home, "error", "다른 orch 실행이 이 로그인 홈을 쓰는 중")
    except (OSError, subprocess.SubprocessError) as e:
        return HomeStatus(home, "error", f"agy usage를 실행하지 못함({type(e).__name__})")
    state, reason = agy_mod.classify_usage_run(code, out, err)
    return HomeStatus(home, state, reason)


def _text(v: Any) -> str:
    return v.decode("utf-8", "replace") if isinstance(v, bytes) else (v or "")
