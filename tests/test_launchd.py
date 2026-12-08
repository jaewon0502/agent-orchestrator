"""orch.launchd: plist content and the launchctl argv a fake runner receives. Never runs launchctl."""

from __future__ import annotations

import os
import plistlib
import stat
import subprocess

import pytest

from cli_fakes import ORCH_IMPORTED, import_check_stdout, short_paths
from orch import launchd
from orch.launchd import LAUNCHCTL, LaunchdError

PY = "/opt/venv/bin/python"
ENV = {
    "PATH": "/usr/local/bin:/usr/bin:/bin",
    "HOME": "/nonexistent-home",
    "LANG": "ko_KR.UTF-8",
    "ORCH_STATE_HOME": "/tmp/orch-state",
    "CLAUDE_CODE_OAUTH_TOKEN": "sk-ant-oat01-" + "Zq9x" * 10,
    "ANTHROPIC_API_KEY": "nope",
    "SSH_AUTH_SOCK": "/tmp/agent.sock",
    "TERM": "xterm",
}


@pytest.fixture
def paths():
    # Short: install and start_detached refuse a state root too long for the socket.
    with short_paths() as pp:
        yield pp


@pytest.fixture(autouse=True)
def installed_orch(monkeypatch):
    """As if orch were installed for sys.executable: no PYTHONPATH in the jobs' env.
    tests/test_launch_import.py covers a source checkout."""
    monkeypatch.setattr(launchd, "_child_pythonpath", lambda: None)


IMPORT_CHECK = [PY, "-c", launchd.IMPORT_CHECK_CODE]


class Runner:
    def __init__(self, rc: dict[str, int] | None = None) -> None:
        self.calls: list[tuple[list[str], dict]] = []
        self.rc = rc or {}

    def __call__(self, argv, **kw):
        self.calls.append((list(argv), kw))
        return subprocess.CompletedProcess(argv, self.rc.get(argv[1], 0), import_check_stdout(argv), b"")

    def argvs(self) -> list[list[str]]:
        return [a for a, _ in self.calls]


def test_labels_have_no_personal_names():
    mgr, wd = launchd.labels()
    assert mgr == "dev.agent-orchestrator.manager"
    assert wd == "dev.agent-orchestrator.watchdog"
    assert launchd.labels("com.example")[0] == "com.example.agent-orchestrator.manager"
    with pytest.raises(LaunchdError):
        launchd.labels("../evil")


def test_launch_env_keeps_only_path_home_lang_and_orch_overrides():
    env = launchd.launch_env(ENV)
    assert env == {
        "PATH": "/usr/local/bin:/usr/bin:/bin",
        "HOME": "/nonexistent-home",
        "LANG": "ko_KR.UTF-8",
        "ORCH_STATE_HOME": "/tmp/orch-state",
    }


def test_launch_env_defaults_and_refuses_secret_looking_values():
    env = launchd.launch_env({})
    assert set(env) == {"PATH", "LANG"} and env["PATH"]
    with pytest.raises(LaunchdError):
        launchd.launch_env({"PATH": "/usr/bin", "ORCH_TOKEN": "sk-ant-oat01-" + "Zq9x" * 10})
    with pytest.raises(LaunchdError):
        launchd.launch_env({"PATH": "/usr/bin\n/evil"})


def test_manager_plist(paths):
    env = launchd.launch_env(ENV)
    d = plistlib.loads(launchd.manager_plist(paths, python=PY, env=env))
    assert d["Label"] == "dev.agent-orchestrator.manager"
    assert d["ProgramArguments"] == [PY, "-m", "orch.manager"]
    assert d["KeepAlive"] is True and d["RunAtLoad"] is True
    assert d["ProcessType"] == "Interactive"
    assert d["StandardOutPath"] == d["StandardErrorPath"] == str(paths.logs / "manager.out.log")
    assert d["WorkingDirectory"] == str(paths.state_root)
    assert d["Umask"] == 0o077
    assert d["EnvironmentVariables"] == env
    assert "sk-ant" not in launchd.manager_plist(paths, python=PY, env=env).decode()


