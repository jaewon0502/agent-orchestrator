"""Interpretation H in its P1a form: a short code on the controlling terminal (§0 H, §14 P1a).

For an op that needs the person (policy apply, unhold, lifting a stop, ...) the
manager makes a single-use code and writes it straight to the requesting
process's controlling terminal. The code never travels over the socket. The
person types it back; the client resends the request with ``confirm``.

What this stops and what it does not (§0 H): it stops mistakes and simple
proxy runs, e.g. a script or a pipe without a terminal, or a process that can
reach the socket but cannot read the person's terminal. An agent with a shell
can open its own pseudo-terminal, re-parent itself and read its own code, and
P1a has no signatures, so this is not a defence against a same-account agent.
That starts with Touch ID signatures in P1b.

A challenge is bound to the sha256 of the canonical (op, normalized args) and
(P1a-DEFAULT) to the terminal it was shown on. It expires after :data:`TTL_S`, allows
:data:`MAX_TRIES` wrong codes and is consumed by the first success.
"""

from __future__ import annotations

import errno
import hashlib
import hmac
import os
import re
import secrets
import select
import stat
import subprocess
import threading
import time
from collections.abc import Callable, Mapping
from dataclasses import dataclass, field
from typing import Any

from orch.human.protocol import Challenge, ErrorCode, Op, describe_ko, request_hash

__all__ = [
    "ALPHABET",
    "CODE_LEN",
    "MAX_TRIES",
    "TTL_S",
    "IdentityError",
    "IdentityGate",
    "TtyWriteError",
    "is_tty_device_path",
    "tty_device_path",
    "tty_of_pid",
    "write_to_tty",
]

#: P1a-DEFAULT: 6 characters from an alphabet without look-alikes (no 0/O/Q,
#: 1/I/L, 2/Z, 5/S, 8/B, G, V). 22**6 ≈ 1.1e8 codes.
ALPHABET = "ACDEFHJKMNPRTUWXY34679"
CODE_LEN = 6
TTL_S = 120.0
MAX_TRIES = 3
#: P1a-DEFAULT: at most this many open challenges; the oldest is dropped first.
MAX_PENDING = 16

#: Pseudo-terminal device paths we write to: macOS /dev/ttysNNN, Linux /dev/pts/N.
#: P1a-DEFAULT: consoles (/dev/console, /dev/ttyN) and serial lines are refused.
_TTY_PATH_RE = re.compile(r"^/dev/(?:ttys\d{1,4}|pts/\d{1,6})$")
#: ``ps -o tty=`` forms: "ttys003" (macOS), "pts/3" (Linux); "??", "?" and "-" mean none.
_PS_TTY_RE = re.compile(r"^(ttys\d{1,4}|pts/\d{1,6})$")
_PS_ENV = {"PATH": "/bin:/usr/bin", "LC_ALL": "C"}
_WRITE_TIMEOUT_S = 2.0


class IdentityError(Exception):
    """Verification failed. ``message_ko`` is safe to show; nothing secret is in it."""

    def __init__(self, code: ErrorCode, message_ko: str) -> None:
        super().__init__(f"{code}: {message_ko}")
        self.code = ErrorCode(code)
        self.message_ko = message_ko


class TtyWriteError(OSError):
    """The code could not be written to the terminal (bad path, not ours, not a tty)."""


# --------------------------------------------------------------------------- terminal I/O


def is_tty_device_path(path: str) -> bool:
    return bool(_TTY_PATH_RE.match(path))


def tty_device_path(ps_tty: str) -> str | None:
    """``ps -o tty=`` value -> device path, or None when the process has no terminal."""
    value = ps_tty.strip()
    m = _PS_TTY_RE.match(value)
    return f"/dev/{m.group(1)}" if m else None


