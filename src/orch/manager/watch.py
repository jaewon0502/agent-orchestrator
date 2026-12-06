"""``python -m orch.manager.watch``: the manager's heartbeat watchdog (DESIGN §2.1).

launchd runs it every 60 s. When the manager's heartbeat is older than
``STALE_S`` and the pid in the manager lock file is still a live manager
process, it sends SIGTERM, then SIGKILL after ``GRACE_S``; launchd's KeepAlive
then starts a fresh manager, whose recovery cleans up (§2.1). ``decide`` is
pure; ``main`` only reads files, checks the process and signals it.
"""

from __future__ import annotations

import os
import signal
import sys
import time
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path

from orch.paths import Paths

#: OWNER-OK 2026-12-06: a heartbeat older than this means the manager hangs (it ticks
#: every second); the design value (§19.4 watchdog plist).
STALE_S = 180.0
#: P1a-DEFAULT: wait this long after SIGTERM before SIGKILL.
GRACE_S = 15.0
#: The manager's command line has this as one argument (``python -m orch.manager``);
#: ``orch.manager.watch`` (this watchdog) does not count.
MANAGER_MARK = "orch.manager"


@dataclass(frozen=True, kw_only=True)
class Decision:
    kill: bool
    pid: int | None
    reason: str


def decide(
    *, now: float, heartbeat_at: float | None, started_at: float | None, pid: int | None, is_manager: bool,
    stale_s: float = STALE_S,
) -> Decision:  # fmt: skip
    """Should the watchdog stop the manager? Pure.

    ``heartbeat_at``: last heartbeat (None: none written yet); ``started_at``: when
    the manager took its lock; ``is_manager``: ``pid`` is alive and is our manager
    process (pids are reused). The newer of the two counts: the heartbeat file of an
    earlier run outlives it, and a manager still in its startup recovery has not
    ticked yet, so a fresh lock must not be judged by an old heartbeat.
    """
    if pid is None or not is_manager:
        return Decision(kill=False, pid=pid, reason="no live manager")
    known = [t for t in (heartbeat_at, started_at) if t is not None]
    last = max(known) if known else None
    if last is None:
        return Decision(kill=False, pid=pid, reason="no heartbeat yet")
    age = now - last
    if age <= stale_s:
        return Decision(kill=False, pid=pid, reason=f"heartbeat {age:.0f}s old")
    return Decision(kill=True, pid=pid, reason=f"heartbeat {age:.0f}s old (limit {stale_s:.0f}s)")


def read_lock(path: Path) -> tuple[int | None, float | None]:
    """(pid, mtime) of the manager lock file; never follows a symlink."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    except OSError:
        return None, None
    with os.fdopen(fd, encoding="utf-8", errors="replace") as f:
        st = os.fstat(f.fileno())
        text = f.read(64)
    try:
        pid = int(text.split()[0])
    except (ValueError, IndexError):
        pid = None
    return (pid if pid is not None and pid > 1 else None), st.st_mtime


def read_heartbeat(path: Path) -> float | None:
    """Epoch of the last heartbeat: the time written in the file, else its mtime."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    except OSError:
        return None
    with os.fdopen(fd, encoding="utf-8", errors="replace") as f:
        st = os.fstat(f.fileno())
        parts = f.read(64).split()
    try:
        return float(parts[1])
    except (ValueError, IndexError):
        return st.st_mtime


def is_our_manager(pid: int, *, table: Callable[[], dict] | None = None) -> bool:
    """``pid`` is alive, ours, and runs the manager module."""
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return False  # another user's process: not ours
    if table is None:
        from orch.peercheck import process_table as table
    try:
        row = table().get(pid)
    except Exception:
        return False
    return row is not None and row.uid == os.getuid() and MANAGER_MARK in row.args.split()


def stop_manager(
    pid: int, *, grace_s: float = GRACE_S, kill: Callable[[int, int], None] = os.kill,
    sleep: Callable[[float], None] = time.sleep, clock: Callable[[], float] = time.monotonic,
) -> str:  # fmt: skip
    """SIGTERM, then SIGKILL if still alive after ``grace_s``. Returns what was done."""
    try:
        kill(pid, signal.SIGTERM)
    except ProcessLookupError:
        return "gone"
    end = clock() + grace_s
    while clock() < end:
        try:
            kill(pid, 0)
        except ProcessLookupError:
            return "terminated"
        sleep(0.2)
    try:
        kill(pid, signal.SIGKILL)
    except ProcessLookupError:
        return "terminated"
    return "killed"


def main(argv: list[str] | None = None) -> int:
    paths = Paths.default()
    pid, started = read_lock(paths.manager_lock)
    d = decide(
        now=time.time(),
        heartbeat_at=read_heartbeat(paths.heartbeat),
        started_at=started,
        pid=pid,
        is_manager=pid is not None and is_our_manager(pid),
    )
    if not d.kill or d.pid is None:
        return 0
    done = stop_manager(d.pid)
    print(f"관리 프로그램이 응답하지 않아 멈췄습니다 ({d.reason}, {done})", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
