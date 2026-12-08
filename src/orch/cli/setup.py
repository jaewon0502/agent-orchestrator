"""The first-run setup guide of `orch` (DESIGN §18.1 '처음 실행', §19.4 item 1).

Steps, in order (P1a):

1. ``init``: `orch init` (control templates, 0700 directories, DB).
2. ``claude_token``: ``security add-generic-password ... -w`` runs on the person's
   terminal so ``security`` itself asks for the token; orch never sees it (§6.3).
   Then the issue date is asked (Enter: today; DN-11). The manager is told with op
   ``cred_add`` when it runs; otherwise the time and the date go to setup.json and the
   manager takes them at start.
3. ``agy_login``: the free ``agy usage --output-format json`` (no model turn) checks
   that orch's agy login home 1 (``Paths.agy_home(1)``, owner decision 2026-12-07) is
   logged in (OWNER-OK 2026-12-06). On failure the guide says why (redacted) and offers
   the login itself (``orch.agyhome.run_login``, the same as ``orch-p0 agy-login``: agy
   on this terminal with HOME set to the login home; orch never reads the token); when
   the check cannot tell (as the manager's check: exit 0 without quota information, a
   timeout) it says so and suggests checking again. Either way it retries or skips; a
   skipped step stays unverified and the manager checks the login again later.
4. ``control_files``: aliases.toml ``[harness.agy.default] model`` filled and an R2
   runner enabled in hosts.toml, checked by validating the control files
   (:func:`check_control`). The Mac's Docker (docker_local) is recommended; remote
   hosts (a cloud VM or a personal server) are optional (owner decision 5).
5. ``cli`` (DN-27): the free ``--version``/``--help`` check of claude and agy
   (``cliver.ensure_pinned``, no model turn). A CLI outside the tested range gets the
   range and an install hint; it only warns and the guide goes on.
6. ``resident``: the names are detected (``orch.owner_names``: GitHub login, else the
   computer name) and stored; the step shows the launchd labels they give, what the
   two agents do and how to remove them, and lets the person change the prefix. Then
   LaunchAgents (launchd.install with that prefix) unless the person says n (§18.1
   "처음이면 launchd 상주·감시 작업을 등록한다"); otherwise an offer to start the manager
   now in the background, which leaves the step "skipped": it has no watchdog. After
   registering, the step is done only when the manager answers on its socket, waited for
   up to :data:`MANAGER_FIRST_START_WAIT_S` (the first launchd start may wait on a macOS
   folder-access prompt). Otherwise it shows the manager log and its first error line
   and offers to wait again; "n" leaves the agents registered and the step "skipped".
7. ``policy``: `policy diff` then `policy apply` through the socket (identity code).

Progress and the names are kept in ``<state_root>/setup.json`` (0600), so leaving in
the middle resumes at the first open step on the next `orch`. P1a-DEFAULT: a step the
person puts off ("n 나중에") counts as handled for the guide; the home screen's
'지금 할 일' keeps showing what is still missing (R2 runner, agy model, unapplied files).
"""

from __future__ import annotations

import os
import signal
import subprocess
import time
import tomllib
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field, replace
from pathlib import Path
from typing import Any

from orch import cliver, owner_names, redact
from orch.control.init import TEMPLATE_FILES, InitReport
from orch.control.schema import (
    ALIASES,
    DOCKER_KINDS,
    HOSTS,
    ControlError,
    apply_problems,
    parse_aliases,
    parse_control,
    parse_hosts,
)
from orch.control.snapshot import read_bundle
from orch.creds import CLAUDE_TOKEN_ACCOUNT, keychain_add_argv
from orch.human.client import HumanError, ManagerUnavailable, TtyIO, confirm_enter
from orch.human.protocol import Op
from orch.human.server import SocketPathTooLong, check_socket_path
from orch.launchd import (
    LABEL_PREFIX_HINT_KO,
    WATCHDOG_INTERVAL_S,
    LaunchdError,
    check_label_prefix,
    labels,
    log_error_line,
    log_size,
    manager_log,
)
from orch.owner_names import LocalNames, OwnerNames
from orch.paths import Paths

from .backend import ClientLike
from .fmt import clean_block, clean_line

__all__ = [
    "AGY_CHECK_TIMEOUT_S",
    "MANAGER_FIRST_START_WAIT_S",
    "MANAGER_WAIT_S",
    "STATE_FILE",
    "STEPS",
    "AgyLoginCheck",
    "CliCheck",
    "ControlCheck",
    "SetupDeps",
    "SetupGuide",
    "check_agy_login",
    "check_cli_version",
    "check_control",
    "load_state",
    "needs_setup",
    "popen_runner",
    "parse_issue_date",
    "save_state",
    "save_token_meta",
    "store_claude_token",
]

