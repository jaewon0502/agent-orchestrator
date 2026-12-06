"""Review round 2, collector cluster (DESIGN §7.1 R1, §7.3, §19.1).

S5 new blobs: no plain temp copies, each content written once, total capped.
S6 temporary files of a collection never land in the shared TMPDIR.
S18 a FIFO git opens while listing untracked files cannot stall collection.
S19 an unreadable file or directory is refused, never collected as deleted.
S20 the untracked list is read as a stream with a count and byte cap.
S40 ``commit_for_tree`` is deterministic across seconds (fixed date).
"""

# ruff: noqa: F811  (the fixtures imported from test_gitops are test parameters here)
from __future__ import annotations

import contextlib
import os
import stat
import tempfile
import time
from collections.abc import Iterator
from pathlib import Path

import pytest

from orch import gitops
from orch.gitops import FIXED_DATE, SYMLINK_MODE, Canonical, CollectError, Git
from test_gitops import content, git, git_cfg, main, repo, source  # noqa: F401

MARKER = b"ATTEMPT_A_CONFIDENTIAL"

needs_permissions = pytest.mark.skipif(
    hasattr(os, "geteuid") and os.geteuid() == 0, reason="root ignores file permissions"
)


def _worktree(repo: Canonical, main: str, tmp_path: Path) -> tuple[str, Path]:
    start = repo.tree_of(main)
    dest = tmp_path / "wt"
    repo.materialize(start, dest)
    return start, dest


@contextlib.contextmanager
def _chmod(path: Path, mode: int) -> Iterator[None]:
    old = stat.S_IMODE(os.lstat(path).st_mode)
    os.chmod(path, mode)
    try:
        yield
    finally:
        os.chmod(path, old)


# ---------------------------------------------------------------------------
# S5 / S6: no plain copies outside the object store, nothing in the shared TMPDIR


