"""Tests for orch.paths (DESIGN §19.1)."""

import os
import stat

import pytest

from orch.paths import Paths


def test_default_roots_follow_home_and_overrides(tmp_path):
    p = Paths.default({"HOME": str(tmp_path)})
    assert p.db == tmp_path / ".local/state/agent-orchestrator/orch.db"
    assert p.control == tmp_path / ".config/agent-orchestrator/control"
    env = {"HOME": "/x", "ORCH_CONFIG_HOME": str(tmp_path / "c"), "ORCH_STATE_HOME": str(tmp_path / "s")}
    q = Paths.default(env)
    assert q.config_root == tmp_path / "c" and q.worktree("A1") == tmp_path / "s/worktrees/A1"


def test_ensure_makes_private_dirs(tmp_path):
    p = Paths(tmp_path / "c", tmp_path / "s")
    p.ensure()
    for d in p.private_dirs():
        assert stat.S_IMODE(os.stat(d).st_mode) == 0o700


def test_ssh_control_dir_is_short_and_checked(tmp_path, monkeypatch):
    p = Paths(tmp_path / "c", tmp_path / "s")
    assert len(os.fsencode(str(p.ssh_control_dir))) + 62 < 104
    target = tmp_path / "ctl"
    monkeypatch.setattr(Paths, "ssh_control_dir", property(lambda self: target))
    assert p.ensure_ssh_control_dir() == target
    assert stat.S_IMODE(os.stat(target).st_mode) == 0o700
    os.chmod(target, 0o755)
    with pytest.raises(PermissionError):
        p.ensure_ssh_control_dir()
    os.rmdir(target)
    os.symlink(tmp_path, target)
    with pytest.raises(PermissionError):
        p.ensure_ssh_control_dir()


def test_agy_login_homes_are_private_numbered_dirs_under_the_state_root(tmp_path):
    """Owner decision 2026-12-07 (§6.3, §19.1): agy-homes/<n>, n from 1."""
    p = Paths(tmp_path / "c", tmp_path / "s")
    assert p.agy_homes == tmp_path / "s" / "agy-homes" and p.agy_homes in p.private_dirs()
    assert p.agy_home(2) == tmp_path / "s" / "agy-homes" / "2"
    assert p.agy_login_homes(3) == (p.agy_home(1), p.agy_home(2), p.agy_home(3))
    assert p.agy_login_homes(0) == (p.agy_home(1),)
    for bad in (0, -1, True):
        with pytest.raises(ValueError):
            p.agy_home(bad)
