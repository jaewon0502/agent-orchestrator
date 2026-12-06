"""What the CLI talks to: the manager over the human socket, the DB read-only (DESIGN §2.1, §2.2).

The manager is the only writer. The CLI sends every change as a protocol op and
reads the DB only through ``open_db(readonly=True)``: for the board when the
manager does not answer, and for the DB values shown on confirmation screens
and choice lists (§18.1 "DB에서 읽은 대상·범위").

``request_stop`` is the one stop path for `orch stop` and the home screen ``s``:
a short timeout, and for a full stop that does not reach the manager, the
stop-request file of §11.2 (:func:`write_stop_request`). A manager that answers
"not from this terminal" (the peer check, §2.1) was reached: that reason is
shown and no stop-request file is left (owner decision 2, 2026-12-06). Before
leaving the file on its own, the CLI checks its own ancestry the same way: under
an agent CLI it leaves no file either (:func:`own_agent_cli`).
"""

from __future__ import annotations

import contextlib
import json
import os
import sqlite3
import stat
from collections.abc import Callable, Iterator, Mapping
from dataclasses import dataclass
from typing import Any, Protocol

from orch import ids, peercheck
from orch.human.client import HumanError, ManagerUnavailable, PeerRefused
from orch.human.protocol import (
    LIMIT_NOTE_KEY,
    READONLY_OPS,
    STOP_ONLY_OPS,
    ErrorCode,
    Op,
    describe_ko,
    validate_args,
)
from orch.human.render import TopView, load_top_view
from orch.human.server import SocketPathTooLong, check_socket_path, refusal_ko
from orch.paths import Paths
from orch.store.db import Connection, open_db

from .fmt import clean_line, result_ko

__all__ = [
    "EXIT_FAILED",
    "EXIT_OK",
    "EXIT_UNAVAILABLE",
    "EXIT_USAGE",
    "STOP_TIMEOUT_S",
    "VIEW_TIMEOUT_S",
    "Backend",
    "ClientLike",
    "StopFileError",
    "StopOutcome",
    "ViewState",
    "own_agent_cli",
    "write_stop_request",
]

EXIT_OK = 0
EXIT_FAILED = 1
EXIT_USAGE = 2
EXIT_UNAVAILABLE = 3

#: P1a-DEFAULT: `orch stop` gives up on the manager after this long (§11.2 "몇 초").
STOP_TIMEOUT_S = 3.0
#: P1a-DEFAULT: the 2 s board refresh waits at most this long before reading the DB.
VIEW_TIMEOUT_S = 1.5
#: P1a-DEFAULT: every other op (HumanClient default).
CALL_TIMEOUT_S = 5.0
STOP_FILE_MODE = 0o600

_NOTE_DOWN = "관리 프로그램이 답하지 않습니다. DB에서 읽은 값이라 일부는 n/a입니다"
_NOTE_BAD = "관리 프로그램 응답을 읽지 못했습니다. DB에서 읽은 값입니다"
_NOTE_NONE = "상태를 읽을 수 없습니다. 아직 설정하지 않았거나 DB가 없습니다"
#: What a terminal may still call after the manager refused its board, by error code.
_REFUSED_ALLOWS: dict[str, frozenset[Op]] = {
    ErrorCode.READONLY.value: READONLY_OPS,
    ErrorCode.STOP_ONLY.value: STOP_ONLY_OPS,
}


class ClientLike(Protocol):
    def call(self, op: Op | str, args: Mapping[str, Any] | None = None) -> dict[str, Any]: ...


#: timeout seconds -> a client. The home screen builds HumanClient(sock, tty=term, timeout=t).
ClientFactory = Callable[[float], ClientLike]


class StopFileError(Exception):
    def __init__(self, message_ko: str) -> None:
        super().__init__(message_ko)
        self.message_ko = message_ko


@dataclass(frozen=True, slots=True)
class ViewState:
    view: TopView | None
    #: True: the manager answered, with its board or with a refusal (the board then
    #: comes from the DB and ``note_ko`` says why).
    live: bool
    note_ko: str | None = None
    #: The ops the manager said this terminal may call (owner decision 2): None when it
    #: named no limit. A screen asks for nothing before an op outside it; it shows
    #: ``limit_ko`` (the manager's reason) instead.
    allowed_ops: frozenset[Op] | None = None
    limit_ko: str | None = None


@dataclass(frozen=True, slots=True)
class StopOutcome:
    ok: bool
    code: int  # exit code
    message_ko: str
    stop_file: str | None = None  # "written" | "kept" when the §11.2 file path was taken


# --------------------------------------------------------------------------- stop-request file


