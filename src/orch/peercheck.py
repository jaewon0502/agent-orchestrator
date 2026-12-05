"""Checks on the process at the other end of a manager Unix socket (DESIGN §2.1).

Three sockets (human, commander, worker) live in separate 0600 directories.
This module answers two questions about a connected peer:

* who it is: pid, effective uid and, on macOS, the audit-token pid version
  (``LOCAL_PEERTOKEN``), or on Linux ``SO_PEERCRED``;
* where it sits in the process tree: one ``ps`` snapshot, the peer's
  ancestry, and whether an agent CLI or a manager-spawned process group is
  above it.

Every check here is an aid. A process can escape its ancestry by double-forking
(reparenting to pid 1), so high-impact commands still need the interpretation H
identity check (§0 H, §11, §18.1). Every failure to read the peer fails closed.
"""

from __future__ import annotations

import os
import re
import socket
import struct
import subprocess
import sys
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from enum import StrEnum
from typing import Any

__all__ = [
    "AGENT_CLI_NAMES",
    "PS_ARGV",
    "AuditToken",
    "PeerCheckError",
    "PeerIdentity",
    "PeerLevel",
    "PeerVerdict",
    "ProcRow",
    "ProcessTableError",
    "agent_cli_name",
    "ancestry",
    "check_commander_peer",
    "check_human_peer",
    "is_agent_cli",
    "parse_ps",
    "peer_audit_token",
    "peer_cred_linux",
    "peer_identity",
    "peer_pid",
    "peer_uid",
    "process_table",
    "same_process",
]


class PeerCheckError(OSError):
    """The peer's identity could not be read or was inconsistent. Callers deny."""


class ProcessTableError(RuntimeError):
    """``ps`` failed, timed out or printed nothing usable. Callers deny (fail closed)."""


# --- peer identity ------------------------------------------------------------

# macOS <sys/un.h>: socket options at level SOL_LOCAL on AF_UNIX sockets.
SOL_LOCAL = 0
LOCAL_PEERCRED = getattr(socket, "LOCAL_PEERCRED", 0x001)  # struct xucred
LOCAL_PEERPID = 0x002  # pid_t
LOCAL_PEERTOKEN = 0x006  # audit_token_t
XUCRED_VERSION = 0
# struct xucred { u_int cr_version; uid_t cr_uid; short cr_ngroups; gid_t cr_groups[16]; }
_XUCRED_SIZE = 76
_AUDIT_TOKEN_SIZE = 32  # audit_token_t { unsigned int val[8]; }
_UCRED = struct.Struct("=iII")  # Linux struct ucred { pid_t pid; uid_t uid; gid_t gid; }


@dataclass(frozen=True, slots=True)
class AuditToken:
    """macOS ``audit_token_t``, fields in ``val[0..7]`` order (libbsm ``audit_token_to_au32``)."""

    auid: int
    euid: int
    egid: int
    ruid: int
    rgid: int
    pid: int
    asid: int
    pidversion: int


@dataclass(frozen=True, slots=True)
class PeerIdentity:
    """Connect-time identity of a socket peer. ``uid`` is the effective uid."""

    pid: int
    uid: int
    #: macOS ``p_idversion``; changes when a pid is reused. None on Linux.
    pidversion: int | None = None


def _require_unix(sock: socket.socket) -> None:
    if sock.family != socket.AF_UNIX:
        raise PeerCheckError(f"not an AF_UNIX socket: family={sock.family!r}")


def _require_darwin(what: str) -> None:
    if sys.platform != "darwin":
        raise PeerCheckError(f"{what} is macOS only (platform={sys.platform})")


def peer_audit_token(sock: socket.socket) -> AuditToken:
    """Peer audit token via ``getsockopt(SOL_LOCAL, LOCAL_PEERTOKEN)`` (macOS, §2.1)."""
    _require_darwin("LOCAL_PEERTOKEN")
    _require_unix(sock)
    raw = sock.getsockopt(SOL_LOCAL, LOCAL_PEERTOKEN, _AUDIT_TOKEN_SIZE)
    if len(raw) != _AUDIT_TOKEN_SIZE:
        raise PeerCheckError(f"LOCAL_PEERTOKEN returned {len(raw)} bytes, want {_AUDIT_TOKEN_SIZE}")
    return AuditToken(*struct.unpack("=8I", raw))


