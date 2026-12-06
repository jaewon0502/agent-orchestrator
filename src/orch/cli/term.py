"""The person's terminal for the home screen (DESIGN §18.1).

:class:`Terminal` is ``orch.human.client.TtyIO`` (so ``confirm_enter`` and the
identity code prompt of ``HumanClient`` use the same object) plus ``poll`` with a
timeout, ``size`` and ``cooked``. :class:`AnsiTerminal` drives a real ``/dev/tty``
with raw-mode ANSI (stdlib only); tests pass a scripted fake.

Keys arrive as bursts (``DevTty.read_burst``): one key press, or a whole paste.
:func:`decode` turns a burst into one :class:`Key`. Only a burst that is exactly one
CR or LF byte is Enter; a paste (bracketed, or several characters at once) is a
``paste`` key whose newlines are text, never a submit (§18.1).

The terminal is always restored: ``session`` restores the saved termios state, the
main screen and bracketed paste on any exit, including exceptions, Ctrl-C (SIGINT
stays on in key-press mode and raises KeyboardInterrupt), SIGTERM and SIGHUP.
"""

from __future__ import annotations

import contextlib
import os
import select
import signal
import termios
import threading
from collections.abc import Iterator
from dataclasses import dataclass
from typing import Any, Protocol

from orch.human.client import DevTty

__all__ = [
    "ALT_OFF",
    "ALT_ON",
    "CLEAR",
    "PASTE_OFF",
    "PASTE_ON",
    "AnsiTerminal",
    "Key",
    "Terminal",
    "decode",
]

PASTE_ON = "\x1b[?2004h"
PASTE_OFF = "\x1b[?2004l"
ALT_ON = "\x1b[?1049h"
ALT_OFF = "\x1b[?1049l"
CLEAR = "\x1b[H\x1b[2J"
SHOW_CURSOR = "\x1b[?25h"
_PASTE_START = b"\x1b[200~"
_PASTE_END = b"\x1b[201~"
_ARROWS = {
    b"\x1b[A": "up",
    b"\x1b[B": "down",
    b"\x1b[C": "right",
    b"\x1b[D": "left",
    b"\x1bOA": "up",
    b"\x1bOB": "down",
    b"\x1bOC": "right",
    b"\x1bOD": "left",
}


@dataclass(frozen=True, slots=True)
class Key:
    """kind: char, paste, enter, backspace, kill (Ctrl-U), esc, eof (Ctrl-D),
    up/down/left/right, tick (no key before the timeout), other."""

    kind: str
    text: str = ""


TICK = Key("tick")


def decode(burst: bytes) -> Key:
    if not burst:
        return TICK
    if _PASTE_START in burst or _PASTE_END in burst:
        body = burst.replace(_PASTE_START, b"").replace(_PASTE_END, b"")
        return Key("paste", body.decode("utf-8", "replace"))
    if burst in (b"\r", b"\n"):
        return Key("enter")
    if burst in (b"\x7f", b"\x08"):
        return Key("backspace")
    if burst == b"\x15":
        return Key("kill")
    if burst == b"\x04":
        return Key("eof")
    if burst == b"\x1b":
        return Key("esc")
    if burst in _ARROWS:
        return Key(_ARROWS[burst])
    if burst.startswith(b"\x1b"):
        return Key("other")
    text = burst.decode("utf-8", "replace")
    if len(text) == 1:
        return Key("char", text) if text.isprintable() else Key("other")
    # P1a-DEFAULT: several characters in one burst are a paste, even without a newline,
    # so a fast paste never fires single-key shortcuts.
    return Key("paste", text)


class Terminal(Protocol):
    """TtyIO (orch.human.client) plus what the home screen needs."""

    def flush_input(self) -> None: ...
    def write(self, text: str) -> None: ...
    def readline(self) -> str: ...
    def keypress_mode(self) -> contextlib.AbstractContextManager[None]: ...
    def read_burst(self) -> bytes: ...
    def poll(self, timeout: float | None) -> bytes:
        """One burst, or b"" when nothing came within ``timeout`` seconds (None: wait)."""
        ...

    def size(self) -> tuple[int, int]:
        """(columns, rows)."""
        ...

    def cooked(self) -> contextlib.AbstractContextManager[None]:
        """Normal screen and line mode for a while (identity code prompt, `security`)."""
        ...


class _Hangup(KeyboardInterrupt):
    """SIGTERM/SIGHUP while the screen is up: unwind like Ctrl-C so the terminal is restored."""


class AnsiTerminal:
    """A real terminal device. Use ``with term.session():`` around the screen."""

    def __init__(self, tty: DevTty, *, fullscreen: bool = True) -> None:
        self._tty = tty
        self._fd = tty.fileno()
        self.fullscreen = fullscreen
        self._saved: list[Any] | None = None

    # -- TtyIO
    def flush_input(self) -> None:
        self._tty.flush_input()

    def write(self, text: str) -> None:
        self._tty.write(text)

    def readline(self) -> str:
        return self._tty.readline()

    def keypress_mode(self) -> contextlib.AbstractContextManager[None]:
        return self._tty.keypress_mode()

    def read_burst(self) -> bytes:
        return self._tty.read_burst()

    # -- screen
    def poll(self, timeout: float | None) -> bytes:
        ready, _, _ = select.select([self._fd], [], [], timeout)
        if not ready:
            return b""
        # Readable but nothing read: the terminal went away. Report it as Ctrl-D so
        # every loop that waits for a key ends instead of spinning.
        return self._tty.read_burst() or b"\x04"

    def size(self) -> tuple[int, int]:
        try:
            s = os.get_terminal_size(self._fd)
        except OSError:
            return 80, 24
        return max(20, s.columns), max(8, s.lines)

    def _raw(self) -> None:
        new = termios.tcgetattr(self._fd)
        new[3] &= ~(termios.ICANON | termios.ECHO)  # ISIG stays: Ctrl-C still interrupts
        new[6][termios.VMIN] = 1
        new[6][termios.VTIME] = 0
        termios.tcsetattr(self._fd, termios.TCSANOW, new)

    def _enter_screen(self) -> None:
        self.write((ALT_ON if self.fullscreen else "") + PASTE_ON)

    def _leave_screen(self) -> None:
        self.write(PASTE_OFF + (ALT_OFF if self.fullscreen else "") + SHOW_CURSOR)

    @contextlib.contextmanager
    def session(self) -> Iterator[AnsiTerminal]:
        self._saved = termios.tcgetattr(self._fd)
        handlers: dict[int, Any] = {}
        if threading.current_thread() is threading.main_thread():

            def _raise(signum: int, frame: object) -> None:
                raise _Hangup()

            for sig in (signal.SIGTERM, signal.SIGHUP):
                handlers[sig] = signal.signal(sig, _raise)
        try:
            self._raw()
            self._enter_screen()
            yield self
        finally:
            try:
                self._leave_screen()
            except OSError:
                pass
            try:
                # TCSANOW, not TCSADRAIN: only lflag/cc change, and a terminal whose reader
                # is gone must not keep `orch` waiting for its output to drain.
                termios.tcsetattr(self._fd, termios.TCSANOW, self._saved)
            except termios.error:
                pass
            for sig, old in handlers.items():
                signal.signal(sig, old)
            self._saved = None

    @contextlib.contextmanager
    def cooked(self) -> Iterator[None]:
        if self._saved is None:  # not in a session: already cooked
            yield
            return
        self._leave_screen()
        termios.tcsetattr(self._fd, termios.TCSANOW, self._saved)
        try:
            yield
        finally:
            self._raw()
            self._enter_screen()