STATE_FILE = owner_names.SETUP_FILE
STATE_MODE = owner_names.SETUP_MODE
STEPS = ("init", "claude_token", "agy_login", "control_files", "cli", "resident", "policy")
_TITLES = {
    "init": "기본 폴더와 파일 만들기",
    "claude_token": "Claude 토큰 넣기",
    "agy_login": "agy 로그인 확인",
    "control_files": "제어 파일 확인",
    "cli": "CLI 버전 확인",
    "resident": "관리 프로그램 상주",
    "policy": "제어 파일 반영",
}
_HANDLED = ("done", "skipped")
#: P1a-DEFAULT: answers per step before the guide gives up (a closed terminal reads "").
_MAX_ANSWERS = 30
#: P1a-DEFAULT: retries of one step (Enter on a closed terminal must not loop forever).
_MAX_ROUNDS = 10
#: P1a-DEFAULT: how long the policy step waits for a manager started a moment ago.
MANAGER_WAIT_S = 10.0
#: P1a-DEFAULT: how long the resident step waits for the manager launchd starts first.
#: Long enough to notice and answer a macOS folder-access (privacy) prompt for python.
MANAGER_FIRST_START_WAIT_S = 120.0
#: P1a-DEFAULT: how long `agy usage` may take in the setup check.
AGY_CHECK_TIMEOUT_S = 30.0
_DIFF_LINES = 60
_RESUME_KO = "다음에 orch를 치면 남은 단계부터 이어 갑니다."
_PASTED_HERE_KO = (
    "여기에 붙여 넣은 글은 비밀값처럼 보여 아무 데도 남기지 않았습니다. 토큰은 security가 물을 때 넣으세요."
)


# --------------------------------------------------------------------------- control checks


@dataclass(frozen=True, slots=True)
class ControlCheck:
    agy_model_ok: bool
    r2_ok: bool
    errors: tuple[str, ...]  # Korean, from the file rules and the schema

    @property
    def ok(self) -> bool:
        return self.agy_model_ok and self.r2_ok and not self.errors


def check_control(paths: Paths) -> ControlCheck:
    """Read the control directory like `policy apply` would and say what is missing."""
    bundle = read_bundle(paths.control)
    errors = list(bundle.errors)
    agy_ok = r2_ok = False
    scratch: list[str] = []
    if ALIASES in bundle.files:
        try:
            aliases = parse_aliases(tomllib.loads(bundle.files[ALIASES]), scratch)
            alias = aliases.get("agy", {}).get("default")
            agy_ok = alias is not None and bool(alias.model)
        except tomllib.TOMLDecodeError:
            pass
    if HOSTS in bundle.files:
        try:
            hosts = parse_hosts(tomllib.loads(bundle.files[HOSTS]), scratch)
            r2_ok = any(h.enabled and h.kind in DOCKER_KINDS for h in hosts.values())
        except tomllib.TOMLDecodeError:
            pass
    if not bundle.errors:
        try:
            errors += apply_problems(parse_control(bundle.files))  # DN-04, DN-24 as at apply
        except ControlError as e:
            errors += e.errors
    return ControlCheck(agy_model_ok=agy_ok, r2_ok=r2_ok, errors=tuple(dict.fromkeys(errors)))


#: Owner decision 5 (2026-12-06): R2 on the Mac until P1c; remote hosts are optional.
R2_ADVICE_KO = (
    "      R2 장소는 이 맥의 Docker(docker_local)를 먼저 켜기를 권합니다.",
    "      원격 장소(클라우드 VM이나 개인 서버처럼 SSH와 docker가 되는 리눅스)는 "
    "있는 사람만 켜는 선택입니다.",
    "      P1c 전까지는 rootful docker인 원격 장소의 ssh 계정이 그 서버의 root와 같은 권한을 가집니다.",
)


def control_checklist(paths: Paths, check: ControlCheck) -> list[str]:
    """Checklist lines with the exact file paths (§18.1)."""

    def box(ok: bool) -> str:
        return "[x]" if ok else "[ ]"

    lines = [
        f"{box(check.agy_model_ok)} agy 모델 이름: {paths.control_file(ALIASES)}",
        "      [harness.agy.default] 의 model 칸에 agy가 보여 주는 Gemini 모델 이름을 적으세요",
        f"{box(check.r2_ok)} R2 실행 장소: {paths.control_file(HOSTS)}",
        "      [hosts.docker_local] 의 enabled = true 와 r2_image 를 적으세요 (이 맥의 Docker)",
    ]
    if not check.r2_ok:
        lines += R2_ADVICE_KO
    if check.errors:
        lines.append("검사 결과:")
        lines += ["  - " + clean_line(e, 240) for e in check.errors[:20]]
        if len(check.errors) > 20:
            lines.append(f"  … ({len(check.errors) - 20}개 더)")
    return lines


# --------------------------------------------------------------------------- state file


def state_path(paths: Paths) -> os.PathLike[str]:
    return paths.state_root / STATE_FILE


def load_state(paths: Paths) -> dict[str, str]:
    """step -> "done" | "skipped". A missing, unreadable or odd file is empty."""
    obj = owner_names.read_setup_file(paths)
    steps = obj.get("steps") if obj.get("v") == 1 else None
    if not isinstance(steps, dict):
        return {}
    return {k: v for k, v in steps.items() if k in STEPS and v in _HANDLED}


def save_state(paths: Paths, steps: Mapping[str, str]) -> None:
    """Write the state file atomically, 0600, never through a symlink; stored names, the
    token time (DN-11) and the launchd answer (DN-28) stay."""
    old = owner_names.read_setup_file(paths)
    obj: dict[str, Any] = {"v": 1, "steps": {k: steps[k] for k in STEPS if k in steps}}
    if old.get("v") == 1:
        for key in ("names", "claude_token"):
            if isinstance(old.get(key), dict):
                obj[key] = old[key]
        if old.get(LAUNCHD_DECLINED_KEY) is True:
            obj[LAUNCHD_DECLINED_KEY] = True
    owner_names.write_setup_file(paths, obj)


