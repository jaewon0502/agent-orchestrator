"""The first-run setup guide of `orch` (DESIGN §18.1 '처음 실행', §19.4 item 1).

Steps, in order (P1a):

1. ``init``: `orch init` (control templates, 0700 directories, DB).
2. ``claude_token``: ``security add-generic-password ... -w`` runs on the person's
   terminal so ``security`` itself asks for the token; orch never sees it (§6.3).
   The manager is told with op ``cred_add`` when it runs.
3. ``agy_login``: the person logs in to agy on the worker OS user themselves (a
   checklist item; orch never runs agy).
4. ``control_files``: aliases.toml ``[harness.agy.default] model`` filled and an R2
   runner enabled in hosts.toml (docker_local or a docker_remote VM), checked by
   validating the control files (:func:`check_control`).
5. ``resident``: LaunchAgents (launchd.install) unless the person says n (§18.1 "처음이면
   launchd 상주·감시 작업을 등록한다"); otherwise an offer to start the manager now in the
   background, which leaves the step "skipped": it has no watchdog.
6. ``policy``: `policy diff` then `policy apply` through the socket (identity code).

Progress is kept in ``<state_root>/setup.json`` (0600), so leaving in the middle
resumes at the first open step on the next `orch`. P1a-DEFAULT: a step the person
puts off ("n 나중에") counts as handled for the guide; the home screen's '지금 할 일'
keeps showing what is still missing (R2 runner, agy model, unapplied files).
"""

from __future__ import annotations

import json
import os
import stat
import tomllib
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field
from typing import Any

from orch import redact
from orch.control.init import TEMPLATE_FILES, InitReport
from orch.control.schema import (
    ALIASES,
    DOCKER_KINDS,
    HOSTS,
    ControlError,
    parse_aliases,
    parse_control,
    parse_hosts,
)
from orch.control.snapshot import read_bundle
from orch.creds import CLAUDE_TOKEN_ACCOUNT, keychain_add_argv
from orch.human.client import HumanError, ManagerUnavailable, TtyIO, confirm_enter
from orch.human.protocol import Op
from orch.human.server import SocketPathTooLong, check_socket_path
from orch.paths import Paths

from .backend import ClientLike
from .fmt import clean_block, clean_line

__all__ = [
    "STATE_FILE",
    "STEPS",
    "ControlCheck",
    "SetupDeps",
    "SetupGuide",
    "check_control",
    "load_state",
    "needs_setup",
    "save_state",
    "store_claude_token",
]

