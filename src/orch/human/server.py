"""The human socket (DESIGN §2.1, §18.1, §19.1).

``sockets/human/orch.sock`` in a 0700 directory, the socket itself 0600. Every
connection is checked once, right after accept, with orch.peercheck:

* operate: a controlling terminal, not below an agent CLI, an agent host app,
  a manager-spawned process group or the manager itself -> every op;
* stop_only: a terminal inside an agent host app (the Claude desktop app's
  terminal panel) -> ``status``, ``top`` and ``stop`` (owner decision 2);
* readonly: no controlling terminal (pipe, script) -> ``status`` only (§18.1);
* deny: anything else, or the peer cannot be read (fail closed).

A refused or limited request gets a short Korean reason (which agent or app,
where to type instead). Each one is also handed to ``on_refusal`` as a
:class:`Refusal`, at most one per identical (reason, op, name) every
:data:`REFUSAL_EVENT_INTERVAL_S`; the manager records it as an event on its main
thread.

Ops that need the person (protocol.IDENTITY_OPS) go through the P1a form of
interpretation H before the handler runs: the server asks the IdentityGate to
write a code to the peer's controlling terminal and answers with a challenge;
the client resends with ``confirm``; the server verifies and only then calls the
handler (orch.human.identity).

The server never opens the DB. The handler is the manager's callable
``(Request, PeerContext) -> Response``. It is called from a connection thread,
several at once, so the manager must pass the work to the thread that owns the
DB (Wave 2 threading model) and wait for the answer, or read through its own
read-only connection. For ``resume`` and ``offering_enable`` the handler decides
whether interpretation H is needed (a stop to lift, an offering turned off after
a leak); it answers ``ErrorCode.IDENTITY_REQUIRED`` without side effects and the
server turns that into a challenge. The handler sees ``ctx.identity_verified``.
"""

from __future__ import annotations

import os
import select
import socket
import stat
import sys
import threading
import time
from collections.abc import Callable
from dataclasses import dataclass, replace
from pathlib import Path

from orch import peercheck
from orch.human import identity as identity_mod
from orch.human.identity import IdentityError, IdentityGate
from orch.human.protocol import (
    ALWAYS_IDENTITY_OPS,
    CONDITIONAL_IDENTITY_OPS,
    LIMIT_NOTE_KEY,
    MAX_MESSAGE_BYTES,
    READONLY_OPS,
    STOP_ONLY_OPS,
    ErrorCode,
    Op,
    ProtocolError,
    Request,
    Response,
    challenge_response,
    decode_request,
    encode_response,
    fail,
)
from orch.peercheck import PeerIdentity, PeerLevel, PeerVerdict, primary_reason

__all__ = [
    "Handler",
    "HumanServer",
    "PeerCheck",
    "PeerContext",
    "Refusal",
    "SocketPathTooLong",
    "check_socket_path",
    "make_peer_check",
    "prepare_socket_dir",
    "refusal_ko",
    "remove_stale_socket",
]

SOCKET_MODE = 0o600
DIR_MODE = 0o700
#: sun_path size including the trailing NUL: 104 on macOS/BSD, 108 on Linux.
_SUN_PATH_MAX = 104 if sys.platform == "darwin" else 108


class SocketPathTooLong(ValueError):
    """The human socket path does not fit in ``sun_path``. ``message_ko`` is for the person."""

    def __init__(self, path: Path, size: int) -> None:
        super().__init__(f"socket path longer than {_SUN_PATH_MAX - 1} bytes: {path}")
        self.path = path
        self.size = size
        self.message_ko = (
            f"상태 폴더 경로가 너무 길어 관리 프로그램 소켓을 만들 수 없습니다"
            f" (소켓 경로 {size}바이트, 한도 {_SUN_PATH_MAX - 1}바이트, 한글은 한 글자에 3바이트)."
            f" ORCH_STATE_HOME을 더 짧은 경로로 정하세요: {path}"
        )


def check_socket_path(sock_path: str | os.PathLike[str]) -> Path:
    """The absolute socket path, or SocketPathTooLong. No side effects, so the manager,
    `orch init`, the setup guide and launchd registration can check it before anything
    is created or started."""
    path = Path(sock_path).absolute()
    size = len(os.fsencode(str(path)))
    if size >= _SUN_PATH_MAX:
        raise SocketPathTooLong(path, size)
    return path


