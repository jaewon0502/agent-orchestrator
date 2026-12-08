"""The `orch` home screen, P1a minimal (DESIGN §18, §18.1).

Top: the status board (``render_top``), refreshed every :data:`REFRESH_S` seconds
from op ``top``, or from the DB read-only with n/a values when the manager does
not answer. Middle: '지금 할 일', numbered (``todo_items``); pressing a number
shows only that item's actions. Bottom: the input box and the key line, always
visible: s 멈추기, p 일시정지·재개, g 목표, e 이벤트와 시도 로그, o 설정,
? 도움말, q 나가기 (the manager keeps running).

State machine: ``mode`` is "main" (shortcut keys, digits pick a '지금 할 일' item)
or "input" (typing into the input box). Sub-flows (stop, goal, events, ...) are
modal: they draw a page and read keys until they finish. Every input comes from
the injected :class:`~orch.cli.term.Terminal` (``poll``/``read_burst``/``readline``),
every output goes to it, time comes from ``clock`` and the manager is reached only
through the injected :class:`~orch.cli.backend.Backend`, so tests drive it with a
scripted terminal and a fake client.

Rules kept here (§18.1):

- Every action is confirmed with ``confirm_enter``; the summary is built from DB
  and board values (counts, states, ids), never from the typed sentence.
- The input box goes through ``wordtable.interpret``. A secret (typed, pasted or
  submitted) is dropped at once, shown nowhere and kept nowhere (SECRET_HINT_KO).
  A negated sentence or an ambiguous one never executes; the person is asked
  whether it is a new goal or wants the menu.
- A pasted newline is text, not a submit (``term.decode``).
- ``s`` goes straight to a scope choice and the confirmation, from cached board
  values; it never calls a model and never waits on anything slow.
- Ops that may need interpretation H run with the terminal in cooked mode, so the
  manager's code line and the client's code prompt show on the normal screen.
"""

from __future__ import annotations

import os
import sqlite3
import time
from collections.abc import Callable, Collection, Mapping, Sequence
from dataclasses import asdict, replace
from typing import Any

from orch import events as events_mod
from orch import ids
from orch.cards import CardFileError, parse_cards
from orch.cliver import CAPABILITIES
from orch.control.schema import REMOTE_KINDS, VENDORS
from orch.human.client import HumanError, ManagerUnavailable, confirm_enter
from orch.human.protocol import (
    IDENTITY_OPS,
    MAX_MESSAGE_BYTES,
    Op,
    ProtocolError,
    describe_ko,
    validate_args,
)
from orch.human.render import TodoItem, TopView, render_top, todo_items
from orch.human.wordtable import SECRET_HINT_KO, Action, Ambiguous, NewGoal, SecretDetected, interpret
from orch.launchd import labels, manager_log
from orch.model import TERMINAL_CARD_STATES, CardState, NoticeKind
from orch.owner_names import load_label_prefix
from orch.paths import Paths
from orch.session import clean_text
from orch.store import repo
from orch.store.db import Connection

from .backend import EXIT_UNAVAILABLE, Backend
from .fmt import (
    CARD_STATE_KO,
    GOAL_STATE_KO,
    clean_block,
    clean_line,
    event_line,
    goal_line,
    goal_show_lines,
    result_ko,
)
from .inputs import InputError, read_text_file, resolve_repo
from .setup import (
    CliCheck,
    check_control,
    cli_warning_lines,
    control_checklist,
    launchd_declined,
    load_state,
    parse_issue_date,
    save_state,
    set_launchd_declined,
    store_claude_token,
)
from .term import CLEAR, PASTE_ON, Key, Terminal, decode

__all__ = ["KEYS_LINE_KO", "REFRESH_S", "HomeScreen"]

#: §18: the board refreshes every 2 seconds.
REFRESH_S = 2.0
#: DN-28, P1a-DEFAULT: how long the launchd status read (``launchctl print``) is reused.
LAUNCHD_CHECK_S = 60.0
KEYS_LINE_KO = "s 멈추기 · p 일시정지·재개 · g 목표 · e 이벤트·로그 · o 설정 · ? 도움말 · q 나가기"
#: P1a-DEFAULT: the input box holds at most this many characters (the goal prompt cap).
MAX_INPUT = 20_000
_GOAL_FILE_MAX = 256 * 1024
_CARD_FILE_MAX = MAX_MESSAGE_BYTES - 4096
_CANCELLED_KO = "그만뒀습니다."
_LIMITED_KO = "이 터미널에서는 할 수 없습니다. 직접 연 터미널에서 하세요."
#: P1a-DEFAULT: what the person does about a '지금 할 일' item with nothing to choose here.
_TODO_STEPS_KO: dict[str, tuple[str, ...]] = {
    "agy_login": (
        "할 일:",
        # Owner decision 2026-12-07: agy runs in orch's login homes, not the person's HOME,
        # so a plain `agy` login in the person's own terminal would not clear this item.
        "1. 직접 연 터미널에서 orch-p0 agy-login을 실행합니다(orch 전용 agy 로그인 홈, 여럿이면 --home N).",
        "2. agy 안내대로 브라우저에서 Google 계정으로 로그인합니다. 프롬프트는 넣지 말고 Ctrl+C로 닫습니다.",
        "3. 따로 알리지 않아도 됩니다(확인: orch-p0 agy-status). 관리 프로그램이 agy usage로",
        "   다시 확인하고(사용량이 들지 않음) 로그인되어 있으면 이 항목을 지우고",
        "   꺼 둔 agy offering을 다시 켭니다.",
    ),
    "cli_refused": (
        "할 일: 따로 없어도 됩니다. orch는 지금 쓰던 버전의 자기 사본으로 계속 일합니다.",
        "그 CLI가 다시 업데이트되면 관리 프로그램이 무료 검사(버전, --help의 플래그)를 다시 합니다.",
        "쓰는 CLI를 orch가 쓰는 버전으로 되돌려도 이 항목은 사라집니다.",
        "그 버전을 바로 쓰게 하려면: orch-p0 cli accept <CLI> <버전> (유료 점검을 돌림, yes를 쳐야 시작)",
        "지금 상태 보기: orch-p0 cli status",
    ),
    "cli_stopped": (
        "할 일(하나만 하면 됩니다):",
        "1. 그 CLI를 업데이트합니다(claude update, agy는 agy update 또는 설치 안내대로).",
        "   관리 프로그램이 10분 안에 무료 검사(버전, --help의 플래그)를 하고 통과하면 따라갑니다.",
        "2. 지금 버전을 그대로 쓰려면: orch-p0 cli accept <CLI> <버전>",
        "   (그 CLI의 유료 점검을 돌림, yes를 쳐야 시작. 모두 통과하면 10분 안에 다시 켭니다)",
        "따라가거나 받아들이면 이 CLI의 offering이 다시 켜지고 이 항목이 사라집니다.",
        "지금 상태 보기: orch-p0 cli status",
    ),
}
#: P1a-DEFAULT: a refused CLI with no copy of orch's own to fall back on (DESIGN §4.7: a
#: version above the tested range is followed on probation even then; this one failed the
#: free checks, e.g. a required flag is missing). {tested}: the range.
_CLI_UNPINNED_STEPS_KO = (
    "orch에는 이 CLI의 쓸 수 있는 자기 사본이 없어, 이 CLI의 offering이 돌지 못합니다.",
    "할 일(하나만 하면 됩니다):",
    "1. 이 CLI를 업데이트하거나 orch가 시험한 버전({tested})을 설치합니다.",
    "   관리 프로그램이 10분 안에 무료 검사를 하고 통과하면 고정합니다.",
    "2. 지금 버전을 그대로 쓰려면: orch-p0 cli accept <CLI> <버전> (유료 점검, yes를 쳐야 시작)",
    "고정되면 'CLI를 쓸 수 없어' 꺼 둔 이 CLI의 offering을 관리 프로그램이 다시 켭니다.",
    "다른 이유로 꺼진 offering은 o 설정에서 직접 켭니다. 지금 상태 보기: orch-p0 cli status",
)
_HELP_KO = [
    "사람이 치는 명령은 orch 와 orch stop 둘뿐입니다. 나머지는 이 화면에서 합니다.",
    "",
    "s  멈추기: 전체, 또는 카드·offering·회사 하나. 바로 정지 확인으로 갑니다",
    "p  큐 일시정지·재개: 새 시도를 내보내지 않거나 다시 내보냅니다",
    "g  목표: 새 목표, 목록, 상세, 취소",
    "e  이벤트와 시도 로그",
    "o  설정: offering 끄기·켜기, Claude 토큰, 제어 파일 반영",
    "숫자  '지금 할 일'의 그 항목을 고릅니다",
    "글자  입력 칸에 씁니다 (s, p 같은 단축키로 시작하려면 / 를 먼저 누르세요)",
    "      예: L42 보류 풀어 · 전체 멈춰 · 목표: 로그인 화면 고치기",
    "      '하지 마'처럼 부정하는 말이 있으면 실행하지 않고 메뉴로 보냅니다",
    "      비밀값처럼 보이는 글은 아무 데도 남기지 않습니다",
    "q  나가기: 홈 화면만 닫습니다. 관리 프로그램은 계속 돕니다",
    "",
    "모든 동작은 확정 화면에서 Enter를 눌러야 실행됩니다.",
]


