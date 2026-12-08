"""Review round 2 (S34, S35, S36): launchd env, label ownership, too-long state roots."""

from __future__ import annotations

import plistlib
import subprocess
from pathlib import Path

import pytest

from cli_fakes import ORCH_IMPORTED, import_check_stdout, short_paths
from orch import launchd
from orch.launchd import LaunchdError
from orch.paths import Paths

PY = "/opt/venv/bin/python"
SHELL_ENV = {
    "PATH": "/usr/bin:/bin",
    "HOME": "/nonexistent-home",
    "LANG": "ko_KR.UTF-8",
    "DOCKER_HOST": "unix:///Users/x/.local/share/containers/podman/machine/podman.sock",
    "DOCKER_CONTEXT": "podman",
    "DOCKER_CONFIG": "/Users/x/.docker-alt",
    "DOCKER_CERT_PATH": "/Users/x/.docker/certs",
    "DOCKER_TLS_VERIFY": "1",
    "SSH_AUTH_SOCK": "/private/tmp/com.apple.launchd.x/Listeners",
    "TERM": "xterm",
}
DOCKER_KEYS = {"DOCKER_HOST", "DOCKER_CONTEXT", "DOCKER_CONFIG", "DOCKER_CERT_PATH", "DOCKER_TLS_VERIFY"}


class Runner:
    def __init__(self) -> None:
        self.argvs: list[list[str]] = []

    def __call__(self, argv, **kw):
        self.argvs.append(list(argv))
        return subprocess.CompletedProcess(argv, 0, import_check_stdout(argv), b"")


class Proc:
    pid = 4242
    returncode = 0  # the import check before the start goes through the same popen

    def communicate(self, timeout=None):
        return ORCH_IMPORTED, b""


@pytest.fixture
def two():
    with short_paths() as a, short_paths() as b:
        yield a, b


# --------------------------------------------------------------------------- S34


def test_plists_keep_docker_client_settings_but_not_ssh_agent(two, tmp_path):
    paths, _ = two
    launchd.install(paths, python=PY, run=Runner(), agents_dir=tmp_path / "la", environ=SHELL_ENV, uid=501)
    for plist in (tmp_path / "la").glob("*.plist"):
        env = plistlib.loads(plist.read_bytes())["EnvironmentVariables"]
        assert DOCKER_KEYS <= set(env), plist.name
        assert env["DOCKER_HOST"] == SHELL_ENV["DOCKER_HOST"]
        assert "SSH_AUTH_SOCK" not in env and "TERM" not in env


def test_start_detached_keeps_docker_settings_and_ssh_agent(two):
    paths, _ = two
    seen: dict = {}

    def popen(argv, **kw):
        seen.update(kw)
        return Proc()

    launchd.start_detached(paths, python=PY, popen=popen, environ=SHELL_ENV)
    env = seen["env"]
    assert DOCKER_KEYS | {"SSH_AUTH_SOCK"} <= set(env)
    assert env["SSH_AUTH_SOCK"] == SHELL_ENV["SSH_AUTH_SOCK"] and "TERM" not in env


def test_docker_setting_that_looks_secret_is_still_refused():
    with pytest.raises(LaunchdError):
        launchd.launch_env({"PATH": "/usr/bin", "DOCKER_HOST": "tcp://h:2376/sk-ant-oat01-" + "Zq9x" * 10})


# --------------------------------------------------------------------------- S35


def test_second_install_does_not_take_over_the_first(two, tmp_path):
    first, second = two
    agents = tmp_path / "la"
    launchd.install(first, python=PY, run=Runner(), agents_dir=agents, environ=SHELL_ENV, uid=501)
    before = {p.name: p.read_bytes() for p in agents.glob("*.plist")}

    run = Runner()
    with pytest.raises(LaunchdError) as ei:
        launchd.install(second, python=PY, run=run, agents_dir=agents, environ=SHELL_ENV, uid=501)
    assert str(first.state_root) in ei.value.message_ko
    assert run.argvs == []  # nothing booted out
    assert {p.name: p.read_bytes() for p in agents.glob("*.plist")} == before

    run = Runner()
    with pytest.raises(LaunchdError):
        launchd.uninstall(second, run=run, agents_dir=agents, uid=501)
    assert run.argvs == [] and {p.name for p in agents.glob("*.plist")} == set(before)


def test_same_install_reinstalls_and_uninstalls(two, tmp_path):
    paths, _ = two
    agents = tmp_path / "la"
    launchd.install(paths, python=PY, run=Runner(), agents_dir=agents, environ=SHELL_ENV, uid=501)
    run = Runner()
    rep = launchd.install(paths, python=PY, run=run, agents_dir=agents, environ=SHELL_ENV, uid=501)
    assert rep.ok and [a[1] for a in run.argvs] == ["-c", "bootout", "bootstrap", "bootout", "bootstrap"]
    assert len(launchd.uninstall(paths, run=Runner(), agents_dir=agents, uid=501).plists) == 2


def test_unreadable_or_foreign_less_plist_is_replaced(two, tmp_path):
    paths, _ = two
    agents = tmp_path / "la"
    agents.mkdir()
    (agents / "dev.agent-orchestrator.manager.plist").write_bytes(b"not a plist")
    rep = launchd.install(paths, python=PY, run=Runner(), agents_dir=agents, environ=SHELL_ENV, uid=501)
    assert rep.ok
    got = plistlib.loads((agents / "dev.agent-orchestrator.manager.plist").read_bytes())
    assert got["WorkingDirectory"] == str(paths.state_root)


# --------------------------------------------------------------------------- S36


def _long_paths(tmp_path: Path) -> Paths:
    root = tmp_path / ("홈" * 25)
    return Paths(config_root=root / "c", state_root=root / "s")


def test_install_and_start_refuse_a_state_root_too_long_for_the_socket(tmp_path):
    paths = _long_paths(tmp_path)
    run = Runner()
    with pytest.raises(LaunchdError) as ei:
        launchd.install(paths, python=PY, run=run, agents_dir=tmp_path / "la", environ=SHELL_ENV, uid=501)
    assert "ORCH_STATE_HOME" in ei.value.message_ko
    assert run.argvs == [] and not (tmp_path / "la").exists() and not paths.state_root.exists()

    started: list = []
    with pytest.raises(LaunchdError):
        launchd.start_detached(paths, python=PY, popen=lambda *a, **k: started.append(a), environ=SHELL_ENV)
    assert started == [] and not paths.state_root.exists()