def peer_uid(sock: socket.socket) -> int:
    """Peer effective uid via ``LOCAL_PEERCRED`` (``struct xucred``, macOS). Cross-check only."""
    _require_darwin("LOCAL_PEERCRED")
    _require_unix(sock)
    raw = sock.getsockopt(SOL_LOCAL, LOCAL_PEERCRED, _XUCRED_SIZE)
    if len(raw) < 8:
        raise PeerCheckError(f"LOCAL_PEERCRED returned {len(raw)} bytes")
    version, uid = struct.unpack_from("=II", raw)
    if version != XUCRED_VERSION:
        raise PeerCheckError(f"unexpected xucred version {version}")
    return uid


def peer_cred_linux(sock: socket.socket) -> tuple[int, int, int]:
    """``(pid, uid, gid)`` via ``SO_PEERCRED`` (Linux). uid and gid are effective ids."""
    if not sys.platform.startswith("linux"):
        raise PeerCheckError(f"SO_PEERCRED is Linux only (platform={sys.platform})")
    _require_unix(sock)
    raw = sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, _UCRED.size)
    if len(raw) != _UCRED.size:
        raise PeerCheckError(f"SO_PEERCRED returned {len(raw)} bytes, want {_UCRED.size}")
    return _UCRED.unpack(raw)


def peer_pid(sock: socket.socket) -> int:
    """Peer pid: ``LOCAL_PEERPID`` on macOS, ``SO_PEERCRED`` on Linux."""
    if sys.platform == "darwin":
        _require_unix(sock)
        return sock.getsockopt(SOL_LOCAL, LOCAL_PEERPID)
    return peer_cred_linux(sock)[0]


def peer_identity(sock: socket.socket) -> PeerIdentity:
    """Who connected (§2.1). macOS cross-checks the audit token against PEERPID and PEERCRED."""
    if sys.platform == "darwin":
        token = peer_audit_token(sock)
        pid = peer_pid(sock)
        uid = peer_uid(sock)
        if pid != token.pid or uid != token.euid:
            raise PeerCheckError(
                f"peer credentials disagree: token pid={token.pid} euid={token.euid}, "
                f"PEERPID={pid}, PEERCRED uid={uid}"
            )
        if token.pid <= 0:
            raise PeerCheckError(f"bad peer pid {token.pid}")
        return PeerIdentity(pid=token.pid, uid=token.euid, pidversion=token.pidversion)
    if sys.platform.startswith("linux"):
        pid, uid, _gid = peer_cred_linux(sock)
        if pid <= 0:
            raise PeerCheckError(f"bad peer pid {pid}")
        return PeerIdentity(pid=pid, uid=uid, pidversion=None)
    raise PeerCheckError(f"unsupported platform {sys.platform}")


def same_process(a: AuditToken | PeerIdentity, b: AuditToken | PeerIdentity) -> bool:
    """True when ``a`` and ``b`` name the same process, not just the same pid.

    macOS compares ``pidversion`` too, so a reused pid does not match (§16.9 lease
    checks). When neither side has a pid version (Linux) only the pid is compared,
    which does not resist reuse. A mix of known and unknown versions is False.
    """
    if a.pid != b.pid:
        return False
    va, vb = a.pidversion, b.pidversion
    if va is None and vb is None:
        return True
    return va is not None and va == vb


# --- process table -------------------------------------------------------------

#: One ``ps`` call that works on macOS (BSD ps) and Linux (procps-ng).
#: ``ucomm`` is the kernel's short command name (macOS p_comm, 16 chars; Linux comm,
#: 15 chars) and may contain spaces, so ``pid`` is printed a second time after it as a
#: separator before ``args``. Empty headers suppress the header line.
#: P0-CONFIRM: run this exact argv on the remote Linux VM (procps-ng) and record the
#: output as a fixture; only the macOS form has been checked against a real ``ps``.
PS_ARGV = ("ps", "-A", "-ww", "-o", "pid=,ppid=,pgid=,tpgid=,uid=,tty=,ucomm=,pid=,args=")
#: Fixed PATH for ``ps`` so a planted ``ps`` earlier in the user's PATH is not run.
_PS_ENV = {"PATH": "/bin:/usr/bin", "LC_ALL": "C"}
_PS_TIMEOUT_S = 5.0
_NO_TTY = frozenset({"?", "??", "-", ""})
_HEAD_RE = re.compile(r"^\s*(\d+)\s+(\d+)\s+(\d+)\s+(-?\d+)\s+(\d+)\s+(\S+)\s(.*)$")