class HomeScreen:
    def __init__(
        self,
        term: Terminal,
        backend: Backend,
        *,
        clock: Callable[[], float],
        cwd: Callable[[], str] = os.getcwd,
        run_attached: Callable[[Sequence[str]], int] | None = None,
        start_manager: Callable[[Paths], int] | None = None,
        local_refusal: Callable[[], str | None] | None = None,
        color: bool = True,
        fullscreen: bool = True,
        refresh_s: float = REFRESH_S,
        fingerprints: Collection[str] = (),
        check_cli: Callable[[str], CliCheck] | None = None,
        launchd_check: Callable[[], bool | None] | None = None,
        install_launchd: Callable[..., Any] | None = None,
        uninstall_launchd: Callable[[Paths], Any] | None = None,
    ) -> None:
        self.term = term
        self.backend = backend
        self.clock = clock
        self.cwd = cwd
        self.run_attached = run_attached
        self.start_manager = start_manager
        #: Why this terminal may not run the steps the CLI does on its own (the token,
        #: starting the manager), else None (owner decision 2; commands.local_refusal).
        self.local_refusal = local_refusal
        self.color = color
        self.fullscreen = fullscreen
        self.refresh_s = float(refresh_s)
        # P1a-DEFAULT: no registered-key fingerprints on the CLI side (that would mean
        # reading the keychain); the §6.4 patterns still apply.
        self.fingerprints = frozenset(fingerprints)
        #: DN-27: the free CLI version check (``setup.check_cli_version``); None: not here.
        self.check_cli = check_cli
        #: DN-28: both launchd agents loaded? (None: cannot tell); install and uninstall.
        self.launchd_check = launchd_check
        self.install_launchd = install_launchd
        self.uninstall_launchd = uninstall_launchd
        self._launchd_cache: tuple[float, bool] | None = None
        self.mode = "main"
        self.buffer = ""
        self.pick = ""
        self.message = ""
        self.outcome: str | None = None  # ok | failed | unavailable | cancelled
        self.view: TopView | None = None
        self.live = False
        self.note: str | None = None
        #: What the manager said this terminal may call, and why (owner decision 2;
        #: ``ViewState.allowed_ops``). None: no limit named.
        self.allowed_ops: frozenset[Op] | None = None
        self.limit_ko: str | None = None
        self.next_refresh = 0.0
        self.done = False
        self.want_menu = False
        self.dirty = True
        # P1a-DEFAULT: after a secret is dropped, keys are swallowed until Enter, Esc or a
        # quiet poll interval, so the rest of a slowly typed or split paste is neither
        # shown in the input box nor read as shortcut keys.
        self.swallow = False

    # ------------------------------------------------------------------ loop

    def run(self) -> int:
        while not self.done:
            self.step()
        return 0

    def step(self) -> None:
        if self.clock() >= self.next_refresh:
            self.refresh()
        if self.dirty:
            self.draw_main()
            self.dirty = False
        burst = self.term.poll(max(0.0, self.next_refresh - self.clock()))
        self.on_key(decode(burst))

    def refresh(self) -> None:
        state = self.backend.view()
        self.view, self.live, self.note = state.view, state.live, state.note_ko
        if self.view is not None and self._launchd_missing():
            self.view = replace(self.view, launchd_missing=True)
        self.allowed_ops, self.limit_ko = state.allowed_ops, state.limit_ko
        self.next_refresh = self.clock() + self.refresh_s
        self.dirty = True

    # ------------------------------------------------------------------ drawing

    def _launchd_missing(self) -> bool:
        """DN-28: the agents are not loaded and the person did not say "하지 않음". The
        launchd read is kept LAUNCHD_CHECK_S; a check that cannot tell shows nothing."""
        if self.launchd_check is None or launchd_declined(self.backend.paths):
            return False
        now = self.clock()
        if self._launchd_cache is None or now - self._launchd_cache[0] >= LAUNCHD_CHECK_S:
            try:
                loaded = self.launchd_check()
            except Exception:  # a failed read must not break the board
                loaded = None
            self._launchd_cache = (now, loaded is False)
        return self._launchd_cache[1]

    def _write_page(self, lines: Sequence[str]) -> None:
        text = "\n".join(lines) + "\n"
        self.term.write((CLEAR if self.fullscreen else "") + text)

    def _display(self, text: str) -> str:
        """The input box as shown: newlines as ↵, cleaned (secrets masked)."""
        return clean_text(text.replace("\r", "").replace("\n", "↵"))

    def draw_main(self) -> None:
        cols, rows = self.term.size()
        head: list[str] = []
        if self.note:
            tail = " · m 관리 프로그램 띄우기" if not self.live and self.start_manager else ""
            head.append(f"! {clean_line(self.note, cols)}{tail}")
        board = (
            render_top(self.view, width=cols, color=self.color).rstrip("\n").split("\n") if self.view else []
        )
        foot = ["─" * min(cols, 80)]
        if self.mode == "input":
            foot.append(f"입력> {self._display(self.buffer)}▏")
            foot.append("Enter 보내기 · Esc 지우기 (붙여 넣은 줄바꿈은 보내기가 아닙니다)")
        else:
            foot.append("입력: 글자를 치면 입력 칸에 씁니다 · 번호를 누르면 '지금 할 일' 항목")
        if self.pick:
            foot.append(f"번호 {self.pick}: 이어서 누르거나 Enter")
        if self.message:
            foot.append(clean_line(self.message, max(20, cols * 2)))
        foot.append(KEYS_LINE_KO)
        room = rows - len(head) - len(foot)
        if len(board) > room:
            board = [*board[: max(1, room - 1)], "… (화면이 좁아 일부를 줄였습니다)"]
        self._write_page(head + board + foot)

    def _page(self, title: str, lines: Sequence[str], hint: str) -> None:
        cols, rows = self.term.size()
        body = list(lines)
        if self.fullscreen and len(body) > rows - 4:
            body = [*body[: max(1, rows - 5)], "… (화면이 좁아 일부를 줄였습니다)"]
        self._write_page([f"== {title} ==", *body, "", hint])

    # ------------------------------------------------------------------ results

    def _ok(self, msg: str) -> None:
        self.message, self.outcome, self.dirty = msg, "ok", True

    def _fail(self, msg: str, *, unavailable: bool = False) -> None:
        self.message, self.dirty = msg, True
        self.outcome = "unavailable" if unavailable else "failed"

    def _cancelled(self) -> None:
        self.message, self.outcome, self.dirty = _CANCELLED_KO, "cancelled", True

    def _fail_detail(self, title: str, text: str) -> None:
        lines = clean_block(text, max_lines=40)
        if len(lines) > 1:
            self.show_page(title, lines)
        self._fail(lines[0] if lines else title)

    def _refused(self, *ops: Op) -> bool:
        """True, with the manager's reason as the message, when the last board said this
        terminal may call none of ``ops`` (a stop_only terminal: owner decision 2). Then
        nothing is asked or confirmed for an op the socket would refuse."""
        if self.allowed_ops is None or any(op in self.allowed_ops for op in ops):
            return False
        self._fail(self.limit_ko or _LIMITED_KO)
        return True

    def _locally_refused(self) -> bool:
        """True, with the reason as the message, when this terminal may not run a step the
        CLI does without the manager (owner decision 2): no manager may be there to refuse."""
        why = self.local_refusal() if self.local_refusal is not None else None
        if why is None:
            return False
        self._fail(why)
        return True

    # ------------------------------------------------------------------ modal input

    def _key(self) -> Key:
        while True:
            key = decode(self.term.poll(None))
            if key.kind != "tick":
                return key

    def show_page(self, title: str, lines: Sequence[str]) -> None:
        self._page(title, lines, "아무 키나 누르면 돌아갑니다")
        self._key()
        self.dirty = True

    def choose(self, title: str, lines: Sequence[str], options: Mapping[str, str]) -> str | None:
        """A key of ``options`` or None (Esc)."""
        body = list(lines)
        if body:
            body.append("")
        body += [f"  {k}  {v}" for k, v in options.items()]
        self._page(title, body, "고를 키를 누르세요 · Esc 뒤로")
        self.dirty = True
        while True:
            key = self._key()
            if key.kind in ("esc", "eof"):
                return None
            if key.kind == "char" and key.text in options:
                return key.text

    def pick_from(self, title: str, rows: Sequence[tuple[str, Any]]) -> Any | None:
        """Numbered list; one digit picks at once up to 9 rows, else digits then Enter."""
        if not rows:
            self._fail("고를 것이 없습니다.")
            return None
        lines = [f"  {i}. {label}" for i, (label, _) in enumerate(rows, start=1)]
        many = len(rows) > 9
        self._page(
            title,
            lines,
            "번호를 누르세요" + (" (두 자리 이상이면 이어서 누르고 Enter)" if many else "") + " · Esc 뒤로",
        )
        self.dirty = True
        digits = ""
        while True:
            key = self._key()
            if key.kind in ("esc", "eof"):
                return None
            if key.kind == "char" and key.text.isdigit():
                digits += key.text
                n = int(digits)
                if not many or n * 10 > len(rows):
                    if 1 <= n <= len(rows):
                        return rows[n - 1][1]
                    digits = ""
            elif key.kind == "enter" and digits:
                n = int(digits)
                if 1 <= n <= len(rows):
                    return rows[n - 1][1]
                digits = ""

    def ask_line(self, prompt: str, default: str | None = None) -> str | None:
        """One line typed by the person (pasted newlines are kept as text), or None (Esc)."""
        buf = ""
        while True:
            hint = "Enter 확인 · Esc 그만"
            if default and not buf:
                hint = f"Enter: {clean_line(default, 100)} · Esc 그만"
            self._page(prompt, [f"> {self._display(buf)}▏"], hint)
            self.dirty = True
            key = self._key()
            if key.kind in ("esc", "eof"):
                return None
            if key.kind == "enter":
                value = buf if buf.strip() else (default or "")
                if value.strip():
                    return value
            elif key.kind in ("char", "paste"):
                cand = buf + key.text
                if self._is_secret(cand):
                    self._fail(SECRET_HINT_KO)
                    return None
                buf = cand[:MAX_INPUT]
            elif key.kind == "backspace":
                buf = buf[:-1]
            elif key.kind == "kill":
                buf = ""

    def confirm(self, summary: str) -> bool:
        ok = confirm_enter(self.term, summary)
        self.term.write(PASTE_ON)  # confirm_enter turns bracketed paste off on its way out
        self.dirty = True
        return ok

    def _is_secret(self, text: str) -> bool:
        return isinstance(interpret(text, fingerprints=self.fingerprints), SecretDetected)

    # ------------------------------------------------------------------ calls

    def call(self, op: Op | str, args: Mapping[str, Any] | None = None) -> dict[str, Any] | None:
        op = Op(op)
        try:
            if op in IDENTITY_OPS:
                with self.term.cooked():
                    return self.backend.call(op, args)
            return self.backend.call(op, args)
        except ManagerUnavailable as e:
            self._fail(e.message_ko, unavailable=True)
        except HumanError as e:
            self._fail_detail("관리 프로그램 답", e.message_ko)
        return None

    def act(self, op: Op, args: Mapping[str, Any], *, summary: str | None = None) -> dict[str, Any] | None:
        """Confirm with Enter, then call. ``summary`` defaults to :meth:`summary_for`."""
        if self._refused(op):
            return None
        try:
            args = validate_args(op, args)
        except ProtocolError as e:
            self._fail(e.message_ko)
            return None
        if not self.confirm(summary or self.summary_for(op, args)):
            self._cancelled()
            return None
        res = self.call(op, args)
        if res is not None:
            self._ok(result_ko(op, args, res))
            self.next_refresh = 0.0
        return res

    def do_stop(self, scope: str, target: str | None) -> None:
        if self._refused(Op.STOP):
            return
        args: dict[str, Any] = {"scope": scope}
        if target is not None:
            args["target"] = target
        try:
            args = validate_args(Op.STOP, args)
        except ProtocolError as e:
            self._fail(e.message_ko)
            return
        if not self.confirm(self.summary_for(Op.STOP, args)):
            self._cancelled()
            return
        out = self.backend.request_stop(args["scope"], args.get("target"))
        if out.ok:
            self._ok(out.message_ko)
        else:
            self._fail(out.message_ko, unavailable=out.code == EXIT_UNAVAILABLE)
        self.next_refresh = 0.0

    # ------------------------------------------------------------------ keys

    def on_key(self, key: Key) -> None:
        if self.swallow:
            if key.kind in ("tick", "enter", "esc", "eof"):
                self.swallow = False
                self.dirty = True
            return
        if key.kind == "tick":
            return
        self.dirty = True
        if self.mode == "input":
            self._on_input_key(key)
            return
        kind = key.kind
        if kind == "paste":
            self._start_input()
            self._insert(key.text)
        elif kind == "char":
            ch = key.text
            if ch.isdigit() and (self.pick or ch != "0"):
                self._pick_digit(ch)
                return
            self.pick = ""
            handler = {
                "s": self.stop_flow,
                "p": self.pause_flow,
                "g": self.goal_flow,
                "e": self.events_flow,
                "o": self.settings_flow,
                "?": self.help_flow,
                "q": self.quit,
            }.get(ch)
            if ch == "m" and not self.live and self.start_manager is not None:
                handler = self.start_manager_flow
            if handler is not None:
                handler()
            elif ch == "/":
                self._start_input()
            elif not ch.isspace():
                self._start_input()
                self._insert(ch)
        elif kind == "enter":
            if self.pick:
                self._choose_pick()
        elif kind in ("esc", "backspace", "kill"):
            self.pick = ""
            self.message = ""
        elif kind == "eof":
            self.quit()

    def _on_input_key(self, key: Key) -> None:
        kind = key.kind
        if kind in ("char", "paste"):
            self._insert(key.text)
        elif kind == "backspace":
            self.buffer = self.buffer[:-1]
        elif kind == "kill":
            self.buffer = ""
        elif kind == "esc":
            self.buffer, self.mode = "", "main"
        elif kind == "eof":
            if not self.buffer:
                self.mode = "main"
        elif kind == "enter":
            text, self.buffer, self.mode = self.buffer, "", "main"
            if text.strip():
                self.submit(text)

    def _start_input(self) -> None:
        self.mode = "input"
        self.message = ""

    def _insert(self, text: str) -> None:
        cand = self.buffer + text
        if self._is_secret(cand):
            # §18.1: never passed on, kept or logged; the screen never shows it either.
            self.buffer, self.mode, self.swallow = "", "main", True
            self._fail(SECRET_HINT_KO)
            return
        self.buffer = cand[:MAX_INPUT]

    def _pick_digit(self, ch: str) -> None:
        items = todo_items(self.view) if self.view else []
        self.pick += ch
        n = int(self.pick)
        if not 1 <= n <= len(items):
            self._fail(f"{n}번 항목이 없습니다.")
            self.pick = ""
            return
        if n * 10 > len(items):
            self._choose_pick()

    def _choose_pick(self) -> None:
        items = todo_items(self.view) if self.view else []
        n = int(self.pick) if self.pick else 0
        self.pick = ""
        if 1 <= n <= len(items):
            self.todo_flow(items[n - 1])
        else:
            self._fail(f"{n}번 항목이 없습니다.")

    def quit(self) -> None:
        self.done = True

    # ------------------------------------------------------------------ input box

    def submit(self, text: str) -> None:
        """One sentence from the input box or `orch "<하려는 말>"` (§18.1)."""
        res = interpret(text, known_ids=self.backend.known_ids(self.view), fingerprints=self.fingerprints)
        if isinstance(res, SecretDetected):
            self._fail(SECRET_HINT_KO)
            return
        if isinstance(res, Action):
            self.run_action(res)
            return
        if isinstance(res, NewGoal):
            self.new_goal_flow(res.text)
            return
        reason = res.reason_ko or "낱말표에 맞는 동작이 없습니다."
        candidates = list(res.candidates[:9]) if isinstance(res, Ambiguous) else []
        options = {str(i): describe_ko(c.op, c.args()) for i, c in enumerate(candidates, start=1)}
        options["n"] = "새 목표로 넣기"
        options["m"] = "메뉴 보기"
        k = self.choose(
            "입력 칸", [clean_line(reason, 200), "새 목표로 넣을까요, 메뉴에서 고를까요?"], options
        )
        if k is None:
            self._cancelled()
        elif k == "n":
            self.new_goal_flow(text)
        elif k == "m":
            self.want_menu = True
            if not self.fullscreen:
                return
            self.help_flow()
        else:
            self.run_action(candidates[int(k) - 1])

    def run_action(self, action: Action) -> None:
        if action.op is Op.POLICY_APPLY:
            self.policy_flow()
        elif action.op is Op.STOP:
            self.do_stop(action.scope or "all", action.target_id)
        else:
            self.act(action.op, action.args())

    def one_shot(self, text: str) -> int | None:
        """`orch "<하려는 말>"`: handle like the input box. None: the person asked for the menu."""
        self.refresh()
        if self._is_secret(text):
            self._fail(SECRET_HINT_KO)
        else:
            self.submit(text)
        if self.want_menu:
            return None
        if self.message:
            self.term.write(clean_line(self.message, 400) + "\n")
        return {"ok": 0, "unavailable": EXIT_UNAVAILABLE}.get(self.outcome or "", 1)

    # ------------------------------------------------------------------ summaries

    def summary_for(self, op: Op, args: Mapping[str, Any]) -> str:
        """Confirmation text: the action plus DB and board values (§18.1)."""
        lines = [describe_ko(op, args)]
        with self.backend.ro() as conn:
            try:
                lines += self._details(op, args, conn)
            except sqlite3.Error:
                lines.append("DB를 읽지 못해 자세한 값은 n/a입니다.")
        return "\n".join(lines)

    def _attempts(self) -> list[Any] | None:
        return list(self.view.attempts) if self.view is not None else None

    def _details(self, op: Op, args: Mapping[str, Any], conn: Connection | None) -> list[str]:
        atts = self._attempts()
        n_txt = str(len(atts)) if atts is not None else "n/a"
        if op is Op.STOP:
            return self._stop_details(args, atts, conn)
        if op is Op.RESUME:
            return self._resume_details(args)
        if op is Op.PAUSE:
            return [f"새 시도를 내보내지 않습니다. 실행 중 시도 {n_txt}개는 계속 돕니다."]
        if op is Op.UNHOLD:
            return self._unhold_details(str(args["target"]), conn)
        if op is Op.GOAL_CANCEL:
            return self._goal_cancel_details(str(args["goal_id"]), atts, conn)
        if op in (Op.OFFERING_ENABLE, Op.OFFERING_DISABLE):
            oid = str(args["offering_id"])
            row = repo.get_offering(conn, oid) if conn is not None else None
            out = []
            if conn is not None and row is None:
                out.append("DB에 없는 offering입니다.")
            elif row is not None:
                state = "꺼짐" if row.disabled else "켜짐"
                reason = (
                    f" ({clean_line(row.disabled_reason, 80)})"
                    if row.disabled and row.disabled_reason
                    else ""
                )
                out.append(f"지금 {state}{reason}.")
            if op is Op.OFFERING_DISABLE and atts is not None:
                n = sum(1 for a in atts if a.offering_id == oid)
                out.append(f"이 offering으로 도는 시도 {n}개는 마저 돌고, 새 시도에는 쓰지 않습니다.")
            if op is Op.OFFERING_ENABLE:
                out.append("유출 뒤 꺼진 것이면 본인 확인을 합니다.")
            return out
        return []

    def _stop_details(
        self, args: Mapping[str, Any], atts: list[Any] | None, conn: Connection | None
    ) -> list[str]:
        scope, target = args["scope"], args.get("target")
        if scope == "all":
            if atts is None:
                return ["실행 중 시도 n/a개를 모두 끝냅니다. 수집기 스냅샷은 남기고 실패로 세지 않습니다."]
            kinds = {p.host_id: p.kind for p in (self.view.places if self.view else ())}
            if conn is not None:
                kinds.update({h.id: h.kind for h in repo.list_hosts(conn)})
            remote = sum(1 for a in atts if kinds.get(a.host_id) in REMOTE_KINDS)
            return [
                f"실행 중 시도 {len(atts)}개(원격 작업 {remote}개)를 끝냅니다. "
                "수집기 스냅샷은 남기고 실패로 세지 않습니다."
            ]
        if scope == "card":
            out = self._card_lines(str(target), conn)
            if atts is not None:
                running = [a.attempt_id for a in atts if a.card_id == target]
                out.append(f"이 카드의 실행 중 시도: {', '.join(running) if running else '없음'}")
            return out
        if scope == "offering":
            n = "n/a" if atts is None else str(sum(1 for a in atts if a.offering_id == target))
            return [f"이 offering으로 도는 시도 {n}개를 끝내고 새 시도에 쓰지 않습니다."]
        vendor_of: dict[str, str] = {}
        if conn is not None:
            vendor_of = {
                o.offering.id: o.offering.model_vendor
                for o in repo.list_offerings(conn, include_removed=True)
            }
        if atts is None or (atts and not vendor_of):
            return [f"회사 {target}의 모델로 도는 시도 n/a개를 끝내고 새 시도에 쓰지 않습니다."]
        n_v = sum(1 for a in atts if vendor_of.get(a.offering_id) == target)
        return [f"회사 {target}의 모델로 도는 시도 {n_v}개를 끝내고 새 시도에 쓰지 않습니다."]

    def _resume_details(self, args: Mapping[str, Any]) -> list[str]:
        if args["scope"] != "all":
            return ["스냅샷과 인계로 이어서 진행합니다. 정지를 풀 때는 본인 확인을 합니다."]
        if self.view is None:
            return ["풀리는 것: n/a. 전체 정지를 풀 때는 본인 확인을 합니다."]
        parts = []
        full = any(s.scope == "all" for s in self.view.stops)
        partial = sum(1 for s in self.view.stops if s.scope != "all")
        if full:
            parts.append("전체 정지")
        if self.view.paused:
            parts.append("큐 일시정지")
        out = [f"풀리는 것: {', '.join(parts)}."] if parts else ["지금은 전체 정지나 큐 일시정지가 없습니다."]
        if partial:
            # The manager lifts a card, offering or vendor stop only with its own target.
            out.append(f"카드·offering·회사 정지 {partial}개는 그대로 둡니다. 각 항목에서 따로 푸세요.")
        if full:
            out.append("전체 정지를 풀므로 본인 확인을 합니다.")
        return out

    def _card_lines(self, cid: str, conn: Connection | None) -> list[str]:
        if conn is None:
            return ["DB를 읽지 못해 카드 값은 n/a입니다."]
        card = repo.get_card(conn, cid)
        if card is None:
            return ["DB에 없는 카드입니다."]
        state = CARD_STATE_KO.get(card.state.value, card.state.value)
        line = f"카드 {card.id}: 지금 {state}, 목표 {card.goal_id}, 계보 {card.lineage_id}"
        out = [line, f"제목: {clean_line(card.spec.title, 60)}"]
        if card.hold_reason:
            out.append(f"보류 이유: {clean_line(card.hold_reason, 80)}")
        return out

    def _unhold_details(self, target: str, conn: Connection | None) -> list[str]:
        if conn is None:
            return ["DB를 읽지 못해 시도·판정 요약은 n/a입니다. 해제하면 실패 횟수를 다시 셉니다."]
        out: list[str] = []
        if ids.is_id(target, ids.Kind.LINEAGE):
            lin = repo.get_lineage(conn, target)
            if lin is None:
                return ["DB에 없는 계보입니다."]
            reason = f", 보류 이유: {clean_line(lin.hold_reason, 80)}" if lin.hold_reason else ""
            out.append(f"계보 {lin.id}: 연속 실패 {lin.strikes}번{reason}")
            cards = repo.list_cards(conn, lineage_id=target)
        else:
            card = repo.get_card(conn, target)
            if card is None:
                return ["DB에 없는 카드입니다."]
            reason = f", 보류 이유: {clean_line(card.hold_reason, 80)}" if card.hold_reason else ""
            out.append(f"카드 {card.id}: {CARD_STATE_KO.get(card.state.value, card.state.value)}{reason}")
            cards = [card]
        for c in cards[-5:]:
            atts = repo.list_attempts_for_card(conn, c.id)[-3:]
            att_txt = ", ".join(f"{a.id} {getattr(a.outcome, 'value', a.outcome) or '진행 중'}" for a in atts)
            vr = repo.latest_verdict_for_card(conn, c.id)
            v_txt = f"판정 {vr.id} {vr.verdict.verdict.value}" if vr else "판정 없음"
            state = CARD_STATE_KO.get(c.state.value, c.state.value)
            out.append(f"  {c.id} {state} · 최근 시도 {att_txt or '없음'} · {v_txt}")
        out.append("해제하면 실패 횟수를 다시 셉니다 (본인 확인).")
        return out

    def _goal_cancel_details(self, gid: str, atts: list[Any] | None, conn: Connection | None) -> list[str]:
        if conn is None:
            return ["DB를 읽지 못해 목표 값은 n/a입니다."]
        goal = repo.get_goal(conn, gid)
        if goal is None:
            return ["DB에 없는 목표입니다."]
        cards = repo.list_cards(conn, goal_id=gid)
        open_cards = [c for c in cards if c.state not in TERMINAL_CARD_STATES]
        card_ids = {c.id for c in cards}
        n_run = "n/a" if atts is None else str(sum(1 for a in atts if a.card_id in card_ids))
        state = GOAL_STATE_KO.get(goal.state.value, goal.state.value)
        return [
            f"목표 {gid}: 지금 {state}. 남은 카드 {len(open_cards)}장을 취소하고 "
            f"실행 중 시도 {n_run}개를 끝냅니다."
        ]

    # ------------------------------------------------------------------ choices from the DB

    def _card_rows(self) -> list[tuple[str, str]]:
        order = {CardState.RUNNING: 0, CardState.CHECKING: 1, CardState.RED_CHECK: 1, CardState.JUDGING: 1}
        with self.backend.ro() as conn:
            if conn is None:
                seen = dict.fromkeys(a.card_id for a in (self.view.attempts if self.view else ()))
                return [(f"{cid} 실행 중", cid) for cid in seen]
            try:
                cards = [
                    c
                    for c in repo.list_cards(conn)
                    if c.state not in TERMINAL_CARD_STATES and c.state is not CardState.STOPPED
                ]
            except sqlite3.Error:
                return []
        cards.sort(key=lambda c: order.get(c.state, 2))
        return [
            (
                f"{c.id} {CARD_STATE_KO.get(c.state.value, c.state.value)} · {clean_line(c.spec.title, 50)}",
                c.id,
            )
            for c in cards
        ]

    def _offering_rows(self) -> list[tuple[str, str]]:
        with self.backend.ro() as conn:
            if conn is not None:
                try:
                    return [
                        (f"{o.offering.id}{' (꺼짐)' if o.disabled else ''}", o.offering.id)
                        for o in repo.list_offerings(conn)
                    ]
                except sqlite3.Error:
                    pass
        seen = dict.fromkeys(a.offering_id for a in (self.view.attempts if self.view else ()))
        return [(oid, oid) for oid in seen]

    def _goals(self) -> list[Mapping[str, Any]]:
        try:
            res = self.backend.call(Op.GOAL_LIST)
            goals = res.get("goals")
            if isinstance(goals, list):
                return [g for g in goals if isinstance(g, Mapping) and isinstance(g.get("id"), str)]
        except ManagerUnavailable:
            pass
        except HumanError as e:
            self._fail(clean_line(e.message_ko, 200))
            return []
        with self.backend.ro() as conn:
            if conn is None:
                return []
            try:
                return [
                    {
                        "id": g.id,
                        "repo_id": g.repo_id,
                        "state": g.state.value,
                        "milestone": g.milestone,
                        "prompt": g.prompt,
                    }
                    for g in repo.list_goals(conn)
                ]
            except sqlite3.Error:
                return []

    # ------------------------------------------------------------------ flows

    def stop_flow(self) -> None:
        if self._refused(Op.STOP):
            return
        n = str(len(self.view.attempts)) if self.view is not None else "n/a"
        k = self.choose(
            "멈추기",
            ["모델을 부르지 않고 바로 정지 확인으로 갑니다."],
            {
                "1": f"전체 정지 (실행 중 시도 {n}개)",
                "2": "카드 하나",
                "3": "offering 하나",
                "4": "회사 하나",
            },
        )
        if k is None:
            self._cancelled()
        elif k == "1":
            self.do_stop("all", None)
        elif k == "2":
            cid = self.pick_from("멈출 카드", self._card_rows())
            if cid is not None:
                self.do_stop("card", cid)
        elif k == "3":
            oid = self.pick_from("멈출 offering", self._offering_rows())
            if oid is not None:
                self.do_stop("offering", oid)
        else:
            vendor = self.pick_from("멈출 회사", [(v, v) for v in VENDORS])
            if vendor is not None:
                self.do_stop("vendor", vendor)

    def pause_flow(self) -> None:
        if self._refused(Op.PAUSE, Op.RESUME):
            return
        if self.view is None:
            k = self.choose("일시정지·재개", ["지금 상태를 모릅니다."], {"1": "큐 일시정지", "2": "재개"})
            if k is None:
                self._cancelled()
            elif k == "1":
                self.act(Op.PAUSE, {})
            else:
                self.act(Op.RESUME, {"scope": "all"})
        elif self.view.paused:
            self.act(Op.RESUME, {"scope": "all"})
        else:
            self.act(Op.PAUSE, {})

    def todo_flow(self, item: TodoItem) -> None:
        op = Op(item.op) if item.op else None
        if op is not None and self._refused(Op.POLICY_DIFF if op is Op.POLICY_APPLY else op):
            return  # the manager's reason right away: no details page, no Enter
        if op in (Op.RESUME, Op.UNHOLD, Op.OFFERING_ENABLE):
            assert op is not None
            details = self.summary_for(op, item.args).split("\n")[1:]
            label = {Op.RESUME: "재개", Op.UNHOLD: "보류 해제", Op.OFFERING_ENABLE: "다시 켜기"}[op]
            options = {"1": label}
            if op is Op.UNHOLD:
                options["2"] = "메모를 남기고 보류 해제"
            k = self.choose(clean_line(item.label_ko, 200), details, options)
            if k is None:
                self._cancelled()
                return
            args = dict(item.args)
            if k == "2":
                note = self.ask_line("남길 메모 (한 줄)")
                if note is None:
                    self._cancelled()
                    return
                args["note"] = " ".join(note.split())
            self.act(op, args)
        elif op is Op.GOAL_CANCEL:
            # DN-02: a card-problem hold's other way out (confirm with Enter, as in goal_flow).
            self.act(op, dict(item.args))
        elif op is Op.CARD_ADD:
            self.card_file_flow(str(item.args["goal_id"]))
        elif op is Op.POLICY_APPLY:
            self.policy_flow()
        elif op is Op.CRED_ADD:
            # The token step, e.g. a manager notice about the setup-token (DB schema 3).
            self.cred_flow(item)
        elif item.kind == "launchd":
            self.launchd_flow()
        elif item.kind.startswith("setup_"):
            self.setup_item_flow(item)
        else:
            self.todo_info_flow(item)

    def todo_info_flow(self, item: TodoItem) -> None:
        """An item with nothing to choose here (the agy login, a CLI version not followed):
        its full text, the full reason the board shortened, and what the person does."""
        lines = [*clean_block(item.label_ko, width=1000)]
        view = self.view
        reason: str | None = None
        if item.kind == "agy_login" and view is not None:
            reason = view.agy_login_reason
        steps: Sequence[str] | None = _TODO_STEPS_KO.get(item.kind)
        if item.kind == "cli_refused" and view is not None:
            rec = next((r for r in view.cli_refused if r.harness == item.target_id), None)
            reason = rec.reason if rec is not None else None
            if rec is not None and rec.current is None:
                cap = CAPABILITIES.get(rec.harness)
                tested = cap.tested_versions if cap is not None else "?"
                steps = [line.format(tested=tested) for line in _CLI_UNPINNED_STEPS_KO]
        if reason and clean_line(reason, 1000) not in lines[0]:
            lines.append(f"자세한 이유: {clean_line(reason, 1000)}")
        if steps:
            lines += ["", *steps]
        if item.kind == "cli_refused" and self.check_cli is not None and item.target_id:
            # DN-27: the free --version/--help check right now (no model turn).
            if self.choose(f"지금 할 일 {item.number}", lines, {"1": "지금 다시 확인"}) == "1":
                self.cli_recheck_flow(item.target_id)
            return
        self.show_page(f"지금 할 일 {item.number}", lines)
        self.message = ""

    def cli_recheck_flow(self, harness: str) -> None:
        assert self.check_cli is not None
        res = self.check_cli(harness)
        if res.state == "ok":
            self._ok(f"{clean_line(res.message_ko, 200)}. 관리 프로그램이 다음 점검에서 이 항목을 지웁니다.")
        else:
            self.show_page("CLI 버전", [s.strip() for s in cli_warning_lines(res)])
            self.message = ""

    def launchd_flow(self) -> None:
        """DN-28: register the launchd agents now, or "하지 않음" (not asked again)."""
        if self._locally_refused():
            return
        paths = self.backend.paths
        lines = [
            "관리 프로그램을 로그인할 때 띄우고 죽으면 다시 띄우는 launchd 작업과 감시 작업이 없습니다.",
            "없으면 관리 프로그램이 멈춰도 저절로 다시 뜨지 않습니다.",
        ]
        # Owner decision 4: only the prefix the setup guide showed and stored, never a default.
        prefix = load_label_prefix(paths)
        options = {"2": "하지 않음 (다시 묻지 않음)"}
        if self.install_launchd is not None and prefix is not None:
            lines += ["", "등록할 작업:", *(f"  {label}" for label in labels(prefix))]
            options = {"1": "지금 등록", **options}
        elif prefix is None:
            lines += ["", "launchd 라벨 이름이 아직 없습니다. 설정 안내의 상주 단계에서 정합니다."]
        k = self.choose("상주 작업", lines, options)
        if k is None:
            self._cancelled()
        elif k == "2":
            set_launchd_declined(paths, True)
            self._launchd_cache = None
            self._ok("상주 작업을 등록하지 않습니다. o 설정에서 언제든 바꿀 수 있습니다.")
            self.next_refresh = 0.0
        elif k == "1":
            assert self.install_launchd is not None
            try:
                report = self.install_launchd(paths, label_prefix=prefix)
            except Exception as e:  # LaunchdError, OSError
                why = getattr(e, "message_ko", None) or type(e).__name__
                self._fail(f"등록하지 못했습니다: {clean_line(why, 200)}")
                return
            errors = tuple(getattr(report, "errors", ()))
            if errors:
                self._fail(f"등록하지 못했습니다: {clean_line(errors[0], 200)}")
                return
            state = load_state(paths)
            state["resident"] = "done"
            save_state(paths, state)
            set_launchd_declined(paths, False)
            self._launchd_cache = None
            self._ok("상주 작업을 등록했습니다.")
            self.next_refresh = 0.0

    def setup_item_flow(self, item: TodoItem) -> None:
        paths = self.backend.paths
        while True:
            check = check_control(paths)
            lines = [clean_line(item.label_ko, 200), "", *control_checklist(paths, check)]
            k = self.choose("설정 확인", lines, {"1": "다시 확인", "2": "제어 파일 반영"})
            if k is None:
                return
            if k == "2":
                self.policy_flow()
                return

    def policy_flow(self) -> None:
        if self._refused(Op.POLICY_DIFF):
            return
        res = self.call(Op.POLICY_DIFF)
        if res is None:
            return
        plan_hash = res.get("plan_hash")
        if res.get("changed") is False:
            self._ok("반영할 변경이 없습니다.")
            return
        if not isinstance(plan_hash, str):
            self._fail("관리 프로그램 응답에 계획 해시가 없습니다.")
            return
        diff = str(res.get("diff") or "")
        files = sum(1 for line in diff.split("\n") if line.startswith("+++ "))
        _, rows = self.term.size()
        k = self.choose(
            "제어 파일 바뀐 내용", clean_block(diff, max_lines=max(5, rows - 8)), {"1": "반영 (본인 확인)"}
        )
        if k is None:
            self._cancelled()
            return
        self.act(
            Op.POLICY_APPLY,
            {"plan_hash": plan_hash},
            summary=f"제어 파일 반영\n계획 {plan_hash[:12]}, 바뀐 파일 {files}개. 본인 확인을 합니다.",
        )

    def card_file_flow(self, goal_id: str) -> None:
        if self._refused(Op.CARD_ADD):
            return
        path = self.ask_line(f"목표 {goal_id}의 카드 파일(JSON) 경로")
        if path is None:
            self._cancelled()
            return
        try:
            text = read_text_file(path, self.cwd(), max_bytes=_CARD_FILE_MAX)
        except InputError as e:
            self._fail(e.message_ko)
            return
        if self._is_secret(text):
            self._fail(SECRET_HINT_KO)
            return
        try:
            n = len(parse_cards(text))
        except CardFileError as e:
            self._fail_detail(
                "카드 파일에 문제가 있습니다",
                "카드 파일에 문제가 있습니다\n"
                + "\n".join(f"{x.slug or '-'}: {x.message_ko}" for x in e.errors),
            )
            return
        summary = (
            f"목표 {goal_id}에 카드 {n}장 넣기\n파일: {clean_line(path.strip(), 120)} "
            f"({len(text.encode('utf-8'))} bytes). 접수 때 결정적 심사를 합니다."
        )
        self.act(Op.CARD_ADD, {"goal_id": goal_id, "cards_json": text}, summary=summary)

    def new_goal_flow(self, text: str | None = None) -> None:
        if self._refused(Op.GOAL_ADD):
            return
        repo_in = self.ask_line("목표를 넣을 저장소 폴더 (또는 R1 같은 저장소 id)", default=self.cwd())
        if repo_in is None:
            self._cancelled()
            return
        try:
            repo_ref = resolve_repo(repo_in, self.cwd())
        except InputError as e:
            self._fail(e.message_ko)
            return
        if text is None:
            text = self.ask_line("목표 설명 (파일에서 읽으려면 @경로)")
            if text is None:
                self._cancelled()
                return
            if text.strip().startswith("@"):
                try:
                    text = read_text_file(text.strip()[1:], self.cwd(), max_bytes=_GOAL_FILE_MAX)
                except InputError as e:
                    self._fail(e.message_ko)
                    return
        if self._is_secret(text):
            self._fail(SECRET_HINT_KO)
            return
        first = text.strip().split("\n", 1)[0]
        summary = (
            f"새 목표 넣기\n저장소: {clean_line(repo_ref, 160)}\n"
            f"설명 {len(text)}자: {clean_line(first, 60)}\n카드 파일을 넣으면 시작합니다."
        )
        self.act(Op.GOAL_ADD, {"repo": repo_ref, "prompt": text}, summary=summary)

    def goal_flow(self) -> None:
        k = self.choose("목표", [], {"1": "새 목표", "2": "목록", "3": "상세", "4": "취소"})
        if k is None:
            self._cancelled()
        elif k == "1":
            self.new_goal_flow()
        elif k == "2":
            goals = self._goals()
            self.show_page("목표 목록", [goal_line(g) for g in goals] or ["목표가 없습니다."])
        else:
            if self._refused(Op.GOAL_SHOW if k == "3" else Op.GOAL_CANCEL):
                return
            goals = self._goals()
            gid = self.pick_from("목표 고르기", [(goal_line(g), g["id"]) for g in goals])
            if gid is None:
                return
            if k == "3":
                res = self.call(Op.GOAL_SHOW, {"goal_id": gid})
                if res is not None:
                    self.show_page(f"목표 {gid}", goal_show_lines(res))
            else:
                self.act(Op.GOAL_CANCEL, {"goal_id": gid})

    def _events(self, limit: int) -> list[Mapping[str, Any]]:
        try:
            res = self.backend.call(Op.EVENTS, {"limit": limit})
            evs = res.get("events")
            if isinstance(evs, list):
                return [e for e in evs if isinstance(e, Mapping)]
        except ManagerUnavailable:
            pass
        except HumanError as e:
            self._fail(clean_line(e.message_ko, 200))
            return []
        with self.backend.ro() as conn:
            if conn is None:
                return []
            try:
                return [asdict(r) for r in events_mod.list_events(conn, limit=limit)]
            except sqlite3.Error:
                return []

    def events_flow(self) -> None:
        if self._refused(Op.EVENTS):
            return
        _, rows = self.term.size()
        evs = self._events(max(5, rows - 8))
        lines = [event_line(e) for e in evs] or ["이벤트가 없습니다."]
        k = self.choose("이벤트", lines, {"a": "시도 로그 보기"})
        if k != "a":
            return
        aid = self.ask_line("시도 id (예: A12)")
        if aid is None:
            return
        aid = aid.strip()
        if not ids.is_id(aid, ids.Kind.ATTEMPT):
            self._fail("A12 같은 시도 id를 적어 주세요.")
            return
        res = self.call(Op.LOG_ATTEMPT, {"attempt_id": aid})
        if res is not None:
            lines = clean_block(res.get("text") or "")
            self.show_page(f"시도 {aid} 로그", lines[-max(5, rows - 5) :] or ["기록이 없습니다."])

    def settings_flow(self) -> None:
        paths = self.backend.paths
        k = self.choose(
            "설정",
            [
                "원격 VM: P1c부터 이 화면에서 등록합니다. "
                f"지금은 {paths.control_file('hosts.toml')} 에 직접 적습니다.",
                "지휘관 끄기·켜기: P1b부터입니다.",
            ],
            {
                "1": "offering 끄기·켜기",
                "2": "Claude 토큰 넣기·바꾸기",
                "3": "제어 파일 반영",
                **({"4": "상주 작업 지우기"} if self.uninstall_launchd is not None else {}),
            },
        )
        if k == "1":
            self.offering_flow()
        elif k == "2":
            self.cred_flow()
        elif k == "3":
            self.policy_flow()
        elif k == "4":
            self.launchd_remove_flow()

    def launchd_remove_flow(self) -> None:
        """DN-28: boot out both launchd agents and remove their plists, after Enter."""
        if self.uninstall_launchd is None or self._locally_refused():
            return
        paths = self.backend.paths
        if not self.confirm(
            "상주 작업 지우기\nlaunchd의 관리 프로그램·감시 작업을 내리고 plist를 지웁니다. "
            "관리 프로그램도 함께 멈춥니다."
        ):
            self._cancelled()
            return
        try:
            self.uninstall_launchd(paths)
        except Exception as e:  # LaunchdError: another install owns the labels
            why = getattr(e, "message_ko", None) or type(e).__name__
            self._fail(f"지우지 못했습니다: {clean_line(why, 200)}")
            return
        set_launchd_declined(paths, True)
        self._launchd_cache = None
        self._ok("상주 작업을 지웠습니다. 다시 등록하려면 '지금 할 일'이나 설정 안내를 쓰세요.")
        self.next_refresh = 0.0

    def offering_flow(self) -> None:
        if self._refused(Op.OFFERING_ENABLE, Op.OFFERING_DISABLE):
            return
        rows: list[tuple[str, tuple[str, bool]]] = []
        with self.backend.ro() as conn:
            if conn is not None:
                try:
                    rows = [
                        (f"{o.offering.id} ({'꺼짐' if o.disabled else '켜짐'})", (o.offering.id, o.disabled))
                        for o in repo.list_offerings(conn)
                    ]
                except sqlite3.Error:
                    rows = []
        chosen = self.pick_from("offering", rows)
        if chosen is None:
            return
        oid, disabled = chosen
        if disabled:
            self.act(Op.OFFERING_ENABLE, {"offering_id": oid})
        else:
            self.act(Op.OFFERING_DISABLE, {"offering_id": oid})

    def cred_flow(self, item: TodoItem | None = None) -> None:
        if self._refused(Op.CRED_ADD) or self._locally_refused():
            return  # the token goes in from a terminal the manager takes commands from
        if item is not None and item.kind == NoticeKind.TOKEN_AGE.value:
            # DN-11: a token of unknown age or near its end: the date alone, or a new token.
            k = self.choose(
                "Claude 토큰", [clean_line(item.label_ko, 500)], {"1": "발급일만 적기", "2": "토큰 다시 넣기"}
            )
            if k is None:
                self._cancelled()
                return
            if k == "1":
                self.issued_date_flow()
                return
        if self.run_attached is None:
            self._fail("여기서는 토큰을 넣을 수 없습니다.")
            return
        with self.term.cooked():
            self.term.write(
                "\nClaude 토큰 넣기\n다른 터미널에서 직접 `claude setup-token`을 실행해 토큰을 받아 두세요.\n"
            )
            ok = store_claude_token(self.term.write, self.run_attached, self.backend)
        if ok:
            self._ok("Claude 토큰을 키체인에 넣었습니다.")
        else:
            self._fail("Claude 토큰을 넣지 못했습니다.")

    def issued_date_flow(self) -> None:
        today = time.strftime("%Y-%m-%d", time.localtime(self.clock()))
        text = self.ask_line("토큰 발급일 (YYYY-MM-DD)", default=today)
        if text is None:
            self._cancelled()
            return
        try:
            issued = parse_issue_date(text, self.clock())
        except ValueError:
            self._fail("날짜를 읽지 못했습니다. 2026-12-07 처럼 오늘이나 지난 날짜를 적으세요.")
            return
        when = self.clock() if issued is None else issued
        self.act(
            Op.CRED_ADD,
            {"kind": "claude-setup-token", "only": "issued_at", "issued_at": int(when)},
            summary=f"Claude 토큰 발급일 적기\n발급일 {time.strftime('%Y-%m-%d', time.localtime(when))}",
        )

    def start_manager_flow(self) -> None:
        if self.start_manager is None or self._locally_refused():
            return
        k = self.choose(
            "관리 프로그램", ["관리 프로그램이 답하지 않습니다. 지금 백그라운드로 띄울까요?"], {"1": "띄우기"}
        )
        if k is None:
            self._cancelled()
            return
        try:
            pid = self.start_manager(self.backend.paths)
        except Exception as e:  # LaunchdError, OSError: show and stay on the screen
            self._fail(
                f"띄우지 못했습니다: {clean_line(getattr(e, 'message_ko', None) or type(e).__name__, 200)}"
            )
            return
        self._ok(f"관리 프로그램을 띄웠습니다 (pid {pid}). 기록: {manager_log(self.backend.paths)}")
        self.next_refresh = 0.0

    def help_flow(self) -> None:
        self.show_page("도움말", _HELP_KO)