def test_watchdog_plist(paths):
    d = plistlib.loads(launchd.watchdog_plist(paths, python=PY, env={"PATH": "/usr/bin"}))
    assert d["Label"] == "dev.agent-orchestrator.watchdog"
    assert d["ProgramArguments"] == [PY, "-m", "orch.manager.watch"]
    assert d["StartInterval"] == 60
    assert d["ProcessType"] == "Background"
    assert "KeepAlive" not in d
    assert d["StandardOutPath"].startswith(str(paths.logs))
    with pytest.raises(LaunchdError):
        launchd.watchdog_plist(paths, python=PY, env={}, interval_s=1)


def test_python_must_be_absolute(paths):
    with pytest.raises(LaunchdError):
        launchd.manager_plist(paths, python="python3", env={})


def test_install_writes_plists_and_bootstraps(paths, tmp_path):
    run = Runner()
    agents = tmp_path / "LaunchAgents"
    rep = launchd.install(paths, python=PY, run=run, agents_dir=agents, environ=ENV, uid=501)
    assert rep.ok and rep.errors == ()
    mgr = agents / "dev.agent-orchestrator.manager.plist"
    wd = agents / "dev.agent-orchestrator.watchdog.plist"
    assert rep.plists == (mgr, wd)
    for p in (mgr, wd):
        assert stat.S_IMODE(os.lstat(p).st_mode) == 0o644
        assert plistlib.loads(p.read_bytes())["Label"] in (
            "dev.agent-orchestrator.manager",
            "dev.agent-orchestrator.watchdog",
        )
    assert run.argvs() == [
        IMPORT_CHECK,  # with the jobs' environment, before anything is written
        [LAUNCHCTL, "bootout", "gui/501/dev.agent-orchestrator.manager"],
        [LAUNCHCTL, "bootstrap", "gui/501", str(mgr)],
        [LAUNCHCTL, "bootout", "gui/501/dev.agent-orchestrator.watchdog"],
        [LAUNCHCTL, "bootstrap", "gui/501", str(wd)],
    ]
    check_kw = run.calls[0][1]
    assert check_kw["env"] == launchd.launch_env(ENV) and check_kw["cwd"] == "/"
    for _, kw in run.calls[1:]:
        assert kw["check"] is False and kw["env"]["PATH"].startswith("/usr/bin")
    for log in ("manager.out.log", "watchdog.out.log"):
        assert stat.S_IMODE(os.lstat(paths.logs / log).st_mode) == 0o600
    assert not list(agents.glob(".*.tmp"))


def test_install_reports_bootstrap_failure(paths, tmp_path):
    run = Runner(rc={"bootstrap": 5})
    rep = launchd.install(paths, python=PY, run=run, agents_dir=tmp_path / "la", environ=ENV, uid=501)
    assert not rep.ok and len(rep.errors) == 2
    assert rep.loaded == {"dev.agent-orchestrator.manager": False, "dev.agent-orchestrator.watchdog": False}


def test_install_replaces_symlink_without_following(paths, tmp_path):
    agents = tmp_path / "la"
    agents.mkdir()
    victim = tmp_path / "victim.txt"
    victim.write_text("keep")
    (agents / "dev.agent-orchestrator.manager.plist").symlink_to(victim)
    launchd.install(paths, python=PY, run=Runner(), agents_dir=agents, environ=ENV, uid=501)
    assert victim.read_text() == "keep"
    assert not (agents / "dev.agent-orchestrator.manager.plist").is_symlink()


def test_install_refuses_secret_env_before_writing(paths, tmp_path):
    run = Runner()
    with pytest.raises(LaunchdError):
        launchd.install(
            paths,
            python=PY,
            run=run,
            agents_dir=tmp_path / "la",
            environ={"PATH": "/usr/bin", "ORCH_X": "sk-ant-oat01-" + "Zq9x" * 10},
            uid=501,
        )
    assert run.calls == [] and not (tmp_path / "la").exists()


def test_uninstall_and_status(paths, tmp_path):
    agents = tmp_path / "la"
    launchd.install(paths, python=PY, run=Runner(), agents_dir=agents, environ=ENV, uid=501)
    run = Runner()
    rep = launchd.uninstall(paths, run=run, agents_dir=agents, uid=501)
    assert run.argvs() == [
        [LAUNCHCTL, "bootout", "gui/501/dev.agent-orchestrator.manager"],
        [LAUNCHCTL, "bootout", "gui/501/dev.agent-orchestrator.watchdog"],
    ]
    assert len(rep.plists) == 2 and not list(agents.glob("*.plist"))

    run = Runner(rc={"print": 113})
    assert launchd.status(run=run, uid=501) == {
        "dev.agent-orchestrator.manager": False,
        "dev.agent-orchestrator.watchdog": False,
    }
    assert run.argvs()[0] == [LAUNCHCTL, "print", "gui/501/dev.agent-orchestrator.manager"]
    assert all(launchd.status(run=Runner(), uid=501).values())