@dataclass(frozen=True, slots=True)
class ProcRow:
    pid: int
    ppid: int
    pgid: int
    uid: int  # effective uid
    tty: str | None  # controlling terminal, None when there is none
    comm: str  # kernel short name (``ucomm``)
    args: str  # full command line, may be rewritten by the process itself
    #: Foreground process group of the controlling terminal. None when unknown or no tty.
    tpgid: int | None = None


def parse_ps(text: str) -> dict[int, ProcRow]:
    """Parse output of :data:`PS_ARGV`. Lines that do not fit the format are skipped.

    Splits on ``\\n`` only (``ps`` escapes newlines in ``args``; ``str.splitlines``
    would also split on U+2028 and friends). A pid seen twice means a forged row
    got in, so it raises :class:`ProcessTableError` instead of picking one.
    """
    table: dict[int, ProcRow] = {}
    for line in text.split("\n"):
        m = _HEAD_RE.match(line)
        if not m:
            continue
        pid, ppid, pgid, tpgid, uid = (int(m[i]) for i in range(1, 6))
        if pid in table:
            raise ProcessTableError(f"pid {pid} appears twice in ps output")
        tty = None if m[6] in _NO_TTY else m[6]
        tail = re.match(rf"^(.*?)\s+{pid}(?:\s(.*))?$", m[7])
        if not tail:
            continue
        table[pid] = ProcRow(
            pid=pid,
            ppid=ppid,
            pgid=pgid,
            uid=uid,
            tty=tty,
            comm=tail[1].strip(),
            args=(tail[2] or "").strip(),
            # macOS prints 0 and Linux -1 when there is no controlling terminal.
            tpgid=tpgid if tty is not None and tpgid > 0 else None,
        )
    return table


def process_table(
    run: Callable[..., Any] = subprocess.run, *, timeout: float = _PS_TIMEOUT_S
) -> dict[int, ProcRow]:
    """Snapshot every process with one ``ps`` call (§2.1). Raises :class:`ProcessTableError`."""
    try:
        cp = run(
            list(PS_ARGV),
            stdin=subprocess.DEVNULL,
            capture_output=True,
            env=dict(_PS_ENV),
            timeout=timeout,
            check=False,
        )
    except subprocess.TimeoutExpired as e:
        raise ProcessTableError(f"ps timed out after {timeout}s") from e
    except OSError as e:
        raise ProcessTableError(f"ps could not run: {e}") from e
    if cp.returncode != 0:
        raise ProcessTableError(f"ps exited {cp.returncode}")
    out = cp.stdout
    text = out.decode("utf-8", "replace") if isinstance(out, bytes) else str(out or "")
    table = parse_ps(text)
    if not table:
        raise ProcessTableError("ps printed no parsable rows")
    return table


def ancestry(pid: int, table: Mapping[int, ProcRow]) -> list[ProcRow]:
    """``pid``'s own row, then its parent, and so on up to pid 1.

    Stops early at a pid missing from the table or at a cycle; an empty list means
    ``pid`` itself is missing. A chain that does not end at pid 1 (or a row with
    ppid 0) is cut, and :func:`check_human_peer` treats it as unverified.
    """
    chain: list[ProcRow] = []
    seen: set[int] = set()
    cur = pid
    while cur in table and cur not in seen:
        seen.add(cur)
        row = table[cur]
        chain.append(row)
        if row.pid <= 1:
            break
        cur = row.ppid
    return chain


def _reaches_root(chain: list[ProcRow]) -> bool:
    return bool(chain) and (chain[-1].pid <= 1 or chain[-1].ppid <= 0)


# --- agent CLI detection -------------------------------------------------------

#: Agent CLIs whose descendants may not use the human socket (§2.1).
#: P0-CONFIRM: record the process tree of a real claude 2.1.336 and agy 1.5.24 run and
#: check that tool subprocesses descend from the CLI. agy has a remote-control daemon
#: and a language server; tools run under a detached daemon would not show agy above them.
AGENT_CLI_NAMES = frozenset({"claude", "agy", "gemini", "codex", "opencode"})
#: npm packages of agent CLIs, matched anywhere in an interpreter's command line.
_AGENT_PACKAGE_MARKERS = (
    "@anthropic-ai/claude-code",
    "@google/gemini-cli",
    "@openai/codex",
    "opencode-ai",
)
_INTERPRETER_RE = re.compile(r"^(node|nodejs|bun|deno|python[0-9.]*|pypy[0-9.]*)$")
_SCRIPT_SUFFIX_RE = re.compile(r"\.(js|mjs|cjs|ts|mts|py|exe)$")
#: Interpreter options that take the next word as their value.
_OPTS_WITH_VALUE = frozenset({"-r", "--require", "--import", "--loader", "--experimental-loader", "-C"})
#: Interpreter options that run inline code, so there is no script path.
_INLINE_CODE_OPTS = frozenset({"-e", "--eval", "-p", "--print", "-c"})
_MAX_PATH_WORDS = 12


