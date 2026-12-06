"""What the `orch` CLI uses to talk to the manager (DESIGN §18.1, §19.3).

``HumanClient.call(op, args)`` sends one request over the human socket and
handles an identity challenge: it flushes keys typed earlier, asks for the code
the manager wrote on this terminal, and resends with ``confirm``. One connection
per request, so typing the code is not limited by the server's read timeout.

``confirm_enter(tty, summary_ko)`` is the confirmation screen of §18.1: it shows
what will happen and accepts only an Enter pressed after that. Keys typed before
the screen appeared are thrown away, and a paste (several bytes at once, or a
bracketed paste) never counts as Enter.

When the manager does not answer, :class:`ManagerUnavailable` is raised with a
plain Korean message; `orch stop` then leaves the stop-request file (§11.2,
wave 3). When it answers that this terminal may not run the op (the peer check,
§2.1), :class:`PeerRefused` carries its reason; that is an answer, so no
stop-request file is left.
"""

from __future__ import annotations

import contextlib
import os
import select
import socket
import termios
from collections.abc import Iterator, Mapping
from pathlib import Path
from typing import Any, Protocol

from orch.human.identity import MAX_TRIES
from orch.human.protocol import (
    MAX_MESSAGE_BYTES,
    PEER_REFUSAL_CODES,
    Confirm,
    ErrorCode,
    Op,
    ProtocolError,
    Request,
    Response,
    decode_response,
    encode_request,
    make_request,
)
from orch.human.server import SocketPathTooLong, check_socket_path
from orch.session import clean_text

__all__ = [
    "CODE_PROMPT_KO",
    "DevTty",
    "HumanClient",
    "HumanError",
    "ManagerUnavailable",
    "PeerRefused",
    "TtyIO",
    "confirm_enter",
    "open_tty",
]

CODE_PROMPT_KO = "터미널에 표시된 확인 코드를 입력하세요: "
ENTER_PROMPT_KO = "실행하려면 Enter를 누르세요. 다른 키를 누르면 그만둡니다."
#: P1a-DEFAULT: `orch stop` must report within "몇 초" (§11.2).
DEFAULT_TIMEOUT_S = 5.0
_MSG_UNAVAILABLE = "관리 프로그램이 답하지 않습니다. 관리 프로그램이 떠 있는지 확인하세요"
_MSG_NO_TTY = "제어 터미널이 없어 확인 코드를 입력할 수 없습니다. 터미널에서 직접 실행하세요"
_BRACKETED_PASTE_ON = "\x1b[?2004h"
_BRACKETED_PASTE_OFF = "\x1b[?2004l"


def unavailable_ko(sock_path: str | os.PathLike[str]) -> str:
    """Why the manager does not answer, when the client can tell: a socket path too long
    for ``sun_path`` (a long ORCH_STATE_HOME) means no manager can ever listen there."""
    try:
        check_socket_path(sock_path)
    except SocketPathTooLong as e:
        return e.message_ko
    return _MSG_UNAVAILABLE


class HumanError(Exception):
    """The manager refused or failed. ``message_ko`` is ready to show."""

    def __init__(self, code: str, message_ko: str) -> None:
        super().__init__(f"{code}: {message_ko}")
        self.code = code
        self.message_ko = message_ko


class ManagerUnavailable(HumanError):
    """No answer from the manager (no socket, refused, timed out, closed early)."""

    def __init__(self, message_ko: str = _MSG_UNAVAILABLE) -> None:
        super().__init__("unavailable", message_ko)


class PeerRefused(HumanError):
    """The manager answered that this terminal may not run the op (denied, readonly,
    stop_only; §2.1). ``message_ko`` says why and where to type instead."""


# --------------------------------------------------------------------------- terminal


class TtyIO(Protocol):
    """The person's terminal. Tests pass a fake or a pty they created."""

    def flush_input(self) -> None: ...
    def write(self, text: str) -> None: ...
    def readline(self) -> str: ...
    def keypress_mode(self) -> contextlib.AbstractContextManager[None]: ...
    def read_burst(self) -> bytes: ...


