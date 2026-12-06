"""Review round 2: agy credits policy reaches the adapter (S31), a state root too long for
the socket is refused before any side effect (S36), and ``python -m orch.cli`` (S45)."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

import pytest

import orch
import orch.manager.__main__ as mm
from cli_fakes import FakeIO, err_of, make_ctx
from orch import problem_codes as pc
from orch.cli.commands import run
from orch.cli.setup import SetupDeps, SetupGuide
from orch.control.init import init as control_init
from orch.human.client import HumanClient, ManagerUnavailable
from orch.human.protocol import Op
from orch.paths import Paths
from test_manager_fakes import World

SRC = Path(orch.__file__).resolve().parents[1]  # the source tree under test


def _g1_codes(adapter) -> list[str]:
    problems = adapter.check_disk_settings('{"useG1Credits": true}')
    return [p.code for p in problems if p.code == pc.G1_CREDITS_ENABLED]


def _set_credits(w: World, on: bool) -> None:
    f = w.paths.control_file("policy.toml")
    text = f.read_text(encoding="utf-8")
    old, new = ("false", "true") if on else ("true", "false")
    f.write_text(
        text.replace(f"allow_google_ai_credits = {old}", f"allow_google_ai_credits = {new}"), encoding="utf-8"
    )


@pytest.fixture
def world():
    root = Path(tempfile.mkdtemp(dir="/tmp", prefix="oc"))  # short: the manager's socket path
    w = World(root)
    try:
        yield w
    finally:
        w.close()
        shutil.rmtree(root, ignore_errors=True)


# --------------------------------------------------------------------------- S31


def test_policy_apply_turns_agy_credits_on_and_off(world):
    w = world
    m = w.start()
    w.apply(m)
    agy = m.adapters["agy"]
    assert agy.allow_google_ai_credits is False and _g1_codes(agy)

    _set_credits(w, True)
    w.apply(m)
    assert agy.allow_google_ai_credits is True and _g1_codes(agy) == []

    _set_credits(w, False)
    w.apply(m)
    assert agy.allow_google_ai_credits is False and _g1_codes(agy)


def test_manager_main_takes_credits_from_the_applied_policy(world, monkeypatch):
    w = world
    first = w.start()
    _set_credits(w, True)
    w.apply(first)
    first.shutdown(timeout=30)

    second = w.manager()
    second.run_forever = lambda: None  # type: ignore[method-assign]
    monkeypatch.setenv("ORCH_CONFIG_HOME", str(w.paths.config_root))
    monkeypatch.setenv("ORCH_STATE_HOME", str(w.paths.state_root))
    monkeypatch.setattr(mm, "build", lambda paths, **kw: second)
    monkeypatch.setattr(mm, "keep_awake", lambda **kw: None)
    monkeypatch.setattr(mm.signal, "signal", lambda *a: None)
    assert mm.main([]) == 0
    assert second.adapters["agy"].allow_google_ai_credits is True
    assert _g1_codes(second.adapters["agy"]) == []


# --------------------------------------------------------------------------- S36


def _long_paths(tmp_path: Path) -> Paths:
    root = tmp_path / ("홈" * 25)
    return Paths(config_root=root / "c", state_root=root / "s")


def test_manager_main_refuses_before_any_side_effect(tmp_path, monkeypatch, capsys):
    paths = _long_paths(tmp_path)
    monkeypatch.setenv("ORCH_CONFIG_HOME", str(paths.config_root))
    monkeypatch.setenv("ORCH_STATE_HOME", str(paths.state_root))

    def no_build(*a, **k):
        raise AssertionError("build must not run")

    monkeypatch.setattr(mm, "build", no_build)
    assert mm.main([]) == mm.EXIT_BAD_STATE_ROOT
    assert "ORCH_STATE_HOME" in capsys.readouterr().err
    assert not paths.state_root.exists()


def test_init_refuses_a_state_root_too_long_for_the_socket(tmp_path):
    paths = _long_paths(tmp_path)
    ctx = make_ctx(paths, interactive=True)
    assert run(["init"], ctx) == 1
    assert "ORCH_STATE_HOME" in err_of(ctx)
    assert not paths.state_root.exists() and not paths.config_root.exists()


def test_setup_guide_stops_at_init(tmp_path):
    paths = _long_paths(tmp_path)
    inits: list = []

    def never(*a, **k):
        raise AssertionError("not reached")

    deps = SetupDeps(
        init=lambda p: inits.append(p) or control_init(p),
        run_attached=never,
        install_launchd=never,
        start_manager=never,
        client=never,
        clock=lambda: 0.0,
        sleep=lambda s: None,
    )
    io = FakeIO([])
    assert SetupGuide(paths, io, deps).run() is False
    assert inits == [] and "ORCH_STATE_HOME" in "".join(io.out)
    assert not paths.state_root.exists()


def test_client_and_status_say_why_the_manager_cannot_answer(tmp_path):
    paths = _long_paths(tmp_path)
    with pytest.raises(ManagerUnavailable) as ei:
        HumanClient(paths.human_socket, timeout=1.0).call(Op.STATUS)
    assert "ORCH_STATE_HOME" in ei.value.message_ko

    control_init(paths)  # a DB to fall back on
    view = make_ctx(paths).backend().view()
    assert not view.live and "ORCH_STATE_HOME" in view.note_ko


# --------------------------------------------------------------------------- S45


def test_python_dash_m_orch_cli_runs(tmp_path):
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(tmp_path),
        "PYTHONPATH": str(SRC),
        "ORCH_CONFIG_HOME": str(tmp_path / "c"),
        "ORCH_STATE_HOME": str(tmp_path / "s"),
    }
    cp = subprocess.run(
        [sys.executable, "-m", "orch.cli", "--help"],
        env=env,
        cwd=str(tmp_path),
        capture_output=True,
        text=True,
        timeout=60,
        stdin=subprocess.DEVNULL,
    )
    assert cp.returncode == 0, cp.stderr
    assert "orch" in cp.stdout