def tty_of_pid(pid: int, *, run: Callable[..., Any] = subprocess.run, timeout: float = 5.0) -> str | None:
    """Controlling terminal of ``pid`` as a device path, via ``ps -o tty= -p <pid>``.

    None when the process has none, is gone, or ``ps`` fails (fail closed: no
    terminal means no identity check can pass). Fixed PATH, as in orch.peercheck.
    """
    if type(pid) is not int or pid <= 0:
        return None
    try:
        cp = run(
            ["ps", "-o", "tty=", "-p", str(pid)],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            env=dict(_PS_ENV),
            timeout=timeout,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return None
    if cp.returncode != 0:
        return None
    out = cp.stdout
    text = out.decode("utf-8", "replace") if isinstance(out, bytes) else str(out or "")
    lines = [ln for ln in text.split("\n") if ln.strip()]
    if len(lines) != 1:
        return None
    return tty_device_path(lines[0])


def write_to_tty(path: str, text: str, *, uid: int | None = None) -> None:
    """Write ``text`` to the terminal device ``path`` and nothing else.

    Refuses anything but a pseudo-terminal path (/dev/ttysNNN, /dev/pts/N). Opens
    with O_WRONLY|O_NOCTTY|O_NOFOLLOW|O_NONBLOCK, so the manager never gains a
    controlling terminal and a stopped terminal cannot hang it, then checks on the
    open descriptor that it is a character device, a tty, and owned by ``uid``
    (default: our uid). Raises :class:`TtyWriteError`.
    """
    if not isinstance(path, str) or not is_tty_device_path(path):
        raise TtyWriteError(errno.EINVAL, "not a terminal device path")
    want_uid = os.getuid() if uid is None else uid
    flags = os.O_WRONLY | os.O_NOCTTY | os.O_NONBLOCK | getattr(os, "O_NOFOLLOW", 0)
    flags |= getattr(os, "O_CLOEXEC", 0)
    try:
        fd = os.open(path, flags)
    except OSError as e:
        raise TtyWriteError(e.errno or errno.EIO, "cannot open terminal") from None
    try:
        st = os.fstat(fd)
        if not stat.S_ISCHR(st.st_mode):
            raise TtyWriteError(errno.EINVAL, "not a character device")
        if st.st_uid != want_uid:
            raise TtyWriteError(errno.EPERM, "terminal owned by another user")
        if not os.isatty(fd):
            raise TtyWriteError(errno.ENOTTY, "not a terminal")
        data = text.encode("utf-8")
        deadline = time.monotonic() + _WRITE_TIMEOUT_S
        while data:
            try:
                n = os.write(fd, data)
                data = data[n:]
            except BlockingIOError:
                left = deadline - time.monotonic()
                if left <= 0:
                    raise TtyWriteError(errno.ETIMEDOUT, "terminal write timed out") from None
                select.select([], [fd], [], left)
    except TtyWriteError:
        raise
    except OSError as e:
        raise TtyWriteError(e.errno or errno.EIO, "terminal write failed") from None
    finally:
        os.close(fd)


# --------------------------------------------------------------------------- gate


def _normalize_code(code: str) -> str:
    """Upper-case and drop spaces and hyphens, so "acd-e34" matches "ACDE34"."""
    return "".join(ch for ch in code.upper() if ch not in " -\t")


def _digest(code: str) -> bytes:
    return hashlib.sha256(code.encode("utf-8")).digest()


@dataclass(slots=True)
class _Pending:
    request_hash: str
    tty_path: str
    code_digest: bytes = field(repr=False)
    issued_at: float
    expires_at: float
    tries_left: int


#: Writer: (tty device path, text) -> None, raising on failure.
TtyWriter = Callable[[str, str], None]


class IdentityGate:
    """Issues and checks P1a identity codes. Thread-safe; state is in memory only.

    ``clock`` gives epoch seconds (``expires_at`` is shown to the person);
    ``writer(tty_path, text)`` puts the code line on the terminal, normally
    :func:`write_to_tty`. A manager restart drops every open challenge, which only
    means the person asks again.
    """

    def __init__(
        self,
        clock: Callable[[], float],
        writer: TtyWriter,
        *,
        ttl_s: float = TTL_S,
        max_tries: int = MAX_TRIES,
        max_pending: int = MAX_PENDING,
        token: Callable[[], str] | None = None,
        choose: Callable[[str], str] = secrets.choice,
    ) -> None:
        self._clock = clock
        self._writer = writer
        self._ttl = float(ttl_s)
        self._max_tries = int(max_tries)
        self._max_pending = int(max_pending)
        self._token = token or (lambda: secrets.token_urlsafe(12))
        self._choose = choose
        self._pending: dict[str, _Pending] = {}
        self._lock = threading.Lock()

    def __repr__(self) -> str:
        return f"IdentityGate(pending={len(self._pending)})"

    def pending_count(self) -> int:
        with self._lock:
            self._drop_expired(self._clock())
            return len(self._pending)

    def _drop_expired(self, now: float) -> None:
        for cid in [c for c, p in self._pending.items() if p.expires_at <= now]:
            del self._pending[cid]

    def issue(self, op: Op | str, args: Mapping[str, Any], tty_path: str) -> Challenge:
        """Make a code for (op, args), write it to ``tty_path`` and return the challenge.

        ``args`` must already be normalized (protocol.validate_args). Raises
        :class:`IdentityError` (NO_TTY, IDENTITY_UNAVAILABLE) when the terminal is
        missing or the code cannot be written; then no challenge is kept.
        """
        if not tty_path or not is_tty_device_path(tty_path):
            raise IdentityError(ErrorCode.NO_TTY, "제어 터미널이 없어 확인 코드를 띄울 수 없습니다")
        op = Op(op)
        hint = describe_ko(op, args)
        code = "".join(self._choose(ALPHABET) for _ in range(CODE_LEN))
        now = self._clock()
        expires = now + self._ttl
        minutes = max(1, round(self._ttl / 60))
        line = f"\r\n[orch] {hint} 확인 코드: {code}  ({minutes}분 안에 입력)\r\n"
        try:
            self._writer(tty_path, line)
        except Exception:  # any writer failure means no challenge
            raise IdentityError(
                ErrorCode.IDENTITY_UNAVAILABLE, "터미널에 확인 코드를 띄우지 못했습니다"
            ) from None
        cid = self._token()
        with self._lock:
            self._drop_expired(now)
            while len(self._pending) >= self._max_pending:
                oldest = min(self._pending, key=lambda c: self._pending[c].issued_at)
                del self._pending[oldest]
            self._pending[cid] = _Pending(
                request_hash=request_hash(op, args),
                tty_path=tty_path,
                code_digest=_digest(code),
                issued_at=now,
                expires_at=expires,
                tries_left=self._max_tries,
            )
        return Challenge(challenge_id=cid, expires_at=expires, hint_ko=hint)

    def verify(
        self,
        challenge_id: str,
        code: str,
        op: Op | str,
        args: Mapping[str, Any],
        *,
        tty_path: str | None,
    ) -> None:
        """Pass silently or raise :class:`IdentityError`.

        A request or terminal other than the one the code was issued for consumes
        the challenge (P1a-DEFAULT: treat it as tampering). A wrong code uses one
        try; the last wrong try consumes it. Success consumes it (single use).
        """
        want = request_hash(Op(op), args)
        given = _digest(_normalize_code(code if isinstance(code, str) else ""))
        with self._lock:
            now = self._clock()
            p = self._pending.get(challenge_id)
            if p is None:
                self._drop_expired(now)
                raise IdentityError(
                    ErrorCode.CHALLENGE_UNKNOWN, "확인 요청이 없거나 이미 쓰였습니다. 다시 하세요"
                )
            if p.expires_at <= now:
                del self._pending[challenge_id]
                raise IdentityError(ErrorCode.CODE_EXPIRED, "확인 코드 시간이 지났습니다. 다시 하세요")
            if not hmac.compare_digest(p.request_hash, want) or tty_path is None or p.tty_path != tty_path:
                del self._pending[challenge_id]
                raise IdentityError(
                    ErrorCode.CHALLENGE_MISMATCH, "확인 코드를 받은 요청이나 터미널과 다릅니다. 다시 하세요"
                )
            if not hmac.compare_digest(p.code_digest, given):
                p.tries_left -= 1
                if p.tries_left <= 0:
                    del self._pending[challenge_id]
                    raise IdentityError(
                        ErrorCode.CODE_LOCKED, "확인 코드를 여러 번 틀렸습니다. 처음부터 다시 하세요"
                    )
                raise IdentityError(
                    ErrorCode.CODE_WRONG, f"확인 코드가 맞지 않습니다 (남은 기회 {p.tries_left}번)"
                )
            del self._pending[challenge_id]