#: DN-28: the person said "하지 않음" to the launchd agents; the home screen stops asking.
LAUNCHD_DECLINED_KEY = "launchd_declined"


def _update_setup_file(paths: Paths, **values: Any) -> None:
    obj = owner_names.read_setup_file(paths)
    if obj.get("v") != 1:
        obj = {"v": 1, "steps": {}}
    obj.update(values)
    owner_names.write_setup_file(paths, obj)


def save_token_meta(paths: Paths, *, added_at: float, issued_at: float | None) -> None:
    """DN-11: when the token went in and was issued, for a manager that was not running
    (it takes them at start). Never the token."""
    issued = added_at if issued_at is None else issued_at
    _update_setup_file(paths, claude_token={"added_at": float(added_at), "issued_at": float(issued)})


def launchd_declined(paths: Paths) -> bool:
    obj = owner_names.read_setup_file(paths)
    return obj.get("v") == 1 and obj.get(LAUNCHD_DECLINED_KEY) is True


def set_launchd_declined(paths: Paths, declined: bool) -> None:
    obj = owner_names.read_setup_file(paths)
    if obj.get("v") != 1:
        obj = {"v": 1, "steps": {}}
    obj.pop(LAUNCHD_DECLINED_KEY, None)
    if declined:
        obj[LAUNCHD_DECLINED_KEY] = True
    owner_names.write_setup_file(paths, obj)


def parse_issue_date(text: str, now: float) -> float | None:
    """``YYYY-MM-DD`` (local midnight) -> epoch seconds; "" -> None (today). Raises
    ValueError for another shape or a day after today."""
    text = text.strip()
    if not text:
        return None
    t = time.mktime(time.strptime(text, "%Y-%m-%d"))
    if t > now:
        raise ValueError("future")
    return t


def base_ready(paths: Paths) -> bool:
    if not paths.control.is_dir() or not paths.db.is_file():
        return False
    return all((paths.control / name).is_file() for name in TEMPLATE_FILES)


def needs_setup(paths: Paths) -> bool:
    """Control dir, templates or DB missing, or a P1a setup step not handled yet (§18.1)."""
    if not base_ready(paths):
        return True
    state = load_state(paths)
    return any(state.get(s) not in _HANDLED for s in STEPS)


# --------------------------------------------------------------------------- shared steps


def store_claude_token(
    write: Callable[[str], None],
    run_attached: Callable[[Sequence[str]], int],
    client: ClientLike | None,
    *,
    name: str | None = None,
    ask_issued: Callable[[], float | None] | None = None,
    remember: Callable[[float | None], None] | None = None,
) -> bool:
    """Run ``security`` on the person's terminal, then tell the manager (op cred_add).

    The token goes from the terminal to ``security`` to the keychain; orch only sees
    the exit status. Returns True when the keychain took it. DN-11: ``ask_issued`` asks
    the issue date (None: today); without a manager, ``remember`` keeps it for the
    manager's next start (setup.json).
    """
    argv = keychain_add_argv(CLAUDE_TOKEN_ACCOUNT)
    write("security가 토큰을 두 번 묻습니다. 붙여 넣어도 화면에 보이지 않습니다.\n")
    try:
        rc = run_attached(argv)
    except OSError as e:
        write(f"security를 실행하지 못했습니다 ({clean_line(e.strerror or type(e).__name__, 80)}).\n")
        return False
    if rc != 0:
        write(f"키체인에 넣지 못했습니다 (security 종료 코드 {rc}).\n")
        return False
    write("키체인에 넣었습니다.\n")
    issued = ask_issued() if ask_issued is not None else None
    if client is None:
        if remember is not None:
            remember(issued)
        return True
    args: dict[str, Any] = {"kind": "claude-setup-token"}
    if name:
        args["name"] = name
    if issued is not None:
        args["issued_at"] = int(issued)
    try:
        client.call(Op.CRED_ADD, args)
        write("관리 프로그램에 알렸습니다.\n")
    except ManagerUnavailable:
        write("관리 프로그램이 떠 있지 않습니다. 뜨면 키체인에서 읽습니다.\n")
        if remember is not None:
            remember(issued)
    except HumanError as e:
        write(f"관리 프로그램에 알리지 못했습니다: {clean_line(e.message_ko, 200)}\n")
    return True


# --------------------------------------------------------------------------- agy login check

Runner = Callable[..., Any]  # subprocess.run calling convention


@dataclass(frozen=True, slots=True)
class AgyLoginCheck:
    """``state``: "ok"; "failed" (agy ran and exited non-zero: maybe not logged in);
    "unknown" (cannot tell: agy exited 0 without quota information, its output could not
    be read, it timed out or could not start; as the manager's "error", nothing is
    concluded about the login); or "missing" (no agy on PATH). ``reason_ko``: short,
    redacted, for the person."""

    state: str
    reason_ko: str = ""

    @property
    def ok(self) -> bool:
        return self.state == "ok"


def _reason(text: str) -> str:
    return clean_line(redact.redact(text), 160)


