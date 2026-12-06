"""orch.human.identity: P1a interpretation H (code on the terminal, typed back).

Terminal writes go either to a fake writer or to a pseudo-terminal the test
opens itself (os.openpty); never to the person's terminal.
"""

from __future__ import annotations

import errno
import os
import re
import subprocess
from types import SimpleNamespace

import pytest

from orch.human import identity as idm
from orch.human.identity import ALPHABET, CODE_LEN, IdentityError, IdentityGate, TtyWriteError
from orch.human.protocol import ErrorCode, Op

TTY = "/dev/ttys901"
OTHER_TTY = "/dev/pts/7"
CODE_RE = re.compile(r"확인 코드: ([A-Z0-9]{6})")


class Clock:
    def __init__(self, t: float = 1_000_000.0) -> None:
        self.t = t

    def __call__(self) -> float:
        return self.t


class Writer:
    def __init__(self, fail: bool = False) -> None:
        self.writes: list[tuple[str, str]] = []
        self.fail = fail

    def __call__(self, path: str, text: str) -> None:
        if self.fail:
            raise TtyWriteError(errno.EIO, "boom")
        self.writes.append((path, text))

    def last_code(self) -> str:
        m = CODE_RE.search(self.writes[-1][1])
        assert m, self.writes[-1][1]
        return m.group(1)


@pytest.fixture
def gate():
    clock, writer = Clock(), Writer()
    g = IdentityGate(clock, writer)
    return SimpleNamespace(gate=g, clock=clock, writer=writer)


ARGS = {"target": "L42"}


def code_error(fn) -> ErrorCode:
    with pytest.raises(IdentityError) as ei:
        fn()
    return ei.value.code


def test_issue_writes_code_to_terminal_only(gate):
    ch = gate.gate.issue(Op.UNHOLD, ARGS, TTY)
    assert len(gate.writer.writes) == 1
    path, text = gate.writer.writes[0]
    assert path == TTY
    code = gate.writer.last_code()
    assert len(code) == CODE_LEN and set(code) <= set(ALPHABET)
    assert "보류 해제 L42" in text
    # The challenge returned to the socket never carries the code.
    assert code not in repr(ch) and code not in ch.challenge_id and code not in ch.hint_ko
    assert ch.expires_at == gate.clock.t + idm.TTL_S
    assert ch.hint_ko == "보류 해제 L42"


def test_alphabet_has_no_look_alikes():
    for ch in "0O1IL2Z5S8BGV":
        assert ch not in ALPHABET
    assert len(set(ALPHABET)) == len(ALPHABET)


def test_verify_success_is_single_use(gate):
    ch = gate.gate.issue(Op.UNHOLD, ARGS, TTY)
    code = gate.writer.last_code()
    gate.gate.verify(ch.challenge_id, code, Op.UNHOLD, ARGS, tty_path=TTY)
    assert code_error(lambda: gate.gate.verify(ch.challenge_id, code, Op.UNHOLD, ARGS, tty_path=TTY)) is (
        ErrorCode.CHALLENGE_UNKNOWN
    )


def test_code_input_is_normalized(gate):
    ch = gate.gate.issue(Op.UNHOLD, ARGS, TTY)
    code = gate.writer.last_code()
    typed = f" {code[:3].lower()}-{code[3:].lower()} "
    gate.gate.verify(ch.challenge_id, typed, Op.UNHOLD, ARGS, tty_path=TTY)


def test_expiry(gate):
    ch = gate.gate.issue(Op.UNHOLD, ARGS, TTY)
    code = gate.writer.last_code()
    gate.clock.t += idm.TTL_S + 0.001
    assert code_error(lambda: gate.gate.verify(ch.challenge_id, code, Op.UNHOLD, ARGS, tty_path=TTY)) is (
        ErrorCode.CODE_EXPIRED
    )
    assert gate.gate.pending_count() == 0


def test_just_before_expiry_still_works(gate):
    ch = gate.gate.issue(Op.UNHOLD, ARGS, TTY)
    code = gate.writer.last_code()
    gate.clock.t += idm.TTL_S - 0.001
    gate.gate.verify(ch.challenge_id, code, Op.UNHOLD, ARGS, tty_path=TTY)


