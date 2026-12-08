"""Review round 2, second check (S35): a plist left by an install whose state root is gone."""

from __future__ import annotations

import plistlib
import shutil
import subprocess

import pytest

from cli_fakes import import_check_stdout, short_paths
from orch import launchd
from orch.launchd import LaunchdError

PY = "/opt/venv/bin/python"
ENV = {"PATH": "/usr/bin:/bin", "HOME": "/nonexistent-home"}


class Runner:
    def __init__(self) -> None:
        self.argvs: list[list[str]] = []

    def __call__(self, argv, **kw):
        self.argvs.append(list(argv))
        return subprocess.CompletedProcess(argv, 0, import_check_stdout(argv), b"")


@pytest.fixture
def two():
    with short_paths() as a, short_paths() as b:
        yield a, b


def test_plist_of_a_deleted_install_is_replaced(two, tmp_path):
    old, new = two
    agents = tmp_path / "la"
    launchd.install(old, python=PY, run=Runner(), agents_dir=agents, environ=ENV, uid=501)
    shutil.rmtree(old.state_root)

    run = Runner()
    rep = launchd.install(new, python=PY, run=run, agents_dir=agents, environ=ENV, uid=501)
    assert rep.ok and [a[1] for a in run.argvs] == ["-c", "bootout", "bootstrap", "bootout", "bootstrap"]
    for plist in agents.glob("*.plist"):
        assert plistlib.loads(plist.read_bytes())["WorkingDirectory"] == str(new.state_root)
    assert len(launchd.uninstall(new, run=Runner(), agents_dir=agents, uid=501).plists) == 2


def test_refusal_says_how_to_remove_the_other_install_by_hand(two, tmp_path):
    first, second = two
    agents = tmp_path / "la"
    launchd.install(first, python=PY, run=Runner(), agents_dir=agents, environ=ENV, uid=501)
    with pytest.raises(LaunchdError) as ei:
        launchd.install(second, python=PY, run=Runner(), agents_dir=agents, environ=ENV, uid=501)
    msg = ei.value.message_ko
    assert "launchctl bootout gui/501/dev.agent-orchestrator." in msg
    assert str(agents) in msg and str(first.state_root) in msg