def write_stop_request(paths: Paths, *, now: float) -> str:
    """Leave ``paths.stop_request`` for the manager (§11.2). Returns "written" or "kept".

    Created 0600 with O_EXCL|O_NOFOLLOW; an existing regular file is kept as it is
    (one pending request is enough). A symlink or anything that is not a regular file
    at that path is refused with StopFileError. The body is informational only.
    """
    path = paths.stop_request
    try:
        os.makedirs(paths.state_root, mode=0o700, exist_ok=True)
    except OSError as e:
        raise StopFileError(f"상태 폴더를 만들지 못했습니다 ({e.strerror})") from None
    # P1a-DEFAULT: the body is informational ({"v", "scope", "requested_at"}); the manager
    # acts on the file's existence, so an empty or garbled file still means "stop all".
    body = (json.dumps({"v": 1, "scope": "all", "requested_at": float(now)}) + "\n").encode("utf-8")
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | getattr(os, "O_CLOEXEC", 0)
    try:
        fd = os.open(path, flags, STOP_FILE_MODE)
    except FileExistsError:
        try:
            st = os.lstat(path)
        except FileNotFoundError:  # removed in between: try once more
            return write_stop_request(paths, now=now)
        if stat.S_ISLNK(st.st_mode):
            raise StopFileError("정지 요청 파일 자리에 심볼릭 링크가 있어 따라가지 않았습니다") from None
        if not stat.S_ISREG(st.st_mode):
            raise StopFileError("정지 요청 파일 자리에 일반 파일이 아닌 것이 있습니다") from None
        return "kept"
    except OSError as e:
        raise StopFileError(f"정지 요청 파일을 만들지 못했습니다 ({e.strerror})") from None
    try:
        os.fchmod(fd, STOP_FILE_MODE)
        view = memoryview(body)
        while view:
            n = os.write(fd, view)
            view = view[n:]
        os.fsync(fd)
    finally:
        os.close(fd)
    return "written"


def own_agent_cli(table: Callable[[], Mapping[int, peercheck.ProcRow]] | None = None) -> str | None:
    """The agent CLI this process runs under, else None (§2.1, owner decision 2).

    ``table`` gives the process table (default: one ``ps``). Raises what it raises
    (:class:`orch.peercheck.ProcessTableError`); the caller decides how to fail.
    """
    rows = table() if table is not None else peercheck.process_table()
    return peercheck.agent_cli_above(os.getpid(), rows)


# --------------------------------------------------------------------------- backend