#: P1a-DEFAULT: a connection may stay idle this long between requests.
READ_TIMEOUT_S = 10.0
#: P1a-DEFAULT: connections served at once; more get BUSY and are closed.
MAX_CONNECTIONS = 16
#: P1a-DEFAULT: a refused (deny) peer gets its one answer within this long, so a silent
#: one does not hold a connection slot for READ_TIMEOUT_S.
DENY_READ_TIMEOUT_S = 1.0
#: P1a-DEFAULT: identical refusals (reason, op, name) are handed to ``on_refusal`` at most
#: once per this many seconds, so a board polling every 2 s does not flood the events.
REFUSAL_EVENT_INTERVAL_S = 60.0
#: P1a-DEFAULT: refusal keys remembered for rate limiting; older ones are dropped beyond this.
_REFUSAL_KEYS_MAX = 256
#: P1a-DEFAULT: an agent or app name from the process table is cut to this many characters.
_NAME_MAX = 40
_UNKNOWN_ID = "-"

_MSG_DENIED = "이 프로세스에서는 관리 프로그램을 조작할 수 없습니다"
_MSG_READONLY = "제어 터미널이 없는 곳에서는 상태 요약만 볼 수 있습니다"
_MSG_BACKGROUND = "백그라운드에서 실행한 명령은 상태 요약만 볼 수 있습니다"
_MSG_ANCESTRY = "명령을 실행한 프로세스를 끝까지 확인하지 못해 상태 요약만 볼 수 있습니다"
_MSG_AGENT_CLI = "이 명령은 AI 에이전트({name}) 안에서 실행되어 받지 않았습니다. 직접 연 터미널에서 치세요"
_MSG_HOST_APP = (
    "이 터미널은 AI가 직접 입력할 수 있는 앱({name}) 안에 있어 상태 보기와 orch stop만 됩니다."
    " 다른 명령은 따로 연 터미널에서 치세요"
)
_MSG_NO_IDENTITY = "본인 확인을 할 수 없습니다. 관리 프로그램을 다시 띄우세요"
_MSG_NO_TTY = "제어 터미널이 없어 본인 확인을 할 수 없습니다. 터미널에서 직접 실행하세요"
_MSG_INTERNAL = "관리 프로그램 내부 오류입니다. orch events를 확인하세요"
_MSG_BUSY = "관리 프로그램이 바쁩니다. 잠시 뒤 다시 하세요"


@dataclass(frozen=True, slots=True)
class PeerContext:
    """What the handler learns about the caller."""

    pid: int | None
    uid: int | None
    level: PeerLevel
    reasons: tuple[str, ...] = ()
    #: True only after interpretation H passed for this very request.
    identity_verified: bool = False
    #: Terminal the identity code was shown on (set with identity_verified).
    tty_path: str | None = None
    #: Agent CLI (deny) or agent host app (stop_only) found above the peer, cleaned.
    agent: str | None = None


@dataclass(frozen=True, slots=True)
class Refusal:
    """A request the peer check refused or limited, for the manager's event log.

    Ids and kinds only: no pids, no request arguments.
    """

    #: Reason code (orch.peercheck.primary_reason): "agent_cli_ancestor",
    #: "agent_host_app", "no_controlling_tty", "uid_mismatch", ...
    reason: str
    level: PeerLevel
    #: The op asked for; None when the request could not be read.
    op: str | None
    #: The agent CLI or agent host app that set the level, if any.
    name: str | None

    @property
    def denied(self) -> bool:
        return self.level is PeerLevel.DENY

    def payload(self) -> dict[str, str]:
        out = {"reason": self.reason, "level": self.level.value}
        if self.op:
            out["op"] = self.op
        if self.name:
            out["name"] = self.name
        return out


def _safe_name(name: str | None) -> str | None:
    """A process-table name fit for a message: printable characters only, cut short."""
    if not name:
        return None
    text = "".join(c for c in str(name) if c.isprintable())[:_NAME_MAX].strip()
    return text or None


def refusal_ko(level: PeerLevel, reasons: tuple[str, ...], agent: str | None = None) -> str:
    """Why a peer at ``level`` cannot run the op it asked for, for the person."""
    code = primary_reason(level, reasons)
    name = _safe_name(agent)
    if level is PeerLevel.DENY:
        if code == "agent_cli_ancestor":
            return _MSG_AGENT_CLI.format(name=name or "?")
        return _MSG_DENIED
    if level is PeerLevel.READONLY:
        return {"not_terminal_foreground": _MSG_BACKGROUND, "ancestry_incomplete": _MSG_ANCESTRY}.get(
            code, _MSG_READONLY
        )
    if level is PeerLevel.STOP_ONLY:
        return _MSG_HOST_APP.format(name=name or "?")
    return _MSG_DENIED


