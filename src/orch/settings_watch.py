"""Detect changes to settings files during a run (DESIGN §14 P0).

A worker CLI may rewrite its own settings (agy settings.json, mcp_config.json)
or a worker may edit a file the next launch reads. The runner hashes the
watched files before spawning and again after the run; any difference is a
``settings_changed`` problem.
"""

from __future__ import annotations

import hashlib
import os
import stat
from collections.abc import Iterable, Mapping

#: Snapshot values that are not digests. Hex digests never start with "!".
DIRECTORY = "!directory"
SPECIAL = "!special"  # FIFO, socket, device: never read (a FIFO would block)
UNREADABLE = "!unreadable"

_ABSENT = object()
_CHUNK = 1 << 16


def _digest(path: str) -> str | None:
    try:
        # O_NONBLOCK so a FIFO planted at the path cannot block the manager.
        fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_CLOEXEC)
    except (FileNotFoundError, NotADirectoryError):
        return None
    except OSError:
        return DIRECTORY if os.path.isdir(path) else UNREADABLE
    try:
        mode = os.fstat(fd).st_mode
        if stat.S_ISDIR(mode):
            return DIRECTORY
        if not stat.S_ISREG(mode):
            return SPECIAL
        h = hashlib.sha256()
        while chunk := os.read(fd, _CHUNK):
            h.update(chunk)
        return h.hexdigest()
    except OSError:
        return UNREADABLE
    finally:
        os.close(fd)


def snapshot(paths: Iterable[str | os.PathLike[str]]) -> dict[str, str | None]:
    """Map each path to the sha256 of its content; ``None`` when it is missing.

    Symlinks are followed: the hash is of what the CLI would read.
    """
    return {os.fspath(p): _digest(os.fspath(p)) for p in paths}


def diff(before: Mapping[str, str | None], after: Mapping[str, str | None]) -> list[str]:
    """Paths whose state differs, including paths present in only one snapshot.

    Order: ``before`` order first, then paths only in ``after``.
    """
    keys = list(before) + [k for k in after if k not in before]
    return [k for k in keys if before.get(k, _ABSENT) != after.get(k, _ABSENT)]