class Backend:
    def __init__(
        self,
        paths: Paths,
        client_factory: ClientFactory,
        *,
        clock: Callable[[], float],
        own_agent: Callable[[], str | None] | None = None,
    ) -> None:
        self.paths = paths
        self._factory = client_factory
        self.clock = clock
        #: The agent CLI above this process, checked before a stop-request file is left
        #: without the manager (:meth:`_unreached`). Default: :func:`own_agent_cli`.
        self._own_agent = own_agent if own_agent is not None else own_agent_cli

    # -- socket
    def call(
        self, op: Op | str, args: Mapping[str, Any] | None = None, *, timeout: float = CALL_TIMEOUT_S
    ) -> dict[str, Any]:
        """One op; raises HumanError / ManagerUnavailable."""
        return self._factory(timeout).call(op, args)

    # -- DB, read-only
    @contextlib.contextmanager
    def ro(self) -> Iterator[Connection | None]:
        """A read-only connection, or None when there is no readable DB."""
        try:
            conn = open_db(self.paths.db, readonly=True)
        except (OSError, sqlite3.Error):
            yield None
            return
        try:
            yield conn
        finally:
            conn.close()

    def db_view(self) -> TopView | None:
        with self.ro() as conn:
            if conn is None:
                return None
            try:
                # Values only the manager knows stay unknown (gray n/a, §18).
                return load_top_view(
                    conn, now=self.clock(), unapplied_control=None, judge_waiting=None, agy_model_missing=None
                )
            except sqlite3.Error:
                return None

    def view(self, op: Op = Op.TOP) -> ViewState:
        """The board from the manager (op top/status), else from the DB.

        A terminal the manager limits gets its board with the limit as ``note_ko``; one
        it refuses gets the DB board with the refusal reason instead of the generic note.
        Either way ``allowed_ops`` and ``limit_ko`` say what is left and why (stop_only:
        status, board and stop; a refused board: per refusal code, denied leaves nothing).
        """
        refused: str | None = None
        allowed: frozenset[Op] = frozenset()
        try:
            res = self.call(op, timeout=VIEW_TIMEOUT_S)
            view = res.get("view")
            if isinstance(view, Mapping):
                limit = res.get(LIMIT_NOTE_KEY)
                if isinstance(limit, str) and limit.strip():
                    # Only a stop_only terminal gets this note with its board.
                    note = clean_line(limit, 300)
                    return ViewState(TopView.from_dict(view), True, note, STOP_ONLY_OPS, note)
                return ViewState(TopView.from_dict(view), True)
            note = _NOTE_BAD
        except ManagerUnavailable:
            note = _NOTE_DOWN
            try:
                check_socket_path(self.paths.human_socket)
            except SocketPathTooLong as e:  # no manager can listen there: say why
                note = f"{e.message_ko} DB에서 읽은 값이라 일부는 n/a입니다"
        except PeerRefused as e:
            refused = clean_line(e.message_ko, 300).rstrip(". ")
            allowed = _REFUSED_ALLOWS.get(e.code, frozenset())
            note = f"{refused}. DB에서 읽은 값이라 일부는 n/a입니다"
        except (HumanError, TypeError, ValueError, KeyError):
            note = _NOTE_BAD
        v = self.db_view()
        if refused is not None:
            # P1a-DEFAULT: a refusal is an answer (live), so the screen does not offer to
            # start a manager that is already running.
            return ViewState(v, True, note if v is not None else refused, allowed, refused)
        return ViewState(v, False, note if v is not None else _NOTE_NONE)

    # -- stop (§11.2)
    def request_stop(self, scope: str = "all", target: str | None = None) -> StopOutcome:
        args: dict[str, Any] = {"scope": scope}
        if target is not None:
            args["target"] = target
        args = validate_args(Op.STOP, args)  # ProtocolError for a bad target: caller's usage error
        label = describe_ko(Op.STOP, args)
        try:
            res = self.call(Op.STOP, args, timeout=STOP_TIMEOUT_S)
        except ManagerUnavailable:
            return self._unreached(args, label)
        except PeerRefused as e:
            # The manager answered that this terminal may not stop (an agent CLI above it,
            # §2.1): show why and leave no stop-request file, or the refusal would not hold.
            return StopOutcome(False, EXIT_FAILED, clean_line(e.message_ko, 300))
        except HumanError as e:
            # P1a-DEFAULT: a busy or failing manager may not have stopped; a full stop then
            # also leaves the file (stopping twice is harmless, missing a stop is not).
            if args["scope"] == "all" and e.code in (ErrorCode.BUSY.value, ErrorCode.INTERNAL.value):
                return self._unreached(args, label)
            return StopOutcome(False, EXIT_FAILED, clean_line(e.message_ko, 300))
        return StopOutcome(True, EXIT_OK, result_ko(Op.STOP, args, res))

    def _unreached(self, args: Mapping[str, Any], label: str) -> StopOutcome:
        if args["scope"] != "all":
            return StopOutcome(
                False,
                EXIT_UNAVAILABLE,
                f"관리 프로그램이 답하지 않아 {label}를 하지 못했습니다. "
                "관리 프로그램을 띄운 뒤 다시 하세요.",
            )
        # The manager would refuse a stop from under an agent CLI (§2.1), so the file, which
        # it applies unchecked on its next tick, is not left from there either.
        try:
            agent = self._own_agent()
        except Exception:
            # P1a-DEFAULT: a self-check that cannot run (ps failed) still leaves the file:
            # missing a stop is worse than an unchecked one.
            agent = None
        if agent is not None:
            reason = f"agent_cli_ancestor:pid={os.getpid()},name={agent}"
            return StopOutcome(False, EXIT_FAILED, refusal_ko(peercheck.PeerLevel.DENY, (reason,), agent))
        try:
            state = write_stop_request(self.paths, now=self.clock())
        except StopFileError as e:
            return StopOutcome(
                False,
                EXIT_UNAVAILABLE,
                "관리 프로그램이 답하지 않아 정지하지 못했고, 정지 요청 파일도 남기지 못했습니다: "
                + e.message_ko,
            )
        if state == "written":
            msg = (
                "관리 프로그램이 답하지 않아 바로 정지하지 못했습니다. 정지 요청 파일을 남겼으니 "
                "관리 프로그램이 뜨면 먼저 전체 정지를 합니다. 이미 돌던 작업자는 각자 마감에 끝납니다."
            )
        else:
            msg = (
                "관리 프로그램이 답하지 않아 바로 정지하지 못했습니다. 정지 요청 파일이 이미 있어 "
                "그대로 두었습니다. 관리 프로그램이 뜨면 먼저 전체 정지를 합니다."
            )
        return StopOutcome(False, EXIT_UNAVAILABLE, msg, stop_file=state)

    # -- ids that exist now (wordtable known_ids)
    def known_ids(self, view: TopView | None) -> set[str] | None:
        """Ids and offering ids that exist now, from the board and the DB.

        P1a-DEFAULT: None (no existence check in the word table) when neither is readable.
        """
        out: set[str] = set()
        if view is not None:
            out.update(d.target_id for d in view.decisions)
            out.update(s.target for s in view.stops if s.target)
            out.update(view.goals_needing_cards)
            for a in view.attempts:
                out.update((a.attempt_id, a.card_id, a.offering_id))
            out.update(o.offering_id for o in view.offerings_off)
        with self.ro() as conn:
            if conn is None:
                return out or None
            try:
                for table in ("goals", "cards", "lineages", "offerings"):
                    out.update(r[0] for r in conn.execute(f"SELECT id FROM {table}"))
                out.update(r[0] for r in conn.execute("SELECT id FROM attempts WHERE ended_at IS NULL"))
            except sqlite3.Error:
                return out or None
        return out


def is_attempt_id(text: str) -> bool:
    return ids.is_id(text, ids.Kind.ATTEMPT)