@pytest.mark.parametrize(
    "op, args, tty",
    [
        (Op.UNHOLD, {"target": "L43"}, TTY),  # other target
        (Op.UNHOLD, {"target": "L42", "note": "x"}, TTY),  # extra arg
        (Op.RESUME, {"scope": "all"}, TTY),  # other op
        (Op.UNHOLD, ARGS, OTHER_TTY),  # other terminal
        (Op.UNHOLD, ARGS, None),  # no terminal
    ],
)
def test_binding_to_request_and_terminal(gate, op, args, tty):
    ch = gate.gate.issue(Op.UNHOLD, ARGS, TTY)
    code = gate.writer.last_code()
    assert code_error(lambda: gate.gate.verify(ch.challenge_id, code, op, args, tty_path=tty)) is (
        ErrorCode.CHALLENGE_MISMATCH
    )
    # A mismatch consumes the challenge: the right request cannot use it afterwards.
    assert code_error(lambda: gate.gate.verify(ch.challenge_id, code, Op.UNHOLD, ARGS, tty_path=TTY)) is (
        ErrorCode.CHALLENGE_UNKNOWN
    )


def test_try_limit(gate):
    ch = gate.gate.issue(Op.UNHOLD, ARGS, TTY)
    code = gate.writer.last_code()
    wrong = "AAAAAA" if code != "AAAAAA" else "CCCCCC"

    def bad():
        gate.gate.verify(ch.challenge_id, wrong, Op.UNHOLD, ARGS, tty_path=TTY)

    with pytest.raises(IdentityError) as ei:
        bad()
    assert ei.value.code is ErrorCode.CODE_WRONG and "2번" in ei.value.message_ko
    assert code_error(bad) is ErrorCode.CODE_WRONG
    assert code_error(bad) is ErrorCode.CODE_LOCKED
    assert code_error(lambda: gate.gate.verify(ch.challenge_id, code, Op.UNHOLD, ARGS, tty_path=TTY)) is (
        ErrorCode.CHALLENGE_UNKNOWN
    )


def test_wrong_then_right(gate):
    ch = gate.gate.issue(Op.UNHOLD, ARGS, TTY)
    code = gate.writer.last_code()
    wrong = "AAAAAA" if code != "AAAAAA" else "CCCCCC"
    assert code_error(lambda: gate.gate.verify(ch.challenge_id, wrong, Op.UNHOLD, ARGS, tty_path=TTY)) is (
        ErrorCode.CODE_WRONG
    )
    gate.gate.verify(ch.challenge_id, code, Op.UNHOLD, ARGS, tty_path=TTY)


def test_codes_differ_between_challenges(gate):
    codes = set()
    for _ in range(5):
        gate.gate.issue(Op.UNHOLD, ARGS, TTY)
        codes.add(gate.writer.last_code())
    assert len(codes) > 1


def test_unknown_challenge(gate):
    assert code_error(lambda: gate.gate.verify("nonexistent1", "ACDEFH", Op.UNHOLD, ARGS, tty_path=TTY)) is (
        ErrorCode.CHALLENGE_UNKNOWN
    )


def test_no_terminal_no_challenge(gate):
    for bad in ("", "/dev/null", "/dev/tty", "/dev/console", "/tmp/ttys001", "/dev/ttys001/../null"):
        assert code_error(lambda bad=bad: gate.gate.issue(Op.UNHOLD, ARGS, bad)) is ErrorCode.NO_TTY
    assert gate.writer.writes == []
    assert gate.gate.pending_count() == 0


def test_writer_failure_keeps_nothing():
    g = IdentityGate(Clock(), Writer(fail=True))
    with pytest.raises(IdentityError) as ei:
        g.issue(Op.UNHOLD, ARGS, TTY)
    assert ei.value.code is ErrorCode.IDENTITY_UNAVAILABLE
    assert g.pending_count() == 0


def test_pending_cap_drops_oldest():
    clock, writer = Clock(), Writer()
    g = IdentityGate(clock, writer, max_pending=2)
    first = g.issue(Op.UNHOLD, ARGS, TTY)
    first_code = writer.last_code()
    clock.t += 1
    g.issue(Op.UNHOLD, ARGS, TTY)
    clock.t += 1
    g.issue(Op.UNHOLD, ARGS, TTY)
    assert g.pending_count() == 2
    assert code_error(lambda: g.verify(first.challenge_id, first_code, Op.UNHOLD, ARGS, tty_path=TTY)) is (
        ErrorCode.CHALLENGE_UNKNOWN
    )