def _base(word: str) -> str:
    """Lower-case basename without a script suffix or a login-shell dash."""
    name = word.rstrip("/").rsplit("/", 1)[-1].lstrip("-").lower()
    return _SCRIPT_SUFFIX_RE.sub("", name)


def _path_candidates(words: list[str], start: int) -> list[str]:
    """``words[start]`` and, for an absolute path, its joins with following words.

    ``ps`` joins argv with spaces, so ``/Users/x/Application Support/.../claude``
    arrives split. A following word is taken as part of the same path only when it
    starts with neither ``-`` nor ``/``.
    """
    if start >= len(words):
        return []
    out = [words[start]]
    if not words[start].startswith(("/", "~", "./", "../")):
        return out
    for nxt in words[start + 1 : start + _MAX_PATH_WORDS]:
        if nxt.startswith(("-", "/")):
            break
        out.append(out[-1] + " " + nxt)
    return out


def _script_index(words: list[str]) -> int | None:
    """Index of an interpreter's script argument in ``words`` (``words[0]`` is the interpreter)."""
    i = 1
    if i < len(words) and _base(words[0]) in ("bun", "deno") and words[i] in ("run", "x"):
        i += 1
    while i < len(words):
        w = words[i]
        if w in _INLINE_CODE_OPTS:
            return None
        if w in _OPTS_WITH_VALUE:
            i += 2
            continue
        if w.startswith("-"):
            i += 1
            continue
        return i
    return None


def agent_cli_name(row: ProcRow) -> str | None:
    """The agent CLI name ``row`` matches, or None (§2.1).

    Matches, case-insensitively: the basename of ``comm``; the basename of the first
    ``args`` word (paths with spaces included); for node/bun/deno/python, the script
    path's basename or an agent npm package path. Case-insensitive on purpose: it also
    matches the Claude desktop app ("Claude"), whose terminal panel an agent can drive.
    A native claude install can show its version as ``comm`` (``.../versions/2.1.336``),
    so ``args`` is always checked as well.
    """
    names = AGENT_CLI_NAMES
    if _base(row.comm) in names:
        return _base(row.comm)
    words = row.args.split()
    for cand in _path_candidates(words, 0):
        if _base(cand) in names:
            return _base(cand)
    first = _base(words[0]) if words else ""
    if not (_INTERPRETER_RE.match(_base(row.comm)) or _INTERPRETER_RE.match(first)):
        return None
    # The script path is only located when args still starts with the interpreter;
    # a rewritten process title ("npm exec @anthropic-ai/claude-code") falls to markers.
    idx = _script_index(words) if _INTERPRETER_RE.match(first) else None
    if idx is not None:
        for cand in _path_candidates(words, idx):
            if _base(cand) in names:
                return _base(cand)
    lowered = row.args.lower()
    for marker in _AGENT_PACKAGE_MARKERS:
        if marker in lowered:
            return marker
    return None


def is_agent_cli(row: ProcRow) -> bool:
    """True when ``row`` is an agent CLI process (claude, agy, gemini, codex, opencode)."""
    return agent_cli_name(row) is not None


# --- verdicts -------------------------------------------------------------------


class PeerLevel(StrEnum):
    OPERATE = "operate"  # any command the socket offers (identity check H still applies)
    READONLY = "readonly"  # `orch status` summary only (§18.1, §19.3)
    DENY = "deny"


@dataclass(frozen=True, slots=True)
class PeerVerdict:
    level: PeerLevel
    reasons: tuple[str, ...] = ()

    @property
    def can_operate(self) -> bool:
        return self.level is PeerLevel.OPERATE


def _identity_of(peer: socket.socket | PeerIdentity) -> PeerIdentity:
    return peer if isinstance(peer, PeerIdentity) else peer_identity(peer)