def test_collect_leaves_no_plain_copy_where_a_worker_could_read_it(
    repo: Canonical, main: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    start, dest = _worktree(repo, main, tmp_path)
    for i in range(5):
        (dest / f"zz_secret_{i}.txt").write_bytes(MARKER + b" %d\n" % i)
    shared = tmp_path / "shared-tmp"
    shared.mkdir()
    monkeypatch.setattr(tempfile, "tempdir", str(shared))

    seen: list[str] = []
    indexes: list[Path] = []
    temp_dirs: list[str | None] = []
    real_blob_id = Canonical.blob_id
    real_env = Git.env
    real_sanitize = tempfile._sanitize_params  # every tempfile entry point goes through it

    def spy_sanitize(prefix: object, suffix: object, dir: object) -> object:
        temp_dirs.append(None if dir is None else os.fspath(dir))  # type: ignore[arg-type]
        return real_sanitize(prefix, suffix, dir)  # type: ignore[arg-type]

    def scan(root: Path) -> None:
        for d, _, files in os.walk(root):
            for f in files:
                p = Path(d) / f
                with contextlib.suppress(OSError):
                    if MARKER in p.read_bytes():
                        seen.append(str(p))

    def spy_blob_id(self: Canonical, data: bytes) -> str:
        # Called once per file while the collection runs: earlier new files
        # would have a plain copy somewhere by now.
        scan(shared)
        scan(repo.path.parent)
        return real_blob_id(self, data)

    def spy_env(self: Git, *, index_file: Path | None = None, extra: object = None) -> dict[str, str]:
        if index_file is not None:
            indexes.append(Path(index_file))
        return real_env(self, index_file=index_file, extra=extra)  # type: ignore[arg-type]

    monkeypatch.setattr(Canonical, "blob_id", spy_blob_id)
    monkeypatch.setattr(Git, "env", spy_env)
    monkeypatch.setattr(tempfile, "_sanitize_params", spy_sanitize)
    tree = repo.collect_tree(dest, base_tree=start)
    monkeypatch.setattr(tempfile, "_sanitize_params", real_sanitize)

    assert temp_dirs and all(d is not None and Path(d) == repo.path.parent for d in temp_dirs), temp_dirs
    assert seen == []
    assert list(shared.iterdir()) == []
    assert indexes and all(p.parent.parent == repo.path.parent for p in indexes)
    assert [p.name for p in repo.path.parent.iterdir()] == [repo.path.name]  # temp dirs removed
    assert content(repo, tree, "zz_secret_3.txt") == MARKER + b" 3\n"


def test_identical_new_content_is_written_once_and_new_bytes_are_capped(
    repo: Canonical, main: str, tmp_path: Path
) -> None:
    start, dest = _worktree(repo, main, tmp_path)
    mib = 1024 * 1024
    for i in range(20):  # sparse: costs the worker no disk
        with open(dest / f"sparse_{i}.bin", "wb") as f:
            f.truncate(mib)
    os.link(dest / "sparse_0.bin", dest / "hardlink.bin")

    # 21 MiB of files but one 1 MiB blob: under a 2 MiB cap.
    tree = repo.collect_tree(dest, base_tree=start, max_new_bytes=2 * mib)
    entries = repo.ls_tree(tree)
    assert len({entries[f"sparse_{i}.bin"].oid for i in range(20)}) == 1
    assert content(repo, tree, "hardlink.bin") == b"\0" * mib

    # Distinct content (sparse with different tails) is counted per blob.
    for i in range(5):
        with open(dest / f"distinct_{i}.bin", "wb") as f:
            f.truncate(mib)
            f.seek(mib - 8)
            f.write(b"tail %03d" % i)
    with pytest.raises(CollectError, match="over"):
        repo.collect_tree(dest, base_tree=start, max_new_bytes=3 * mib)
    tree = repo.collect_tree(dest, base_tree=start, max_new_bytes=8 * mib)
    assert content(repo, tree, "distinct_4.bin").endswith(b"tail 004")


# ---------------------------------------------------------------------------
# S18: FIFOs git opens while listing untracked files


@pytest.fixture
def short_timeouts(monkeypatch: pytest.MonkeyPatch) -> None:
    # SLOW_TIMEOUT was the listing timeout before the fix; kept short so the
    # old code fails fast instead of hanging for 900 s.
    monkeypatch.setattr(gitops, "SLOW_TIMEOUT", 6.0)
    monkeypatch.setattr(gitops, "LIST_TIMEOUT", 1.0, raising=False)


@pytest.mark.parametrize("where", [".gitignore", "src/.gitignore", "tests/acceptance/.gitignore"])
@pytest.mark.usefixtures("short_timeouts")
def test_fifo_gitignore_in_a_start_tree_directory_is_refused_at_once(
    repo: Canonical, main: str, tmp_path: Path, where: str
) -> None:
    start, dest = _worktree(repo, main, tmp_path)
    os.mkfifo(dest / where)
    t0 = time.monotonic()
    with pytest.raises(CollectError, match=r"\.gitignore"):
        repo.collect_tree(dest, base_tree=start)
    assert time.monotonic() - t0 < 0.9  # refused before git ran, not by a timeout


@pytest.mark.parametrize("case", ["new-dir-gitignore", "nested-repo-head"])
@pytest.mark.usefixtures("short_timeouts")
def test_fifo_git_blocks_on_elsewhere_ends_at_the_short_list_timeout(
    repo: Canonical, main: str, tmp_path: Path, case: str
) -> None:
    start, dest = _worktree(repo, main, tmp_path)
    if case == "new-dir-gitignore":
        (dest / "newdir").mkdir()
        (dest / "newdir" / "a.txt").write_bytes(b"a\n")
        os.mkfifo(dest / "newdir" / ".gitignore")
    else:
        gd = dest / "nest" / ".git"
        (gd / "objects").mkdir(parents=True)
        (gd / "refs").mkdir()
        os.mkfifo(gd / "HEAD")
        (dest / "nest" / "f.txt").write_bytes(b"f\n")
    t0 = time.monotonic()
    with pytest.raises(CollectError, match="FIFO"):
        repo.collect_tree(dest, base_tree=start)
    assert time.monotonic() - t0 < 4.0


# ---------------------------------------------------------------------------
# S19: unreadable entries are refused, never collected as deletions


@needs_permissions
@pytest.mark.parametrize(("target", "mode"), [("src/app.py", 0), ("src", 0o300), ("src", 0o600)])
def test_unreadable_tracked_path_is_refused_not_deleted(
    repo: Canonical, main: str, tmp_path: Path, target: str, mode: int
) -> None:
    start, dest = _worktree(repo, main, tmp_path)
    (dest / "src" / "app.py").write_bytes(b"def f():\n    return 42\n")
    with _chmod(dest / target, mode), pytest.raises(CollectError, match="src"):
        repo.collect_tree(dest, base_tree=start)
    tree = repo.collect_tree(dest, base_tree=start)
    assert content(repo, tree, "src/app.py") == b"def f():\n    return 42\n"


@needs_permissions
def test_unreadable_new_directory_is_refused_not_skipped(repo: Canonical, main: str, tmp_path: Path) -> None:
    start, dest = _worktree(repo, main, tmp_path)
    (dest / "newpkg").mkdir()
    (dest / "newpkg" / "mod.py").write_bytes(b"x = 1\n")
    with _chmod(dest / "newpkg", 0), pytest.raises(CollectError, match="newpkg"):
        repo.collect_tree(dest, base_tree=start)
    tree = repo.collect_tree(dest, base_tree=start)
    assert content(repo, tree, "newpkg/mod.py") == b"x = 1\n"


def test_directory_replaced_by_a_symlink_still_reads_as_deleted(
    repo: Canonical, main: str, tmp_path: Path
) -> None:
    # Guard: only "gone" errors read as deletions, and this is one of them.
    start, dest = _worktree(repo, main, tmp_path)
    (tmp_path / "elsewhere").mkdir()
    (tmp_path / "elsewhere" / "app.py").write_bytes(b"outside\n")
    os.rename(dest / "src", tmp_path / "old-src")
    os.symlink(tmp_path / "elsewhere", dest / "src")
    entries = repo.ls_tree(repo.collect_tree(dest, base_tree=start))
    assert "src/app.py" not in entries
    assert entries["src"].mode == SYMLINK_MODE


def test_file_swapped_for_a_symlink_while_read_is_read_again(
    repo: Canonical, main: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    start, dest = _worktree(repo, main, tmp_path)
    real_open = os.open
    swapped: list[bool] = []

    def racing_open(path: object, flags: int, *args: object, **kw: object) -> int:
        # The worker swaps README.md for a symlink right after the lstat.
        if path == "README.md" and kw.get("dir_fd") is not None and not swapped:
            swapped.append(True)
            os.unlink(dest / "README.md")
            os.symlink("src/app.py", dest / "README.md")
        return real_open(path, flags, *args, **kw)  # type: ignore[arg-type]

    monkeypatch.setattr(os, "open", racing_open)
    entries = repo.ls_tree(repo.collect_tree(dest, base_tree=start))
    monkeypatch.undo()
    assert swapped
    assert entries["README.md"].mode == SYMLINK_MODE
    assert content(repo, repo.write_tree(entries), "README.md") == b"src/app.py"


# ---------------------------------------------------------------------------
# S20: the untracked list is streamed and capped


def test_untracked_list_over_the_byte_cap_is_refused(
    repo: Canonical, main: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    start, dest = _worktree(repo, main, tmp_path)
    (dest / "many").mkdir()
    for i in range(100):
        (dest / "many" / f"{i:05d}_{'n' * 40}.txt").write_bytes(b"")
    monkeypatch.setattr(gitops, "MAX_LIST_BYTES", 2000, raising=False)
    with pytest.raises(CollectError, match="bytes"):
        repo.collect_tree(dest, base_tree=start)


def test_untracked_list_stops_at_the_file_limit_without_reading_it_all(
    repo: Canonical, main: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    start, dest = _worktree(repo, main, tmp_path)
    (dest / "many").mkdir()
    total = 8000
    for i in range(total):
        (dest / "many" / f"f_{i:05d}_xxxxxxxxxxxxxxxxxxxx.txt").write_bytes(b"")
    decoded: list[int] = []
    real_fsdecode = os.fsdecode

    def counting_fsdecode(p: bytes | str) -> str:
        if isinstance(p, bytes) and p.startswith(b"many/"):
            decoded.append(1)
        return real_fsdecode(p)

    monkeypatch.setattr(os, "fsdecode", counting_fsdecode)
    tracked = len(repo.ls_tree(start))
    with pytest.raises(CollectError, match="too many files"):
        repo.collect_tree(dest, base_tree=start, max_files=tracked + 10)
    monkeypatch.undo()
    assert 10 < len(decoded) < total // 2


# ---------------------------------------------------------------------------
# S40: commit_for_tree does not depend on the clock


def test_commit_for_tree_uses_the_fixed_date(repo: Canonical, main: str) -> None:
    commit = repo.commit_for_tree(repo.tree_of(main), main)
    headers = repo.run(["cat-file", "commit", commit]).stdout.decode().split("\n\n", 1)[0]
    dated = [line for line in headers.splitlines() if line.startswith(("author ", "committer "))]
    assert len(dated) == 2 and all(line.endswith(FIXED_DATE) for line in dated)
    # So the same tree and parent give the same commit in any later second.
    assert repo.commit_for_tree(repo.tree_of(main), main) == commit
