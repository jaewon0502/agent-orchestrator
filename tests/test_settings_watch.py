import hashlib
import os
from pathlib import Path

from orch.settings_watch import DIRECTORY, SPECIAL, diff, snapshot


def test_snapshot_hashes_and_marks_missing(tmp_path: Path):
    a = tmp_path / "settings.json"
    a.write_text('{"x": 1}')
    missing = tmp_path / "mcp_config.json"
    snap = snapshot([a, str(missing), tmp_path])
    assert snap[str(a)] == hashlib.sha256(b'{"x": 1}').hexdigest()
    assert snap[str(missing)] is None
    assert snap[str(tmp_path)] == DIRECTORY


def test_snapshot_never_blocks_on_fifo(tmp_path: Path):
    fifo = tmp_path / "settings.json"
    os.mkfifo(fifo)
    assert snapshot([fifo]) == {str(fifo): SPECIAL}


def test_snapshot_follows_symlinks(tmp_path: Path):
    target = tmp_path / "real.json"
    target.write_text("{}")
    link = tmp_path / "settings.json"
    link.symlink_to(target)
    assert snapshot([link])[str(link)] == snapshot([target])[str(target)]


def test_diff_detects_modify_create_delete(tmp_path: Path):
    same, modified, created, deleted = (tmp_path / n for n in ("same", "mod", "new", "gone"))
    same.write_text("a")
    modified.write_text("a")
    deleted.write_text("a")
    paths = [same, modified, created, deleted]
    before = snapshot(paths)
    modified.write_text("b")
    created.write_text("c")
    deleted.unlink()
    after = snapshot(paths)
    assert diff(before, after) == [str(modified), str(created), str(deleted)]
    assert diff(before, before) == []


def test_diff_counts_paths_in_one_snapshot_only():
    assert diff({"a": None}, {}) == ["a"]
    assert diff({}, {"b": None}) == ["b"]
    assert diff({"a": "1", "b": "2"}, {"b": "2", "a": "1"}) == []