STATE_FILE = "setup.json"
STATE_MODE = 0o600
STEPS = ("init", "claude_token", "agy_login", "control_files", "resident", "policy")
_TITLES = {
    "init": "기본 폴더와 파일 만들기",
    "claude_token": "Claude 토큰 넣기",
    "agy_login": "agy 로그인 (직접 하는 일)",
    "control_files": "제어 파일 확인",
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
            parse_control(bundle.files)
        except ControlError as e:
            errors += e.errors
    return ControlCheck(agy_model_ok=agy_ok, r2_ok=r2_ok, errors=tuple(dict.fromkeys(errors)))


def control_checklist(paths: Paths, check: ControlCheck) -> list[str]:
    """Checklist lines with the exact file paths (§18.1)."""

    def box(ok: bool) -> str:
        return "[x]" if ok else "[ ]"

    lines = [
        f"{box(check.agy_model_ok)} agy 모델 이름: {paths.control_file(ALIASES)}",
        "      [harness.agy.default] 의 model 칸에 agy가 보여 주는 Gemini 모델 이름을 적으세요",
        f"{box(check.r2_ok)} R2 실행 장소: {paths.control_file(HOSTS)}",
        "      [hosts.docker_local] enabled = true 와 r2_image, "
        '또는 원격 VM(kind = "docker_remote")을 켜세요',
    ]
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
    try:
        fd = os.open(state_path(paths), os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError:
        return {}
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            return {}
        data = os.read(fd, 65536)
    finally:
        os.close(fd)
    try:
        obj = json.loads(data.decode("utf-8"))
    except (UnicodeDecodeError, ValueError):
        return {}
    steps = obj.get("steps") if isinstance(obj, dict) and obj.get("v") == 1 else None
    if not isinstance(steps, dict):
        return {}
    return {k: v for k, v in steps.items() if k in STEPS and v in _HANDLED}


def save_state(paths: Paths, steps: Mapping[str, str]) -> None:
    """Write the state file atomically, 0600, never through a symlink."""
    final = paths.state_root / STATE_FILE
    tmp = paths.state_root / f".{STATE_FILE}.{os.getpid()}.tmp"
    try:
        os.unlink(tmp)
    except FileNotFoundError:
        pass
    data = json.dumps({"v": 1, "steps": {k: steps[k] for k in STEPS if k in steps}}, sort_keys=True)
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC, STATE_MODE)
    try:
        os.fchmod(fd, STATE_MODE)
        os.write(fd, (data + "\n").encode("utf-8"))
        os.fsync(fd)
    finally:
        os.close(fd)
    os.replace(tmp, final)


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
) -> bool:
    """Run ``security`` on the person's terminal, then tell the manager (op cred_add).

    The token goes from the terminal to ``security`` to the keychain; orch only sees
    the exit status. Returns True when the keychain took it.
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
    if client is None:
        return True
    args: dict[str, Any] = {"kind": "claude-setup-token"}
    if name:
        args["name"] = name
    try:
        client.call(Op.CRED_ADD, args)
        write("관리 프로그램에 알렸습니다.\n")
    except ManagerUnavailable:
        write("관리 프로그램이 떠 있지 않습니다. 뜨면 키체인에서 읽습니다.\n")
    except HumanError as e:
        write(f"관리 프로그램에 알리지 못했습니다: {clean_line(e.message_ko, 200)}\n")
    return True


# --------------------------------------------------------------------------- the guide


@dataclass
class SetupDeps:
    init: Callable[[Paths], InitReport]
    run_attached: Callable[[Sequence[str]], int]
    install_launchd: Callable[[Paths], Any]  # -> launchd.InstallReport
    start_manager: Callable[[Paths], int]  # -> pid
    client: Callable[[], ClientLike]  # a client whose identity prompt uses the guide's terminal
    clock: Callable[[], float]
    sleep: Callable[[float], None]
    manager_wait_s: float = MANAGER_WAIT_S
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
            self._w(f"주의: {d} 는 다른 사용자도 읽거나 쓸 수 있습니다. chmod 700 으로 고치세요.\n")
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
            if store_claude_token(self._w, self.deps.run_attached, client):
                return "done"
        return "pending"

    def _step_agy_login(self) -> str:
        # P1a-DEFAULT: the person's word only. orch never runs agy (§6.3), so the login is
        # not checked here; a logged-out agy shows up as an auth failure on its first attempt.
        self._w(
            "작업자가 쓰는 이 맥 사용자 계정의 터미널에서 agy를 한 번 실행해 Google 계정으로 로그인하세요.\n"
            "orch는 agy를 실행하지 않습니다. 로그인이 끊기면 관리 프로그램이 알려 줍니다.\n"
        )
        ans = self._ask("y 했음 · n 나중에 · q 나가기 > ", ("y", "n", "q"))
        return "done" if ans == "y" else "skipped"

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

    def _step_resident(self) -> str:
        self._w(
            "로그인할 때 관리 프로그램과 감시 작업이 저절로 뜨도록 "
            "launchd(LaunchAgents)에 등록할 수 있습니다.\n"
        )
        # P1a-DEFAULT: Enter registers (§18.1, §19.4); the watchdog exists only with launchd.
        ans = self._ask("등록할까요? Y 등록 · n 안 함 · q 나가기 > ", ("y", "n", "", "q"))
        if ans in ("y", ""):
            try:
                report = self.deps.install_launchd(self.paths)
            except Exception as e:  # LaunchdError, OSError: report and let the person decide
                msg = getattr(e, "message_ko", None) or type(e).__name__
                self._w(f"등록하지 못했습니다: {clean_line(msg, 200)}\n")
                return "pending"
            for err in getattr(report, "errors", ()):
                self._w(f"  {clean_line(err, 200)}\n")
            if getattr(report, "errors", ()):
                self._w("launchd 등록이 끝나지 않았습니다.\n")
                return "pending"
            self._w("등록했습니다. 관리 프로그램이 곧 뜹니다.\n")
            self.deps.started_manager = True
            return "done"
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
            self._w(f"띄우지 못했습니다: {clean_line(msg, 200)}\n")
            return "pending"
        self.deps.started_manager = True
        self._w(f"띄웠습니다 (pid {pid}). launchd 감시 작업은 없습니다.\n")
        return "skipped"

    def _step_policy(self) -> str:
        for _ in range(_MAX_ROUNDS):
            client = self._wait_for_manager()
            if client is None:
                self._w("관리 프로그램이 떠 있지 않아 반영하지 못했습니다.\n")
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

    def _wait_for_manager(self) -> ClientLike | None:
        deadline = self.deps.clock() + (self.deps.manager_wait_s if self.deps.started_manager else 0.0)
        while True:
            if self._manager_up():
                return self.deps.client()
            if self.deps.clock() >= deadline:
                return None
            self.deps.sleep(0.5)