def _allowed(level: PeerLevel, op: Op) -> bool:
    if level is PeerLevel.OPERATE:
        return True
    if level is PeerLevel.STOP_ONLY:
        return op in STOP_ONLY_OPS
    if level is PeerLevel.READONLY:
        return op in READONLY_OPS
    return False


_REFUSAL_CODES = {
    PeerLevel.READONLY: ErrorCode.READONLY,
    PeerLevel.STOP_ONLY: ErrorCode.STOP_ONLY,
}


#: socket -> (identity or None, verdict). Must not raise; deny on any doubt.
PeerCheck = Callable[[socket.socket], tuple[PeerIdentity | None, PeerVerdict]]
Handler = Callable[[Request, PeerContext], Response]


def make_peer_check(
    *,
    my_uid: int | None = None,
    manager_pid: int | None = None,
    spawned_pgids: Callable[[], frozenset[int]] = frozenset,
    table: Callable[[], dict[int, peercheck.ProcRow]] = peercheck.process_table,
) -> PeerCheck:
    """The default check: peer identity, one ``ps`` snapshot, then check_human_peer.

    ``spawned_pgids`` returns the process groups the manager started (workers,
    judges, commander); it is called per connection so it stays current.
    """

    def check(conn: socket.socket) -> tuple[PeerIdentity | None, PeerVerdict]:
        try:
            ident = peercheck.peer_identity(conn)
        except OSError as e:
            return None, PeerVerdict(PeerLevel.DENY, (f"peer_identity_unavailable:{e}",))
        try:
            snapshot = table()
            pgids = frozenset(spawned_pgids())
        except Exception as e:  # ProcessTableError or a failing callback: fail closed
            return ident, PeerVerdict(PeerLevel.DENY, (f"process_table_unavailable:{type(e).__name__}",))
        verdict = peercheck.check_human_peer(
            ident,
            table=snapshot,
            my_uid=os.getuid() if my_uid is None else my_uid,
            manager_spawned_pgids=pgids,
            manager_pid=manager_pid,
        )
        return ident, verdict

    return check


# --------------------------------------------------------------------------- socket file


def prepare_socket_dir(path: Path) -> None:
    """Create the socket's directory (0700) and refuse one that is not private to us."""
    parent = path.parent
    parent.mkdir(mode=DIR_MODE, parents=True, exist_ok=True)
    st = os.lstat(parent)
    if not stat.S_ISDIR(st.st_mode):
        raise PermissionError(f"socket directory is not a directory: {parent}")
    if st.st_uid != os.getuid():
        raise PermissionError(f"socket directory is owned by another user: {parent}")
    if stat.S_IMODE(st.st_mode) & 0o077:
        # P1a-DEFAULT: refuse rather than tighten; someone loosened it on purpose or by mistake.
        raise PermissionError(f"socket directory must be mode 0700: {parent}")


def remove_stale_socket(path: Path) -> None:
    """Remove a leftover socket file, but only a socket we own that nobody listens on."""
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        return
    if not stat.S_ISSOCK(st.st_mode):
        raise PermissionError(f"refusing to remove a non-socket at {path}")
    if st.st_uid != os.getuid():
        raise PermissionError(f"refusing to remove a socket of another user at {path}")
    probe = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    probe.settimeout(1.0)
    try:
        probe.connect(str(path))
    except (ConnectionRefusedError, FileNotFoundError):
        live = False
    except OSError:
        live = True  # e.g. a timeout: someone may be there; do not take the path
    else:
        live = True
    finally:
        probe.close()
    if live:
        raise RuntimeError(f"another process is listening on {path}")
    os.unlink(path)


# --------------------------------------------------------------------------- server