def check_agy_login(
    run: Runner,
    *,
    environ: Mapping[str, str],
    home: Path,
    timeout: float = AGY_CHECK_TIMEOUT_S,
) -> AgyLoginCheck:
    """Run ``agy usage --output-format json`` (the adapter's argv; no model turn) with HOME
    set to orch's agy login home ``home``, where the workers' agy login lives (owner
    decision 2026-12-07, §6.3). A home that does not exist yet is "failed" without
    running agy. ``run`` should stop agy at its login prompt
    (``orch.agyhome.account_query_runner``) instead of waiting out its 60 s OAuth wait.

    ok: exit 0 and the output parses with at least one quota bucket. The manager's rule
    (``orch.adapters.agy.classify_usage_run``) decides the rest: "failed" (the guide shows
    how to log in) only when agy's output reads as not logged in. Exit 0 without a bucket
    or with output it cannot read, any other non-zero exit (a network error), a timeout
    and a start failure are "unknown", never "not logged in": the guide suggests checking
    again or skipping (unverified).
    """
    from orch import problem_codes as pc
    from orch.adapters import agy as agy_mod
    from orch.adapters.detect import resolve_exe

    env_path = environ.get("PATH") or "/usr/bin:/bin"
    exe, problem = resolve_exe(agy_mod.HARNESS, env_path=env_path)
    if exe is None:
        if problem is not None and problem.code == pc.EXE_MISSING:
            return AgyLoginCheck("missing", "PATH에 agy가 없습니다")
        return AgyLoginCheck("failed", _reason(problem.detail if problem else "agy를 찾지 못했습니다"))
    from orch import agyhome, homelock

    if not agyhome.home_ready(home):
        return AgyLoginCheck("failed", "orch의 agy 로그인 홈이 아직 없습니다")
    try:
        with homelock.hold(home):  # one agy per login home, also against the manager (DN-20)
            cp = run(
                list(agy_mod.AgyAdapter.usage_argv(exe)),
                stdin=subprocess.DEVNULL,
                capture_output=True,
                env=agyhome.agy_env(home, {**environ, "PATH": env_path}),
                cwd=str(home),
                timeout=timeout,
                check=False,
            )
    except subprocess.TimeoutExpired:
        return AgyLoginCheck("unknown", f"{int(timeout)}초 안에 답하지 않았습니다")
    except (OSError, subprocess.SubprocessError) as e:
        detail = getattr(e, "strerror", None) or type(e).__name__
        return AgyLoginCheck("unknown", _reason(f"실행하지 못했습니다 ({detail})"))
    stdout, stderr = (
        v.decode("utf-8", "replace") if isinstance(v, bytes) else (v or "") for v in (cp.stdout, cp.stderr)
    )
    if cp.returncode != 0:
        state, why = agy_mod.classify_usage_run(cp.returncode, stdout, stderr)
        return AgyLoginCheck("failed" if state == "auth" else "unknown", _reason(why))
    try:
        buckets = agy_mod.parse_usage(stdout)
    except ValueError:
        return AgyLoginCheck("unknown", "agy usage 출력을 읽지 못했습니다")
    if not buckets:
        return AgyLoginCheck("unknown", "agy usage가 사용량 정보를 돌려주지 않았습니다")
    return AgyLoginCheck("ok")


def popen_runner(popen: Callable[..., Any]) -> Runner:
    """``subprocess.run`` look-alike on an injected ``popen`` (the CLI context's), for the
    guide's free checks: own session, so no controlling terminal; the whole group is
    killed on timeout. Tests that refuse process starts refuse these too."""

    def run(
        argv: Sequence[str], *, timeout: float | None = None, **kw: Any
    ) -> subprocess.CompletedProcess[Any]:
        kw.pop("check", None)
        if kw.pop("capture_output", False):
            kw["stdout"] = kw["stderr"] = subprocess.PIPE
        with popen(list(argv), start_new_session=True, close_fds=True, **kw) as proc:
            try:
                out, err = proc.communicate(timeout=timeout)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except (ProcessLookupError, PermissionError):
                    pass
                proc.wait()
                raise
        return subprocess.CompletedProcess(list(argv), proc.returncode, out, err)

    return run


# --------------------------------------------------------------------------- CLI versions (DN-27)

#: The CLIs the setup guide checks, in this order.
CLI_HARNESSES = ("claude", "agy")


@dataclass(frozen=True, slots=True)
class CliCheck:
    """``state``: "ok" (a usable pinned copy), "warn" (none: outside the tested range or
    not usable) or "unknown" (not checked here). ``message_ko``: cliver's own words."""

    harness: str
    state: str
    version: str | None = None
    message_ko: str = ""


def check_cli_version(paths: Paths, harness: str, *, run: Runner, env_path: str | None) -> CliCheck:
    """``cliver.ensure_pinned`` for ``harness`` with the CLI's runner (``--version`` and
    ``--help`` only, no model turn): the copy the manager would launch."""
    cap = cliver.CAPABILITIES[harness]
    try:
        pinned = cliver.CliVersions.for_paths(paths, run=run, env_path=env_path).ensure_pinned(cap)
    except Exception as e:  # OSError, a lock: say so, never stop the guide
        return CliCheck(harness, "warn", None, f"확인하지 못했습니다 ({type(e).__name__})")
    state = "ok" if pinned.ok else "warn"
    msg = pinned.message_ko or (f"{harness} {pinned.version}" if pinned.version else harness)
    return CliCheck(harness, state, pinned.version, clean_line(redact.redact(msg), 200))