def test_start_detached(paths):
    seen = {}

    class Proc:
        pid = 4242
        returncode = 0

        def communicate(self, timeout=None):
            return ORCH_IMPORTED, b""

    def popen(argv, **kw):
        seen.setdefault("calls", []).append(argv)
        seen["argv"], seen["kw"] = argv, kw
        return Proc()

    assert launchd.start_detached(paths, python=PY, popen=popen, environ=ENV) == 4242
    assert seen["calls"][0] == IMPORT_CHECK  # through the same popen, before the start
    assert seen["argv"] == [PY, "-m", "orch.manager"]
    kw = seen["kw"]
    assert kw["start_new_session"] is True and kw["stdin"] == subprocess.DEVNULL
    # start_detached also keeps SSH_AUTH_SOCK (never written into a plist).
    assert kw["env"] == {**launchd.launch_env(ENV), "SSH_AUTH_SOCK": "/tmp/agent.sock"}
    assert kw["cwd"] == str(paths.state_root)
    assert stat.S_IMODE(os.lstat(launchd.manager_log(paths)).st_mode) == 0o600


# --------------------------------------------------------------------------- stored prefix (owner decision 4)


def _store_prefix(paths, prefix: str) -> None:
    from orch import owner_names

    paths.state_root.mkdir(parents=True, exist_ok=True)
    names = owner_names.OwnerNames(kind="github", name="octo", via="gh")
    owner_names.save_local(paths, owner_names.local_names_for(names, label_prefix=prefix))


def test_check_label_prefix():
    assert launchd.check_label_prefix("io.github.octo") == "io.github.octo"
    for bad in ("", "-x", ".x", "a b", "a/b", "x" * 65, "io.github.x\n"):
        with pytest.raises(LaunchdError) as ei:
            launchd.check_label_prefix(bad)
        assert launchd.LABEL_PREFIX_HINT_KO in ei.value.message_ko


def test_resolve_label_prefix_order(paths):
    assert launchd.resolve_label_prefix(paths) == launchd.DEFAULT_LABEL_PREFIX  # nothing stored
    _store_prefix(paths, "io.github.octo")
    assert launchd.resolve_label_prefix(paths) == "io.github.octo"
    assert launchd.resolve_label_prefix(paths, "com.example") == "com.example"
    assert launchd.resolve_label_prefix(None) == launchd.DEFAULT_LABEL_PREFIX
    with pytest.raises(LaunchdError):
        launchd.resolve_label_prefix(paths, "../evil")


def test_install_uninstall_and_status_use_the_stored_prefix(paths, tmp_path):
    _store_prefix(paths, "io.github.octo")
    agents = tmp_path / "la"
    run = Runner()
    rep = launchd.install(paths, python=PY, run=run, agents_dir=agents, environ=ENV, uid=501)
    mgr = agents / "io.github.octo.agent-orchestrator.manager.plist"
    wd = agents / "io.github.octo.agent-orchestrator.watchdog.plist"
    assert rep.ok and rep.plists == (mgr, wd)
    assert plistlib.loads(mgr.read_bytes())["Label"] == "io.github.octo.agent-orchestrator.manager"
    assert not any("dev." in " ".join(a) for a in run.argvs())

    run = Runner(rc={"print": 113})
    assert launchd.status(run=run, uid=501, paths=paths) == {
        "io.github.octo.agent-orchestrator.manager": False,
        "io.github.octo.agent-orchestrator.watchdog": False,
    }
    run = Runner()
    rep = launchd.uninstall(paths, run=run, agents_dir=agents, uid=501)
    assert run.argvs() == [
        [LAUNCHCTL, "bootout", "gui/501/io.github.octo.agent-orchestrator.manager"],
        [LAUNCHCTL, "bootout", "gui/501/io.github.octo.agent-orchestrator.watchdog"],
    ]
    assert rep.plists == (mgr, wd) and not list(agents.glob("*.plist"))
