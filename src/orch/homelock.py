"""One process per login home, across processes (DN-20, owner decision 2026-12-07, §6.3).

A CLI that keeps its login under HOME (agy 1.5.25) runs one process per login home at a
time. The manager keeps that in memory (per_home seats); this lock keeps it between
processes too, so a paid P0 check, ``orch-p0 agy-login``/``agy-status`` or the setup
guide's login check never runs agy in a home a manager run is using, and the other way
round. ``flock`` on ``<home>.lock`` beside the home (inside the private ``agy-homes``
folder, never inside the HOME agy sees), never blocking: a busy home is refused, not
waited for. The lock goes with the process: a killed holder frees it.
"""

from __future__ import annotations

import contextlib
import errno
import fcntl
import os
from collections.abc import Iterator
from pathlib import Path


class HomeBusy(OSError):
    """Another orch process (or another run of this one) holds the login home."""


def lock_path(home: Path) -> Path:
    """``<home>.lock`` beside ``home``."""
    home = Path(os.path.abspath(home))
    return home.with_name(home.name + ".lock")


@contextlib.contextmanager
def hold(home: Path | None) -> Iterator[None]:
    """Hold ``home``'s lock for the block; ``HomeBusy`` at once when it is held. Nothing
    to hold for None or a home whose folder (``agy-homes``) does not exist: no run can
    share a home that is not there. The lock file is opened without following a symlink
    (another ``OSError``)."""
    if home is None:
        yield
        return
    path = lock_path(home)
    if not path.parent.is_dir():
        yield
        return
    fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600)
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as e:
            raise HomeBusy(errno.EWOULDBLOCK, f"login home in use by another orch run: {home}") from e
        yield
    finally:
        os.close(fd)