def cli_warning_lines(check: CliCheck) -> list[str]:
    """What the person does about a CLI with no usable pinned copy (warn only)."""
    cap = cliver.CAPABILITIES.get(check.harness)
    tested = cap.tested_versions if cap is not None else "?"
    return [
        f"  {check.harness}: {check.message_ko}",
        f"    orch가 시험한 범위: {tested}",
        f"    {check.harness}를 업데이트하거나 그 범위의 버전을 공식 설치 안내대로 설치하면(PATH의 "
        f"{check.harness}) 관리 프로그램이 다음 점검에서 고정합니다.",
        f"    지금 버전을 그대로 쓰려면: orch-p0 cli accept {check.harness} <버전> "
        "(유료 점검, yes를 쳐야 시작)",
    ]


def _cli_check_unavailable(harness: str) -> CliCheck:
    return CliCheck(harness, "unknown", None, "이 실행에서는 확인할 수 없습니다")


def _hostname_names() -> OwnerNames:
    """Default of ``SetupDeps.detect_names``: the host name alone; runs nothing."""
    name, via = owner_names.computer_name(platform="none")
    return OwnerNames(kind="computer", name=name, via=via)


def _agy_check_unavailable() -> AgyLoginCheck:
    return AgyLoginCheck("unknown", "이 실행에서는 agy를 확인할 수 없습니다")


# --------------------------------------------------------------------------- the guide


@dataclass
class SetupDeps:
    init: Callable[[Paths], InitReport]
    run_attached: Callable[[Sequence[str]], int]
    install_launchd: Callable[..., Any]  # (paths, *, label_prefix) -> launchd.InstallReport
    start_manager: Callable[[Paths], int]  # -> pid
    client: Callable[[], ClientLike]  # a client whose identity prompt uses the guide's terminal
    clock: Callable[[], float]
    sleep: Callable[[float], None]
    manager_wait_s: float = MANAGER_WAIT_S
    first_start_wait_s: float = MANAGER_FIRST_START_WAIT_S
    #: GitHub login or computer name (owner_names.detect with the CLI's runner).
    detect_names: Callable[[], OwnerNames] = _hostname_names
    #: check_agy_login with the CLI's runner, in agy login home 1.
    check_agy: Callable[[], AgyLoginCheck] = _agy_check_unavailable
    #: The login itself (``orch.agyhome.run_login`` in login home 1): agy on this terminal.
    #: Returns its exit code. None: the guide only says to run ``orch-p0 agy-login``.
    login_agy: Callable[[], int] | None = None
    #: What ``login_agy`` will do, shown before it runs (``agyhome.login_plan_ko``).
    login_agy_plan: Callable[[], list[str]] = list
    #: check_cli_version with the CLI's runner (DN-27).
    check_cli: Callable[[str], CliCheck] = _cli_check_unavailable
    uid: int = field(default_factory=os.getuid)
    started_manager: bool = field(default=False, init=False)


class _Quit(Exception):
    pass