def check_human_peer(
    peer: socket.socket | PeerIdentity,
    *,
    table: Mapping[int, ProcRow],
    my_uid: int,
    manager_spawned_pgids: frozenset[int] = frozenset(),
    manager_pid: int | None = None,
    require_foreground: bool = True,
) -> PeerVerdict:
    """Verdict for a connection on the human socket (§2.1, §18.1).

    deny: another uid; the peer or any ancestor is an agent CLI, sits in a
    manager-spawned process group, or is the manager itself (``manager_pid``,
    default this process); the identity cannot be read.
    readonly: no controlling terminal; not the terminal's foreground group
    (``require_foreground``); ancestry cut before pid 1. Only `orch status` then.
    operate: none of the above.

    This is an aid, not a gate. A process can reparent itself to pid 1 and drop
    every agent ancestor, so high-impact commands (resume, unhold, approve, policy
    apply, ...) still need the interpretation H identity check (§0 H, §11).
    Build ``table`` with :func:`process_table` right after accept; if that raises,
    deny (fail closed).
    """
    try:
        ident = _identity_of(peer)
    except OSError as e:
        return PeerVerdict(PeerLevel.DENY, (f"peer_identity_unavailable:{e}",))
    if manager_pid is None:
        manager_pid = os.getpid()

    deny: list[str] = []
    readonly: list[str] = []
    if ident.uid != my_uid:
        deny.append(f"uid_mismatch:peer={ident.uid},manager={my_uid}")
    row = table.get(ident.pid)
    if row is None:
        deny.append(f"peer_not_in_table:pid={ident.pid}")
        return PeerVerdict(PeerLevel.DENY, tuple(deny))
    if row.uid != ident.uid:
        # The pid now belongs to someone else: likely reused after the peer exited.
        deny.append(f"uid_changed:pid={row.pid},socket={ident.uid},ps={row.uid}")

    chain = ancestry(ident.pid, table)
    for r in chain:
        name = agent_cli_name(r)
        if name is not None:
            deny.append(f"agent_cli_ancestor:pid={r.pid},name={name}")
        if r.pgid in manager_spawned_pgids:
            deny.append(f"manager_spawned_pgid:pid={r.pid},pgid={r.pgid}")
        if r.pid == manager_pid:
            deny.append(f"manager_descendant:pid={r.pid}")
    if deny:
        return PeerVerdict(PeerLevel.DENY, tuple(deny))

    if row.tty is None:
        readonly.append("no_controlling_tty")
    elif require_foreground and row.tpgid is not None and row.tpgid != row.pgid:
        readonly.append(f"not_terminal_foreground:pgid={row.pgid},tpgid={row.tpgid}")
    if not _reaches_root(chain):
        last = chain[-1]
        readonly.append(f"ancestry_incomplete:stopped_at={last.pid},ppid={last.ppid}")
    if readonly:
        return PeerVerdict(PeerLevel.READONLY, tuple(readonly))
    return PeerVerdict(PeerLevel.OPERATE)


def check_commander_peer(
    peer: socket.socket | PeerIdentity,
    *,
    table: Mapping[int, ProcRow],
    lease_pgid: int | None,
    my_uid: int,
) -> PeerVerdict:
    """Verdict for a connection on the commander socket (§2.1, §16.9).

    operate only when the peer runs as our uid inside the current lease's process
    group, whose leader (the commander CLI, pid == pgid) is still alive. The orch MCP
    server is a child of the commander CLI, so it is in that group. Everything else
    is deny. This complements, never replaces, the per-generation lease token.
    """
    try:
        ident = _identity_of(peer)
    except OSError as e:
        return PeerVerdict(PeerLevel.DENY, (f"peer_identity_unavailable:{e}",))
    reasons: list[str] = []
    if ident.uid != my_uid:
        reasons.append(f"uid_mismatch:peer={ident.uid},manager={my_uid}")
    if lease_pgid is None or lease_pgid <= 1:
        reasons.append("no_active_lease")
    row = table.get(ident.pid)
    if row is None:
        reasons.append(f"peer_not_in_table:pid={ident.pid}")
    else:
        if row.uid != ident.uid:
            reasons.append(f"uid_changed:pid={row.pid},socket={ident.uid},ps={row.uid}")
        if lease_pgid is not None and row.pgid != lease_pgid:
            reasons.append(f"not_in_lease_pgid:pgid={row.pgid},lease={lease_pgid}")
    if lease_pgid is not None and lease_pgid > 1 and lease_pgid not in table:
        reasons.append(f"lease_leader_missing:pgid={lease_pgid}")
    if reasons:
        return PeerVerdict(PeerLevel.DENY, tuple(reasons))
    return PeerVerdict(PeerLevel.OPERATE)
