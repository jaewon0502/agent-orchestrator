"""orch.cli.term: key decoding, and the raw-mode session on a pseudo-terminal the test opens itself.

Never the person's terminal: a pty pair from os.openpty().
"""

from __future__ import annotations

import os
import termios

import pytest

from orch.cli.term import ALT_OFF, ALT_ON, PASTE_OFF, PASTE_ON, AnsiTerminal, decode
from orch.human.client import DevTty


@pytest.mark.parametrize(
    ("burst", "kind", "text"),
    [
        (b"", "tick", ""),
        (b"\r", "enter", ""),
        (b"\n", "enter", ""),
        (b"\r\r", "paste", "\r\r"),
        (b"s", "char", "s"),
        ("가".encode(), "char", "가"),
        (b"ab", "paste", "ab"),
        (b"\x1b[200~line\nnext\x1b[201~", "paste", "line\nnext"),
        (b"\x1b[200~\r\x1b[201~", "paste", "\r"),
        (b"\x7f", "backspace", ""),
        (b"\x15", "kill", ""),
        (b"\x04", "eof", ""),
        (b"\x1b", "esc", ""),
        (b"\x1b[A", "up", ""),
        (b"\x1b[15~", "other", ""),
        (b"\x07", "other", ""),
    ],
)
def test_decode(burst, kind, text):
    key = decode(burst)
    assert key.kind == kind
    if text:
        assert key.text == text


@pytest.fixture
def pty():
    master, slave = os.openpty()
    tty = DevTty(os.ttyname(slave))
    try:
        yield master, slave, tty
    finally:
        tty.close()
        os.close(master)
        os.close(slave)


def attrs(fd: int) -> list:
    """termios attributes without PENDIN, which the tty driver itself sets when it
    goes back to canonical mode (macOS)."""
    a = termios.tcgetattr(fd)
    a[3] &= ~getattr(termios, "PENDIN", 0)
    return a


def _drain(master: int) -> bytes:
    import select

    out = b""
    while select.select([master], [], [], 0.05)[0]:
        chunk = os.read(master, 65536)
        if not chunk:
            break
        out += chunk
    return out


def test_session_restores_terminal_on_exception(pty):
    master, slave, tty = pty
    before = attrs(slave)
    term = AnsiTerminal(tty)
    with pytest.raises(RuntimeError), term.session():
        lflag = termios.tcgetattr(slave)[3]
        assert not lflag & termios.ICANON and not lflag & termios.ECHO
        assert lflag & termios.ISIG  # Ctrl-C still interrupts
        raise RuntimeError("boom")
    assert attrs(slave) == before
    out = _drain(master).decode()
    assert out.index(ALT_ON) < out.index(PASTE_ON) < out.index(PASTE_OFF) < out.index(ALT_OFF)


def test_session_restores_terminal_on_ctrl_c(pty):
    master, slave, tty = pty
    before = attrs(slave)
    with pytest.raises(KeyboardInterrupt), AnsiTerminal(tty).session():
        raise KeyboardInterrupt
    assert attrs(slave) == before


def test_cooked_switches_back_and_forth(pty):
    master, slave, tty = pty
    before = attrs(slave)
    term = AnsiTerminal(tty, fullscreen=False)
    with term.session():
        with term.cooked():
            assert termios.tcgetattr(slave)[3] & termios.ICANON
        assert not termios.tcgetattr(slave)[3] & termios.ICANON
    assert attrs(slave) == before
    with term.cooked():  # outside a session: nothing to switch
        assert attrs(slave) == before
    assert ALT_ON not in _drain(master).decode()


def test_poll_reads_a_burst_or_times_out(pty):
    master, slave, tty = pty
    term = AnsiTerminal(tty)
    with term.session():
        assert term.poll(0.01) == b""
        os.write(master, b"s")
        assert term.poll(1.0) == b"s"
        os.write(master, b"\x1b[200~ab\ncd\x1b[201~")
        assert decode(term.poll(1.0)).kind == "paste"