class SetupGuide:
    """Line-based guide on the person's terminal (cooked mode). ``run`` -> True when done."""

    def __init__(self, paths: Paths, io: TtyIO, deps: SetupDeps) -> None:
        self.paths = paths
        self.io = io
        self.deps = deps

    def _w(self, text: str) -> None:
        self.io.write(text)

    def _ask(self, prompt: str, allowed: Sequence[str]) -> str:
        """One answer out of ``allowed`` ("" is Enter). "q" raises _Quit when allowed."""
        for _ in range(_MAX_ANSWERS):
            self._w(prompt)
            raw = self.io.readline()
            if redact.find(raw):
                self._w(_PASTED_HERE_KO + "\n")
                continue
            ans = raw.strip().lower()
            if ans in allowed:
                if ans == "q":
                    raise _Quit()
                return ans
            self._w("다시 골라 주세요.\n")
        raise _Quit()

    def _read_text(self, prompt: str) -> str:
        """One free-text answer, stripped; a secret-looking one is dropped and asked again."""
        for _ in range(_MAX_ANSWERS):
            self._w(prompt)
            raw = self.io.readline()
            if redact.find(raw):
                self._w(_PASTED_HERE_KO + "\n")
                continue
            return raw.strip()
        raise _Quit()

    def run(self) -> bool:
        self._w("\norch 설정 안내\n중간에 나가도 다음에 orch를 치면 남은 단계부터 이어 갑니다.\n")
        state = load_state(self.paths)
        total = len(STEPS)
        for i, name in enumerate(STEPS, start=1):
            head = f"\n[{i}/{total}] {_TITLES[name]}"
            if name == "init" and base_ready(self.paths) and state.get(name) in _HANDLED:
                self._w(f"{head}: 됨\n")
                continue
            if name != "init" and state.get(name) in _HANDLED:
                self._w(f"{head}: {'됨' if state[name] == 'done' else '나중에 하기로 함'}\n")
                continue
            self._w(head + "\n")
            try:
                result = getattr(self, f"_step_{name}")()
            except _Quit:
                self._w(_RESUME_KO + "\n")
                return False
            if result == "pending":
                self._w(_RESUME_KO + "\n")
                return False
            state[name] = result
            save_state(self.paths, state)
        self._w("\n설정을 마쳤습니다. 홈 화면을 엽니다.\n")
        return True

    # -- steps: each returns "done", "skipped" or "pending"

    def _step_init(self) -> str:
        try:  # before anything is created: no manager could serve a too-long socket path
            check_socket_path(self.paths.human_socket)
        except SocketPathTooLong as e:
            self._w(f"{e.message_ko}\n")
            return "pending"
        report = self.deps.init(self.paths)
        self._w(
            f"폴더 {len(report.created_dirs)}개와 파일 {len(report.written_files)}개를 만들었습니다"
            f" (이미 있던 파일 {len(report.kept_files)}개는 그대로 둠).\n"
            f"제어 파일: {self.paths.control}\n"
        )
        for d in report.loose_dirs:
            if d in report.tightened_dirs:
                self._w(f"주의: {d} 는 다른 사용자도 읽거나 쓸 수 있어 0700으로 바꿨습니다.\n")
            else:
                self._w(f"주의: {d} 는 다른 사용자도 읽거나 쓸 수 있습니다. 이 사용자의 폴더로 바꾸세요.\n")
        return "done"

    def _step_claude_token(self) -> str:
        self._w(
            "다른 터미널에서 직접 `claude setup-token`을 실행해 토큰을 받아 두세요.\n"
            "Enter를 누르면 macOS security가 이 터미널에서 토큰을 묻습니다. orch는 토큰을 보지 않습니다.\n"
        )
        for _ in range(_MAX_ROUNDS):
            ans = self._ask("Enter 넣기 · n 나중에 · q 나가기 > ", ("", "n", "q"))
            if ans == "n":
                return "skipped"
            client = self._client_or_none()
            if store_claude_token(
                self._w,
                self.deps.run_attached,
                client,
                ask_issued=self._ask_issued,
                remember=lambda issued: save_token_meta(
                    self.paths, added_at=self.deps.clock(), issued_at=issued
                ),
            ):
                return "done"
        return "pending"

    def _ask_issued(self) -> float | None:
        """DN-11: the token's issue date, asked once; Enter is today."""
        for _ in range(_MAX_ROUNDS):
            text = self._read_text("토큰 발급일 (YYYY-MM-DD, Enter 오늘) > ")
            try:
                return parse_issue_date(text, self.deps.clock())
            except ValueError:
                self._w("날짜를 읽지 못했습니다. 2026-12-07 처럼 오늘이나 지난 날짜를 적으세요.\n")
        return None

    def _step_cli(self) -> str:
        self._w("claude와 agy 버전을 확인합니다(--version, --help). 모델을 부르지 않습니다.\n")
        for _ in range(_MAX_ROUNDS):
            checks = [self.deps.check_cli(h) for h in CLI_HARNESSES]
            if all(c.state == "unknown" for c in checks):
                self._w("여기서는 확인할 수 없습니다. 관리 프로그램이 시작할 때 다시 확인합니다.\n")
                return "skipped"
            for c in checks:
                if c.state == "ok":
                    self._w(f"  {c.harness}: {c.message_ko}\n")
                elif c.state == "unknown":
                    self._w(f"  {c.harness}: {c.message_ko}\n")
                else:
                    for line in cli_warning_lines(c):
                        self._w(line + "\n")
            if all(c.state != "warn" for c in checks):
                return "done"
            self._w("경고만 합니다. 이 CLI의 offering은 쓸 수 있는 버전이 고정될 때까지 돌지 않습니다.\n")
            ans = self._ask("Enter 계속 · r 다시 확인 · q 나가기 > ", ("", "r", "q"))
            if ans == "":
                return "done"
        return "pending"

    def _step_agy_login(self) -> str:
        # OWNER-OK 2026-12-06: checked with the free `agy usage` instead of the person's
        # word; the manager checks it again, so a skipped step is only "not verified".
        self._w("agy usage로 agy 로그인을 확인합니다. 모델을 부르지 않아 사용량이 들지 않습니다.\n")
        for _ in range(_MAX_ROUNDS):
            result = self.deps.check_agy()
            if result.ok:
                self._w("agy 로그인을 확인했습니다.\n")
                return "done"
            if result.state == "missing":
                self._w("agy를 찾지 못했습니다 (PATH에 없음). agy를 설치한 뒤 다시 확인하세요.\n")
            elif result.state == "unknown":
                # Cannot tell (owner decision 5, as the manager): not "not logged in".
                self._w(
                    f"agy 로그인 여부를 알 수 없습니다: {clean_line(result.reason_ko, 200)}\n"
                    "잠시 뒤 다시 확인해 보세요. 건너뛰면 확인하지 않은 것으로 적어 두고 "
                    "관리 프로그램이 나중에 다시 확인합니다.\n"
                )
            else:
                self._w(
                    f"agy 로그인을 확인하지 못했습니다: {clean_line(result.reason_ko, 200)}\n"
                    "작업자는 orch 전용 agy 로그인 홈을 씁니다. 그 홈에서 한 번 로그인해야 합니다"
                    + (
                        " (l: 지금 로그인).\n"
                        if self.deps.login_agy
                        else ": 다른 터미널에서 orch-p0 agy-login\n"
                    )
                )
            if self.deps.login_agy is not None and result.state == "failed":
                ans = self._ask(
                    "l 지금 로그인 · r 다시 확인 · s 건너뛰기 · q 나가기 > ", ("l", "r", "s", "q")
                )
            else:
                ans = self._ask("r 다시 확인 · s 건너뛰기 · q 나가기 > ", ("r", "s", "q"))
            if ans == "s":
                self._w("확인하지 않은 채로 넘어갑니다. 관리 프로그램이 나중에 다시 확인합니다.\n")
                return "skipped"
            if ans == "l" and self.deps.login_agy is not None:
                for line in self.deps.login_agy_plan():
                    self._w(line + "\n")
                rc = self.deps.login_agy()
                self._w(f"agy가 끝났습니다(종료 코드 {rc}). 로그인을 다시 확인합니다.\n")
        return "pending"

    def _step_control_files(self) -> str:
        for _ in range(_MAX_ROUNDS):
            check = check_control(self.paths)
            for line in control_checklist(self.paths, check):
                self._w(line + "\n")
            if check.ok:
                self._w("모두 됐습니다.\n")
                return "done"
            self._w("파일을 고친 뒤 Enter를 누르면 다시 확인합니다.\n")
            ans = self._ask("Enter 다시 확인 · n 나중에 · q 나가기 > ", ("", "n", "q"))
            if ans == "n":
                return "skipped"
        return "pending"

    def _names(self) -> LocalNames:
        """The stored names, or detect and store them (commit identity and label prefix)."""
        local = owner_names.load_local(self.paths)
        if local is None:
            self._w("이름을 찾습니다 (GitHub 로그인, 없으면 이 컴퓨터 이름).\n")
            local = owner_names.local_names_for(self.deps.detect_names())
            owner_names.save_local(self.paths, local)
        return local

    def _show_resident(self, local: LocalNames) -> None:
        mgr, wd = labels(local.label_prefix)
        detected = OwnerNames(kind=local.kind, name=local.name, via="")
        if local.label_prefix != detected.label_prefix:
            origin = "직접 정함"
        elif local.kind == "github":
            origin = f"GitHub 로그인 {local.name}에서 정함"
        else:
            origin = f"이 컴퓨터 이름 {local.name}에서 정함"
        self._w(
            "로그인할 때 저절로 뜨도록 launchd(LaunchAgents)에 두 작업을 등록할 수 있습니다:\n"
            f"  {mgr}\n  {wd}\n"
            "관리 프로그램은 로그인하면 뜨고 죽으면 다시 뜹니다. "
            f"감시 작업은 {WATCHDOG_INTERVAL_S}초마다 관리 프로그램이 멈췄는지 봅니다.\n"
            f"지울 때는 launchctl bootout gui/{self.deps.uid}/<라벨> 로 둘 다 내리고 "
            "~/Library/LaunchAgents/<라벨>.plist 를 지웁니다.\n"
            f"라벨 앞부분 {local.label_prefix} ({origin})은 e 로 바꿀 수 있습니다.\n"
            f"orch가 만드는 커밋의 작성자: {local.identity.name} <{local.identity.email}>\n"
        )

    def _edit_prefix(self, local: LocalNames) -> LocalNames:
        for _ in range(_MAX_ROUNDS):
            text = self._read_text(f"새 앞부분 (지금 {local.label_prefix}, Enter 그대로 둠) > ")
            if not text:
                return local
            try:
                check_label_prefix(text)
            except LaunchdError:
                self._w(f"쓸 수 없는 앞부분입니다. {LABEL_PREFIX_HINT_KO}.\n")
                continue
            local = replace(local, label_prefix=text)
            owner_names.save_local(self.paths, local)
            return local
        return local

    def _step_resident(self) -> str:
        local = self._names()
        # P1a-DEFAULT: Enter registers (§18.1, §19.4); the watchdog exists only with launchd.
        for _ in range(_MAX_ROUNDS):
            self._show_resident(local)
            ans = self._ask(
                "등록할까요? Y 등록 · e 앞부분 바꾸기 · n 안 함 · q 나가기 > ", ("y", "e", "n", "", "q")
            )
            if ans != "e":
                break
            local = self._edit_prefix(local)
        else:
            return "pending"
        if ans in ("y", ""):
            log = manager_log(self.paths)
            log_start = log_size(log)  # the new manager's lines come after this
            try:
                report = self.deps.install_launchd(self.paths, label_prefix=local.label_prefix)
            except Exception as e:  # LaunchdError, OSError: report and let the person decide
                msg = getattr(e, "message_ko", None) or type(e).__name__
                self._w(f"등록하지 못했습니다: {clean_line(msg, 400)}\n")
                return "pending"
            for err in getattr(report, "errors", ()):
                self._w(f"  {clean_line(err, 200)}\n")
            if getattr(report, "errors", ()):
                self._w("launchd 등록이 끝나지 않았습니다.\n")
                return "pending"
            self.deps.started_manager = True
            return self._await_first_start(log, log_start)
        if self._manager_up():
            self._w("관리 프로그램이 이미 떠 있습니다.\n")
            return "skipped"
        ans = self._ask(
            "지금 관리 프로그램을 백그라운드로 띄울까요? y 띄움 · N 나중에 > ", ("y", "n", "", "q")
        )
        if ans != "y":
            return "skipped"
        try:
            pid = self.deps.start_manager(self.paths)
        except Exception as e:
            msg = getattr(e, "message_ko", None) or type(e).__name__
            self._w(f"띄우지 못했습니다: {clean_line(msg, 400)}\n")
            return "pending"
        self.deps.started_manager = True
        self._w(f"띄웠습니다 (pid {pid}). launchd 감시 작업은 없습니다.\n")
        return "skipped"

    def _await_first_start(self, log: Path, log_start: int) -> str:
        """After launchd registration: "done" only once the manager answers; otherwise its
        log and first error line, and another wait on Enter."""
        wait_s = self.deps.first_start_wait_s
        self._w(
            f"launchd에 등록했습니다. 관리 프로그램이 답하기를 기다립니다 (최대 {int(wait_s)}초).\n"
            "macOS가 python의 폴더 접근을 물으면 허용을 누르세요.\n"
        )
        for _ in range(_MAX_ROUNDS):
            if self._wait_for_manager(wait_s) is not None:
                self._w("관리 프로그램이 떴습니다.\n")
                return "done"
            self._w(f"관리 프로그램이 {int(wait_s)}초 안에 답하지 않았습니다.\n기록 파일: {log}\n")
            line = log_error_line(log, start=log_start)
            if line:
                self._w(f"기록 끝부분의 첫 오류: {clean_line(line, 300)}\n")
            else:
                self._w("등록한 뒤로 관리 프로그램이 기록에 남긴 것이 없습니다.\n")
            self._w(
                "macOS 접근 허용 창이 떠 있으면 허용하세요. 'No module named'나 'Operation not permitted'가 "
                "보이면 시스템 설정 > 개인정보 보호 및 보안 > 파일 및 폴더(없으면 전체 디스크 접근 권한)에서 "
                "python을 허용합니다. launchd가 관리 프로그램을 다시 띄웁니다.\n"
            )
            ans = self._ask("Enter 다시 기다리기 · n 나중에 · q 나가기 > ", ("", "n", "q"))
            if ans == "n":
                # P1a-DEFAULT: the agents stay registered (launchd keeps restarting the
                # manager); "skipped", never "done", since it was not seen answering.
                self._w("launchd 등록은 그대로 둡니다. 관리 프로그램이 뜨면 홈 화면에 보입니다.\n")
                return "skipped"
        return "pending"

    def _step_policy(self) -> str:
        for _ in range(_MAX_ROUNDS):
            client = self._wait_for_manager(self.deps.manager_wait_s if self.deps.started_manager else 0.0)
            if client is None:
                self._w("관리 프로그램이 떠 있지 않아 반영하지 못했습니다.\n")
                if self.deps.started_manager:
                    self._w(f"기록 파일: {manager_log(self.paths)}\n")
                ans = self._ask("Enter 다시 시도 · n 나중에 · q 나가기 > ", ("", "n", "q"))
                if ans == "n":
                    return "skipped"
                continue
            try:
                diff = client.call(Op.POLICY_DIFF)
                plan_hash = diff.get("plan_hash")
                if diff.get("changed") is False:
                    self._w("이미 반영돼 있습니다.\n")
                    return "done"
                if not isinstance(plan_hash, str):
                    raise HumanError("bad_response", "관리 프로그램 응답에 계획 해시가 없습니다")
                for line in clean_block(diff.get("diff", ""), max_lines=_DIFF_LINES):
                    self._w(line + "\n")
                if not confirm_enter(self.io, f"제어 파일 반영: 계획 {plan_hash[:12]}"):
                    ans = self._ask("Enter 다시 보기 · n 나중에 · q 나가기 > ", ("", "n", "q"))
                    if ans == "n":
                        return "skipped"
                    continue
                client.call(Op.POLICY_APPLY, {"plan_hash": plan_hash})
            except ManagerUnavailable:
                self._w("관리 프로그램과 연결이 끊겼습니다.\n")
                ans = self._ask("Enter 다시 시도 · n 나중에 · q 나가기 > ", ("", "n", "q"))
                if ans == "n":
                    return "skipped"
                continue
            except HumanError as e:
                for line in clean_block(e.message_ko, max_lines=20):
                    self._w(line + "\n")
                ans = self._ask("고친 뒤 Enter 다시 시도 · n 나중에 · q 나가기 > ", ("", "n", "q"))
                if ans == "n":
                    return "skipped"
                continue
            self._w("반영했습니다.\n")
            return "done"
        return "pending"

    # -- manager

    def _client_or_none(self) -> ClientLike | None:
        return self.deps.client() if self._manager_up() else None

    def _manager_up(self) -> bool:
        try:
            self.deps.client().call(Op.STATUS)
        except ManagerUnavailable:
            return False
        except HumanError:
            return True  # it answered
        return True

    def _wait_for_manager(self, wait_s: float) -> ClientLike | None:
        """A client once the manager answers (:meth:`_manager_up`), asked every 0.5 s for up
        to ``wait_s``; None when it never did (0: asked once)."""
        deadline = self.deps.clock() + wait_s
        while True:
            if self._manager_up():
                return self.deps.client()
            if self.deps.clock() >= deadline:
                return None
            self.deps.sleep(0.5)