# --------------------------------------------------------------------------- terminal helpers


@pytest.mark.parametrize(
    "ps, want",
    [
        ("ttys003", "/dev/ttys003"),
        ("  ttys003\n", "/dev/ttys003"),
        ("pts/4", "/dev/pts/4"),
        ("??", None),
        ("?", None),
        ("-", None),
        ("console", None),
        ("tty1", None),
        ("../ttys003", None),
    ],
)
def test_tty_device_path(ps, want):
    assert idm.tty_device_path(ps) == want


def fake_run(stdout: str = "", rc: int = 0, exc: Exception | None = None):
    calls = []

    def run(argv, **kw):
        calls.append((argv, kw))
        if exc is not None:
            raise exc
        return subprocess.CompletedProcess(argv, rc, stdout.encode(), b"")

    run.calls = calls
    return run


def test_tty_of_pid():
    run = fake_run("ttys012\n")
    assert idm.tty_of_pid(123, run=run) == "/dev/ttys012"
    argv, kw = run.calls[0]
    assert argv == ["ps", "-o", "tty=", "-p", "123"]
    assert kw["env"]["PATH"] == "/bin:/usr/bin"
    assert idm.tty_of_pid(123, run=fake_run("??\n")) is None
    assert idm.tty_of_pid(123, run=fake_run("", rc=1)) is None
    assert idm.tty_of_pid(123, run=fake_run("ttys1\nttys2\n")) is None
    assert idm.tty_of_pid(123, run=fake_run(exc=OSError("no ps"))) is None
    assert idm.tty_of_pid(123, run=fake_run(exc=subprocess.TimeoutExpired("ps", 5))) is None
    assert idm.tty_of_pid(0, run=fake_run("ttys001")) is None
    assert idm.tty_of_pid(True, run=fake_run("ttys001")) is None  # type: ignore[arg-type]


@pytest.fixture
def pty():
    master, slave = os.openpty()
    path = os.ttyname(slave)
    yield SimpleNamespace(master=master, slave=slave, path=path)
    os.close(master)
    os.close(slave)


def read_master(fd: int) -> bytes:
    import select

    out = b""
    while select.select([fd], [], [], 0.2)[0]:
        chunk = os.read(fd, 4096)
        if not chunk:
            break
        out += chunk
    return out


def test_write_to_tty_on_own_pty(pty):
    if not idm.is_tty_device_path(pty.path):
        pytest.skip(f"pty path {pty.path} is not a pseudo-terminal path this platform uses")
    idm.write_to_tty(pty.path, "[orch] 확인 코드: ACDE34\r\n")
    assert "확인 코드: ACDE34".encode() in read_master(pty.master)


def test_write_to_tty_checks_owner(pty):
    if not idm.is_tty_device_path(pty.path):
        pytest.skip("not a pseudo-terminal path")
    with pytest.raises(TtyWriteError) as ei:
        idm.write_to_tty(pty.path, "x", uid=os.getuid() + 1)
    assert ei.value.errno == errno.EPERM
    assert read_master(pty.master) == b""


@pytest.mark.parametrize(
    "path", ["/dev/null", "/dev/tty", "/tmp/x", "/dev/ttys1/../../etc/passwd", "ttys001"]
)
def test_write_to_tty_refuses_other_paths(path):
    with pytest.raises(TtyWriteError):
        idm.write_to_tty(path, "x")


def test_write_to_tty_missing_device():
    with pytest.raises(TtyWriteError):
        idm.write_to_tty("/dev/pts/999999" if os.path.isdir("/dev/pts") else "/dev/ttys9999", "x")


def test_gate_with_real_writer_on_pty(pty):
    if not idm.is_tty_device_path(pty.path):
        pytest.skip("not a pseudo-terminal path")
    g = IdentityGate(Clock(), idm.write_to_tty)
    ch = g.issue(Op.POLICY_APPLY, {"plan_hash": "a" * 64}, pty.path)
    m = CODE_RE.search(read_master(pty.master).decode())
    assert m
    g.verify(ch.challenge_id, m.group(1), Op.POLICY_APPLY, {"plan_hash": "a" * 64}, tty_path=pty.path)