class HumanServer:
    """Accept loop in one thread, one thread per connection (bounded).

    ``identity`` None means ops that need interpretation H are refused with
    IDENTITY_UNAVAILABLE. ``tty_of_pid`` maps the peer pid to its terminal device
    path (default: ``ps -o tty= -p <pid>``). ``on_refusal`` gets each refused or
    limited request (rate-limited, see :data:`REFUSAL_EVENT_INTERVAL_S`) on the
    connection thread; it must not touch the DB there (the manager posts it to its
    main thread) and its errors are ignored. ``clock`` is monotonic seconds.
    """

    def __init__(
        self,
        sock_path: str | os.PathLike[str],
        handler: Handler,
        *,
        peer_check: PeerCheck | None = None,
        identity: IdentityGate | None = None,
        tty_of_pid: Callable[[int], str | None] = identity_mod.tty_of_pid,
        read_timeout: float = READ_TIMEOUT_S,
        max_connections: int = MAX_CONNECTIONS,
        on_refusal: Callable[[Refusal], None] | None = None,
        clock: Callable[[], float] = time.monotonic,
    ) -> None:
        self.path = check_socket_path(sock_path)
        self._handler = handler
        self._peer_check = peer_check or make_peer_check()
        self._identity = identity
        self._tty_of_pid = tty_of_pid
        self._on_refusal = on_refusal
        self._clock = clock
        self._refusals: dict[tuple[str, str | None, str | None], float] = {}
        self._refusal_lock = threading.Lock()
        self._read_timeout = float(read_timeout)
        self._slots = threading.BoundedSemaphore(max_connections)
        self._sock: socket.socket | None = None
        self._inode: tuple[int, int] | None = None
        self._stop = threading.Event()
        self._accept_thread: threading.Thread | None = None
        self._lock = threading.Lock()
        self._conns: dict[socket.socket, threading.Thread] = {}
        self._wake: tuple[int, int] | None = None  # self-pipe that ends the accept wait

    # -- lifecycle

    def start(self) -> None:
        if self._sock is not None:
            raise RuntimeError("server already started")
        prepare_socket_dir(self.path)
        remove_stale_socket(self.path)
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            # 0o077 only drops group/other bits, so a directory another thread
            # creates meanwhile keeps its owner bits; the chmod below sets 0600.
            old = os.umask(0o077)
            try:
                sock.bind(str(self.path))
            finally:
                os.umask(old)
            os.chmod(self.path, SOCKET_MODE)
            st = os.lstat(self.path)
            if (
                not stat.S_ISSOCK(st.st_mode)
                or st.st_uid != os.getuid()
                or stat.S_IMODE(st.st_mode) != SOCKET_MODE
            ):
                raise PermissionError(f"socket did not come out private: {self.path}")
            self._inode = (st.st_dev, st.st_ino)
            sock.listen(MAX_CONNECTIONS)
            sock.settimeout(1.0)  # accept() only runs after select() said a peer is waiting
        except BaseException:
            sock.close()
            self._unlink_own()
            raise
        self._sock = sock
        self._wake = os.pipe()
        self._stop.clear()
        self._accept_thread = threading.Thread(
            target=self._accept_loop, name="orch-human-accept", daemon=True
        )
        self._accept_thread.start()

    def close(self, timeout: float = 5.0) -> None:
        """Stop accepting, end open connections, remove our socket file."""
        self._stop.set()
        sock, self._sock = self._sock, None
        wake, self._wake = self._wake, None
        if wake is not None:
            os.write(wake[1], b"x")
        if self._accept_thread is not None:
            self._accept_thread.join(timeout)
            self._accept_thread = None
        if sock is not None:
            sock.close()
        if wake is not None:
            os.close(wake[0])
            os.close(wake[1])
        with self._lock:
            conns = list(self._conns.items())
        for conn, _ in conns:
            try:
                conn.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
        for _, t in conns:
            t.join(timeout)
        self._unlink_own()

    def __enter__(self) -> HumanServer:
        self.start()
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    @property
    def running(self) -> bool:
        return self._sock is not None and not self._stop.is_set()

    def _unlink_own(self) -> None:
        try:
            st = os.lstat(self.path)
        except FileNotFoundError:
            return
        if self._inode is not None and (st.st_dev, st.st_ino) == self._inode:
            try:
                os.unlink(self.path)
            except FileNotFoundError:
                pass
        self._inode = None

    # -- connections

    def _accept_loop(self) -> None:
        sock, wake = self._sock, self._wake
        if sock is None or wake is None:
            return
        while not self._stop.is_set():
            try:
                ready, _, _ = select.select([sock, wake[0]], [], [])
            except (OSError, ValueError):
                return  # closed under us
            if wake[0] in ready or self._stop.is_set():
                return
            try:
                conn, _ = sock.accept()
            except OSError:  # the peer went away between select and accept, or a timeout
                continue
            if not self._slots.acquire(blocking=False):
                self._send_and_close(conn, fail(_UNKNOWN_ID, ErrorCode.BUSY, _MSG_BUSY))
                continue
            t = threading.Thread(target=self._serve, args=(conn,), name="orch-human-conn", daemon=True)
            with self._lock:
                self._conns[conn] = t
            t.start()

    def _send_and_close(self, conn: socket.socket, resp: Response) -> None:
        try:
            conn.settimeout(1.0)
            conn.sendall(encode_response(resp))
        except OSError:
            pass
        finally:
            conn.close()

    def _context(self, conn: socket.socket) -> PeerContext:
        try:
            ident, verdict = self._peer_check(conn)
        except Exception as e:  # a peer check must not raise; deny if it does
            return PeerContext(None, None, PeerLevel.DENY, (f"peer_check_failed:{type(e).__name__}",))
        return PeerContext(
            pid=None if ident is None else ident.pid,
            uid=None if ident is None else ident.uid,
            level=verdict.level,
            reasons=verdict.reasons,
            agent=_safe_name(verdict.agent),
        )

    def _serve(self, conn: socket.socket) -> None:
        try:
            conn.settimeout(self._read_timeout)
            ctx = self._context(conn)
            if ctx.level is PeerLevel.DENY:
                conn.settimeout(min(self._read_timeout, DENY_READ_TIMEOUT_S))
            buf = bytearray()
            while not self._stop.is_set():
                try:
                    line = _read_line(conn, buf)
                except ProtocolError as e:
                    _send(conn, fail(_UNKNOWN_ID, e.code, e.message_ko))
                    return
                if line is None:
                    return
                resp = self.handle_line(line, ctx)
                if not _send(conn, resp) or ctx.level is PeerLevel.DENY:
                    return
        except OSError:
            return  # timeout, reset, or shutdown by close()
        finally:
            try:
                conn.close()
            finally:
                with self._lock:
                    self._conns.pop(conn, None)
                self._slots.release()

    # -- requests (no socket needed: tests call these directly)

    def handle_line(self, line: bytes, ctx: PeerContext) -> Response:
        try:
            req = decode_request(line)
        except ProtocolError as e:
            if ctx.level is PeerLevel.DENY:
                return self._refuse(_UNKNOWN_ID, None, ctx)
            return fail(_UNKNOWN_ID, e.code, e.message_ko)
        if ctx.level is PeerLevel.DENY:
            return self._refuse(_UNKNOWN_ID, req.op, ctx)
        return self.dispatch(req, ctx)

    def dispatch(self, req: Request, ctx: PeerContext) -> Response:
        if not _allowed(ctx.level, req.op):
            return self._refuse(req.id, req.op, ctx)
        ctx = replace(ctx, identity_verified=False, tty_path=None)
        if req.op in ALWAYS_IDENTITY_OPS or (req.confirm is not None and req.op in CONDITIONAL_IDENTITY_OPS):
            if req.confirm is None:
                return self._challenge(req, ctx)
            verified = self._verify(req, ctx)
            if isinstance(verified, Response):
                return verified
            return self._call(req, replace(ctx, identity_verified=True, tty_path=verified))
        resp = self._call(req, ctx)
        if (
            req.op in CONDITIONAL_IDENTITY_OPS
            and not resp.ok
            and resp.error is not None
            and resp.error.code == ErrorCode.IDENTITY_REQUIRED
        ):
            return self._challenge(req, ctx)
        if ctx.level is PeerLevel.STOP_ONLY and resp.ok and req.op in (Op.STATUS, Op.TOP):
            # P1a-DEFAULT: the board says up front why the other keys will be refused.
            note = refusal_ko(ctx.level, ctx.reasons, ctx.agent)
            resp = replace(resp, result={**(resp.result or {}), LIMIT_NOTE_KEY: note})
        return resp

    # -- refusals

    def _refuse(self, req_id: str, op: Op | None, ctx: PeerContext) -> Response:
        """The answer to an op the peer's level does not allow, with the reason; noted once."""
        self._note_refusal(ctx, op)
        code = _REFUSAL_CODES.get(ctx.level, ErrorCode.DENIED)
        return fail(req_id, code, refusal_ko(ctx.level, ctx.reasons, ctx.agent))

    def _note_refusal(self, ctx: PeerContext, op: Op | None) -> None:
        if self._on_refusal is None:
            return
        rec = Refusal(
            reason=primary_reason(ctx.level, ctx.reasons) or ctx.level.value,
            level=ctx.level,
            op=None if op is None else op.value,
            name=ctx.agent,
        )
        key = (rec.reason, rec.op, rec.name)
        now = self._clock()
        with self._refusal_lock:
            last = self._refusals.get(key)
            if last is not None and now - last < REFUSAL_EVENT_INTERVAL_S:
                return
            if len(self._refusals) >= _REFUSAL_KEYS_MAX:
                for k in [k for k, t in self._refusals.items() if now - t >= REFUSAL_EVENT_INTERVAL_S]:
                    del self._refusals[k]
                if len(self._refusals) >= _REFUSAL_KEYS_MAX:
                    return  # P1a-DEFAULT: too many distinct refusals at once; drop, do not grow
            self._refusals[key] = now
        try:
            self._on_refusal(rec)
        except Exception:  # recording must never break the answer to the peer
            pass

    def _tty(self, ctx: PeerContext) -> str | None:
        if ctx.pid is None:
            return None
        try:
            return self._tty_of_pid(ctx.pid)
        except Exception:  # an injected lookup failing means no terminal
            return None

    def _challenge(self, req: Request, ctx: PeerContext) -> Response:
        if self._identity is None:
            return fail(req.id, ErrorCode.IDENTITY_UNAVAILABLE, _MSG_NO_IDENTITY)
        tty = self._tty(ctx)
        if tty is None:
            return fail(req.id, ErrorCode.NO_TTY, _MSG_NO_TTY)
        try:
            ch = self._identity.issue(req.op, req.args, tty)
        except IdentityError as e:
            return fail(req.id, e.code, e.message_ko)
        return challenge_response(req.id, ch)

    def _verify(self, req: Request, ctx: PeerContext) -> str | Response:
        """The terminal path on success, else the error response."""
        assert req.confirm is not None
        if self._identity is None:
            return fail(req.id, ErrorCode.IDENTITY_UNAVAILABLE, _MSG_NO_IDENTITY)
        tty = self._tty(ctx)
        if tty is None:
            return fail(req.id, ErrorCode.NO_TTY, _MSG_NO_TTY)
        try:
            self._identity.verify(req.confirm.challenge_id, req.confirm.code, req.op, req.args, tty_path=tty)
        except IdentityError as e:
            return fail(req.id, e.code, e.message_ko)
        return tty

    def _call(self, req: Request, ctx: PeerContext) -> Response:
        try:
            resp = self._handler(req, ctx)
        except Exception:
            # P1a-DEFAULT: the exception text is not sent (it may quote paths or worker
            # output); the manager logs it on its side.
            return fail(req.id, ErrorCode.INTERNAL, _MSG_INTERNAL)
        if not isinstance(resp, Response) or resp.challenge is not None:
            return fail(req.id, ErrorCode.INTERNAL, _MSG_INTERNAL)
        resp = replace(resp, id=req.id)
        try:
            encode_response(resp)
        except ProtocolError as e:
            return fail(req.id, e.code, "응답이 너무 큽니다")
        except (TypeError, ValueError):  # not JSON-serializable
            return fail(req.id, ErrorCode.INTERNAL, _MSG_INTERNAL)
        return resp


def _read_line(conn: socket.socket, buf: bytearray) -> bytes | None:
    """Next ``\\n``-terminated line, None at EOF. A line over the cap raises TOO_LARGE."""
    while True:
        i = buf.find(b"\n")
        if i >= 0:
            if i + 1 > MAX_MESSAGE_BYTES:
                raise ProtocolError(ErrorCode.TOO_LARGE, "메시지가 너무 큽니다")
            line = bytes(buf[: i + 1])
            del buf[: i + 1]
            return line
        if len(buf) >= MAX_MESSAGE_BYTES:
            raise ProtocolError(ErrorCode.TOO_LARGE, "메시지가 너무 큽니다")
        chunk = conn.recv(65536)
        if not chunk:
            return None
        buf += chunk


def _send(conn: socket.socket, resp: Response) -> bool:
    try:
        data = encode_response(resp)
    except (ProtocolError, TypeError, ValueError):
        data = encode_response(fail(resp.id, ErrorCode.INTERNAL, _MSG_INTERNAL))
    try:
        conn.sendall(data)
    except OSError:
        return False
    return True
