"""Review round 2, collector cluster, second pass (DESIGN §7.1 R1, §7.3, §17.3).

S5 a refused collection ends fast-import cleanly: no ``tmp_pack_*`` left
behind, and what it wrote is stored once. Passes write loose objects, not a
pack each. Bytes read per collection are capped (sparse files cost nothing
to make but are read in full). Refusals caused by the tree itself are
``WorkTreeRefused``; a listing timeout is not.
"""

# ruff: noqa: F811  (the fixtures imported from test_gitops are test parameters here)
from __future__ import annotations

import os
import stat
from pathlib import Path

import pytest

from orch import gitops
from orch.gitops import Canonical, CollectError, WorkTreeRefused
from test_gitops import content, git, git_cfg, main, repo, source  # noqa: F401

KIB = 1024
MIB = 1024 * KIB


def _worktree(repo: Canonical, main: str, tmp_path: Path) -> tuple[str, Path]:
    start = repo.tree_of(main)
    dest = tmp_path / "wt"
    repo.materialize(start, dest)
    return start, dest


def _object_files(repo: Canonical) -> set[str]:
    root = repo.path / "objects"
    return {str(Path(d, f).relative_to(root)) for d, _, fs in os.walk(root) for f in fs}


def _tmp_packs(repo: Canonical) -> list[str]:
    return sorted(f for f in _object_files(repo) if "/tmp_" in f or f.startswith("tmp_"))


@pytest.mark.parametrize("why", ["too-large", "new-bytes-cap"])
def test_refused_collection_stores_what_it_wrote_and_leaves_no_tmp_pack(
    repo: Canonical, main: str, tmp_path: Path, why: str
) -> None:
    start, dest = _worktree(repo, main, tmp_path)
    blobs = {f"a_{i:02d}.bin": os.urandom(256 * KIB) for i in range(12)}
    for name, data in blobs.items():  # sorted before the refused path
        (dest / name).write_bytes(data)
    if why == "too-large":
        (dest / "z_big.bin").write_bytes(b"x" * (2 * MIB))
        kw = {"max_file_bytes": MIB}
    else:
        kw = {"max_new_bytes": 2 * MIB}  # 8 of the 12 fit

    before = _object_files(repo)
    with pytest.raises(WorkTreeRefused):
        repo.collect_tree(dest, base_tree=start, **kw)
    assert _tmp_packs(repo) == []
    after_first = _object_files(repo)
    assert after_first != before  # what was written before the refusal is stored
    assert [p.name for p in repo.path.parent.iterdir()] == [repo.path.name]

    if why == "too-large":
        assert all(repo.has_object(repo.blob_id(d)) for d in blobs.values())
        with pytest.raises(WorkTreeRefused):
            repo.collect_tree(dest, base_tree=start, **kw)
        assert _object_files(repo) == after_first  # nothing written twice
    else:
        # The next pass goes on from there and the rest fits.
        tree = repo.collect_tree(dest, base_tree=start, **kw)
        assert content(repo, tree, "a_11.bin") == blobs["a_11.bin"]
    assert _tmp_packs(repo) == []


def test_a_pass_with_many_new_blobs_writes_loose_objects_not_a_pack(
    repo: Canonical, main: str, tmp_path: Path
) -> None:
    start, dest = _worktree(repo, main, tmp_path)
    packs = {f for f in _object_files(repo) if f.endswith(".pack")}
    for n in range(2):
        for i in range(150):  # over git's default unpack limit (100)
            (dest / f"g{i:03d}.txt").write_bytes(b"pass %d file %d\n" % (n, i))
        tree = repo.collect_tree(dest, base_tree=start)
        assert content(repo, tree, "g149.txt") == b"pass %d file 149\n" % n
    assert {f for f in _object_files(repo) if f.endswith(".pack")} == packs


def test_bytes_read_per_collection_are_capped(repo: Canonical, main: str, tmp_path: Path) -> None:
    start, dest = _worktree(repo, main, tmp_path)
    for i in range(10):  # one stored blob, but each file is read and hashed
        with open(dest / f"sparse_{i}.bin", "wb") as f:
            f.truncate(MIB)
    repo.collect_tree(dest, base_tree=start, max_read_bytes=11 * MIB)
    with pytest.raises(WorkTreeRefused, match="over"):
        repo.collect_tree(dest, base_tree=start, max_read_bytes=4 * MIB)
    assert gitops.DEFAULT_MAX_READ_BYTES >= gitops.DEFAULT_MAX_NEW_BYTES


needs_permissions = pytest.mark.skipif(
    hasattr(os, "geteuid") and os.geteuid() == 0, reason="root ignores file permissions"
)


@pytest.mark.parametrize(
    "case",
    [
        "too-large",
        "too-many-files",
        "fifo-gitignore",
        pytest.param("unreadable-file", marks=needs_permissions),
        pytest.param("unreadable-new-dir", marks=needs_permissions),
    ],
)
def test_refusals_caused_by_the_tree_are_work_tree_refused(
    repo: Canonical, main: str, tmp_path: Path, case: str
) -> None:
    start, dest = _worktree(repo, main, tmp_path)
    kw: dict[str, int] = {}
    restore: Path | None = None
    if case == "too-large":
        (dest / "big.bin").write_bytes(b"x" * (2 * MIB))
        kw = {"max_file_bytes": MIB}
    elif case == "too-many-files":
        for i in range(5):
            (dest / f"n{i}.txt").write_bytes(b"n\n")
        kw = {"max_files": len(repo.ls_tree(start)) + 2}
    elif case == "fifo-gitignore":
        os.mkfifo(dest / ".gitignore")
    elif case == "unreadable-file":
        restore = dest / "src" / "app.py"
        os.chmod(restore, 0)
    else:
        (dest / "newpkg").mkdir()
        (dest / "newpkg" / "m.py").write_bytes(b"m = 1\n")
        restore = dest / "newpkg"
        os.chmod(restore, 0)
    try:
        with pytest.raises(WorkTreeRefused):
            repo.collect_tree(dest, base_tree=start, **kw)
    finally:
        if restore is not None:
            os.chmod(restore, stat.S_IRWXU)


def test_a_listing_timeout_is_not_blamed_on_the_tree(
    repo: Canonical, main: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # A timeout can come from machine load as well as a FIFO: plain CollectError.
    monkeypatch.setattr(gitops, "LIST_TIMEOUT", 1.0)
    start, dest = _worktree(repo, main, tmp_path)
    gd = dest / "nest" / ".git"
    (gd / "objects").mkdir(parents=True)
    (gd / "refs").mkdir()
    os.mkfifo(gd / "HEAD")
    (dest / "nest" / "f.txt").write_bytes(b"f\n")
    with pytest.raises(CollectError) as info:
        repo.collect_tree(dest, base_tree=start)
    assert not isinstance(info.value, WorkTreeRefused)