class DevTty:
    """A terminal device opened by path (default ``/dev/tty``, the controlling terminal).

    ``read_burst`` returns the bytes of one key press, or of a whole paste: after
    the first byte it keeps reading while more arrive within ``burst_window_s``.
    """

    def __init__(self, path: str = "/dev/tty", *, burst_window_s: float = 0.05, max_line: int = 256) -> None:
        self._fd = os.open(path, os.O_RDWR | os.O_NOCTTY | getattr(os, "O_CLOEXEC", 0))
        if not os.isatty(self._fd):
            os.close(self._fd)
            raise OSError(f"not a terminal: {path}")
        self._burst = burst_window_s
        self._max_line = max_line

    def close(self) -> None:
        if self._fd >= 0:
            os.close(self._fd)
            self._fd = -1

    def __enter__(self) -> DevTty:
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def fileno(self) -> int:
        return self._fd

    def flush_input(self) -> None:
        termios.tcflush(self._fd, termios.TCIFLUSH)

    def write(self, text: str) -> None:
        data = text.encode("utf-8")
        while data:
            n = os.write(self._fd, data)
            data = data[n:]

    def readline(self) -> str:
        """One line in the terminal's normal (canonical, echoing) mode, newline dropped."""
        out = bytearray()
        while len(out) < self._max_line:
            chunk = os.read(self._fd, 1)
            if not chunk or chunk in (b"\n", b"\r"):
                break
            out += chunk
        return out.decode("utf-8", "replace")

    @contextlib.contextmanager
    def keypress_mode(self) -> Iterator[None]:
        """No line editing, no echo; signals (Ctrl-C) still work. Restored on exit."""
        old = termios.tcgetattr(self._fd)
        new = termios.tcgetattr(self._fd)
        new[3] &= ~(termios.ICANON | termios.ECHO)
        new[6][termios.VMIN] = 1
        new[6][termios.VTIME] = 0
        termios.tcsetattr(self._fd, termios.TCSANOW, new)
        try:
            yield
        finally:
            termios.tcsetattr(self._fd, termios.TCSANOW, old)

    def read_burst(self) -> bytes:
        out = bytearray(os.read(self._fd, 1024))
        while len(out) < 65536:
            ready, _, _ = select.select([self._fd], [], [], self._burst)
            if not ready:
                break
            chunk = os.read(self._fd, 1024)
            if not chunk:
                break
            out += chunk
        return bytes(out)


def open_tty() -> DevTty | None:
    """The controlling terminal, or None when there is none (pipe, launchd, script)."""
    try:
        return DevTty("/dev/tty")
    except OSError:
        return None


def confirm_enter(tty: TtyIO, summary_ko: str) -> bool:
    """Show ``summary_ko`` and return True only for an Enter pressed after it (§18.1).

    Order matters: switch to key-press mode, then drop pending input, then show
    the screen, then read. P1a-DEFAULT: accepted is exactly one CR or LF byte in one burst.
    Anything else (another key, a paste, a bracketed paste, Enter plus more) is
    False. Bracketed paste is turned on while waiting, so a pasted newline
    arrives wrapped in ESC [200~ ... ESC [201~ and is refused.
    """
    lines = [clean_text(line).strip() for line in str(summary_ko).split("\n")]
    text = "\n".join(line for line in lines if line)
    with tty.keypress_mode():
        tty.write(_BRACKETED_PASTE_ON)
        try:
            tty.flush_input()
            tty.write(f"\n{text}\n{ENTER_PROMPT_KO}\n")
            burst = tty.read_burst()
        finally:
            tty.write(_BRACKETED_PASTE_OFF)
    accepted = burst in (b"\r", b"\n")
    tty.write("실행합니다.\n" if accepted else "그만뒀습니다.\n")
    return accepted


# --------------------------------------------------------------------------- client


