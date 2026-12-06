"""`orch init` (DESIGN §19.3, §19.4 item 1).

Creates the config and state directories (0700), copies the control file
templates when missing, writes the manager's git config, and creates and
migrates the DB. Never overwrites a file and never loosens an existing
directory: running it again changes nothing. Existing private directories open to
group or others are set back to 0700 and reported (DN-37); one that is not this
user's own directory (another owner, a symlink) is only reported.

Not here: the Touch ID key pair (P1b) and launchd agents (wave 3).
"""

from __future__ import annotations

import os
from dataclasses import dataclass
from importlib import resources
from pathlib import Path

from orch.envbuild import MANAGER_GITCONFIG
from orch.paths import Paths
from orch.store.db import migrate, open_db

#: Template files, relative to both ``templates/`` and the control directory.
TEMPLATE_FILES = ("policy.toml", "routes.toml", "hosts.toml", "aliases.toml", "rubrics/default.md")
DIR_MODE = 0o700
FILE_MODE = 0o600


@dataclass(frozen=True, kw_only=True)
class InitReport:
    created_dirs: tuple[Path, ...]
    written_files: tuple[Path, ...]
    kept_files: tuple[Path, ...]  # already there, left untouched
    loose_dirs: tuple[Path, ...]  # existing directories readable or writable by others
    tightened_dirs: tuple[Path, ...] = ()  # of those, set back to 0700 here (DN-37)
    db: Path
    schema_version: int


def template_text(name: str) -> str:
    """Text of a shipped template ("routes.toml", "rubrics/default.md")."""
    return resources.files("orch.control").joinpath("templates", *name.split("/")).read_text("utf-8")


def _write_new(path: Path, text: str) -> bool:
    """Create ``path`` with mode 0600. False when anything (even a symlink) is there."""
    try:
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, FILE_MODE)
    except FileExistsError:
        return False
    try:
        os.fchmod(fd, FILE_MODE)  # exact mode whatever the umask
        os.write(fd, text.encode("utf-8"))
    finally:
        os.close(fd)
    return True


def init(paths: Paths) -> InitReport:
    existing = {d for d in paths.private_dirs() if os.path.lexists(d)}
    paths.ensure()
    created: list[Path] = []
    loose: list[Path] = []
    tightened = [d for d, _ in paths.tighten_private_dirs()[0]]
    for d in paths.private_dirs():
        if d in existing:
            if d in tightened or os.lstat(d).st_mode & 0o077:
                loose.append(d)
        else:
            os.chmod(d, DIR_MODE)  # exact mode whatever the umask
            created.append(d)

    written: list[Path] = []
    kept: list[Path] = []
    targets = [(paths.control / name, template_text(name)) for name in TEMPLATE_FILES]
    targets.append((paths.git_config, MANAGER_GITCONFIG))
    for path, text in targets:
        (written if _write_new(path, text) else kept).append(path)

    db_existed = paths.db.exists()
    conn = open_db(paths.db)
    try:
        version = migrate(conn)
    finally:
        conn.close()
    (kept if db_existed else written).append(paths.db)

    return InitReport(
        created_dirs=tuple(created),
        written_files=tuple(written),
        kept_files=tuple(kept),
        loose_dirs=tuple(loose),
        tightened_dirs=tuple(tightened),
        db=paths.db,
        schema_version=version,
    )