class HumanClient:
    """Requests over the human socket. ``tty`` None opens /dev/tty only when a code is needed."""

    def __init__(
        self,
        sock_path: str | os.PathLike[str],
        *,
        tty: TtyIO | None = None,
        timeout: float = DEFAULT_TIMEOUT_S,
    ) -> None:
        self.path = Path(sock_path)
        self._tty = tty
        self._timeout = float(timeout)

    def call(self, op: Op | str, args: Mapping[str, Any] | None = None) -> dict[str, Any]:
        """Send ``op`` and return its result. Raises HumanError / ManagerUnavailable."""
        try:
            req = make_request(op, args)
        except ProtocolError as e:
            raise HumanError(e.code.value, e.message_ko) from None
        resp = self._roundtrip(req)
        if resp.challenge is None:
            return _result(resp)
        challenge = resp.challenge
        # P1a-DEFAULT: at most MAX_TRIES prompts per call, empty entries included.
        with self._terminal() as tty:
            for _ in range(MAX_TRIES):
                code = self._ask_code(tty)
                try:
                    confirmed = make_request(req.op, req.args, confirm=Confirm(challenge.challenge_id, code))
                except ProtocolError as e:
                    tty.write(f"{e.message_ko}\n")
                    continue
                resp = self._roundtrip(confirmed)
                if resp.error is not None and resp.error.code == ErrorCode.CODE_WRONG:
                    tty.write(f"{resp.error.message_ko}\n")
                    continue
                break
        if resp.challenge is not None:  # no code was accepted for sending; the manager asked again
            raise HumanError(ErrorCode.IDENTITY_UNAVAILABLE.value, "본인 확인을 마치지 못했습니다")
        if resp.error is not None and resp.error.code == ErrorCode.CODE_WRONG:
            raise HumanError(resp.error.code, "확인 코드를 맞히지 못했습니다. 처음부터 다시 하세요")
        return _result(resp)

    @contextlib.contextmanager
    def _terminal(self) -> Iterator[TtyIO]:
        if self._tty is not None:
            yield self._tty
            return
        tty = open_tty()
        if tty is None:
            raise HumanError(ErrorCode.NO_TTY.value, _MSG_NO_TTY)
        with tty:
            yield tty

    def _ask_code(self, tty: TtyIO) -> str:
        tty.flush_input()  # only what is typed after the prompt counts (§18.1)
        tty.write(CODE_PROMPT_KO)
        return tty.readline().strip()

    def _roundtrip(self, req: Request) -> Response:
        data = encode_request(req)
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(self._timeout)
        try:
            try:
                s.connect(str(self.path))
            except OSError:
                raise ManagerUnavailable(unavailable_ko(self.path)) from None
            try:
                s.sendall(data)
                line = _read_response_line(s)
            except OSError:
                raise ManagerUnavailable() from None
        finally:
            s.close()
        if line is None:
            raise ManagerUnavailable()
        try:
            resp = decode_response(line)
        except ProtocolError as e:
            raise HumanError(
                "bad_response", f"관리 프로그램 응답을 읽지 못했습니다: {e.message_ko}"
            ) from None
        if resp.id not in (req.id, "-"):
            raise HumanError("bad_response", "관리 프로그램 응답이 요청과 맞지 않습니다")
        return resp


def _read_response_line(s: socket.socket) -> bytes | None:
    buf = bytearray()
    while True:
        i = buf.find(b"\n")
        if i >= 0:
            return bytes(buf[: i + 1])
        if len(buf) >= MAX_MESSAGE_BYTES:
            raise HumanError("bad_response", "관리 프로그램 응답이 너무 큽니다")
        chunk = s.recv(65536)
        if not chunk:
            return None
        buf += chunk


def _result(resp: Response) -> dict[str, Any]:
    if resp.ok:
        return dict(resp.result or {})
    if resp.error is not None:
        if resp.error.code in PEER_REFUSAL_CODES:
            raise PeerRefused(resp.error.code, resp.error.message_ko)
        raise HumanError(resp.error.code, resp.error.message_ko)
    raise HumanError(ErrorCode.INTERNAL.value, "관리 프로그램 응답을 읽지 못했습니다")
