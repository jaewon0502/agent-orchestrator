"""Tests for orch.agyhome: agy login homes (owner decision 2026-12-07, DESIGN §6.3, §19.1).

No real agy runs here: the account-query runner is driven by a small Python child that
prints what the recorded agy 1.5.25 printed (tests/fixtures/recorded/agy-1.5.25/*.stderr.txt).
"""

from __future__ import annotations

import json
import os
import stat
import subprocess
import sys
import time
from pathlib import Path

import pytest

from orch import agyhome
from orch.adapters import agy as agy_mod
from orch.paths import Paths

# Frozen agy 1.5.25 recordings; a paid rerun writes recorded/agy/ instead.
RECORDED = Path(__file__).resolve().parent / "fixtures" / "recorded" / "agy-1.5.25"
USAGE_JSON = json.dumps(
    {
        "status": "SUCCESS",
        "command": {
            "name": "usage",
            "data": {"groups": [{"name": "g", "buckets": [{"window": "weekly", "remaining_fraction": 0.4}]}]},
        },
    }
)


def _mode(p: Path) -> int:
    return stat.S_IMODE(os.lstat(p).st_mode)


# --------------------------------------------------------------------------- the homes


def test_ensure_login_home_makes_private_dirs_and_tightens_the_parent(tmp_path):
    parent = tmp_path / "agy-homes"
    parent.mkdir(mode=0o755)
    os.chmod(parent, 0o755)
    home = agyhome.ensure_login_home(parent / "1")
    assert home == parent / "1" and home.is_dir()
    assert _mode(home) == 0o700 and _mode(parent) == 0o700
    assert agyhome.home_ready(home)
    assert agyhome.ensure_login_home(home) == home  # again: no change


def test_ensure_login_home_before_orch_init_makes_every_missing_parent_private(tmp_path):
    # `orch-p0 agy-login` may come before `orch init`: the state root it creates is 0700 too.
    os.chmod(tmp_path, 0o755)
    paths = Paths(tmp_path / "c", tmp_path / "s" / "state")
    old = os.umask(0o022)
    try:
        home = agyhome.ensure_login_home(paths.agy_home(1))
    finally:
        os.umask(old)
    for d in (tmp_path / "s", paths.state_root, paths.agy_homes, home):
        assert _mode(d) == 0o700, d
    assert _mode(tmp_path) == 0o755  # an existing parent is left alone


@pytest.mark.parametrize("kind", ["symlink", "file"])
def test_ensure_login_home_refuses_a_symlink_or_a_file(tmp_path, kind):
    (tmp_path / "agy-homes").mkdir(mode=0o700)
    home = tmp_path / "agy-homes" / "1"
    if kind == "symlink":
        (tmp_path / "elsewhere").mkdir()
        home.symlink_to(tmp_path / "elsewhere")
    else:
        home.write_text("x")
    with pytest.raises((agyhome.LoginHomeUnsafe, FileExistsError)):
        agyhome.ensure_login_home(home)
    assert not agyhome.home_ready(home)


def test_ensure_login_home_refuses_another_owner(tmp_path):
    home = tmp_path / "agy-homes" / "1"
    with pytest.raises(agyhome.LoginHomeUnsafe):
        agyhome.ensure_login_home(home, uid=os.getuid() + 1)
    assert not agyhome.home_ready(home, uid=os.getuid() + 1)


def test_home_number_and_login_homes(tmp_path):
    paths = Paths(tmp_path / "c", tmp_path / "s")
    assert agyhome.login_homes(paths) == (paths.agy_home(1),)
    assert agyhome.login_homes(paths, 2) == (paths.agy_home(1), paths.agy_home(2))
    assert agyhome.home_number(paths, paths.agy_home(3)) == 3
    assert agyhome.home_number(paths, tmp_path) is None
    assert agyhome.home_number(paths, paths.agy_homes / "x") is None


def test_agy_env_holds_only_what_agy_needs(tmp_path):
    environ = {"PATH": "/p", "LANG": "C", "SECRET_TOKEN": "x", "HOME": "/person", "TERM": "vt100"}
    env = agyhome.agy_env(tmp_path, environ)
    assert env == {"PATH": "/p", "HOME": str(tmp_path), "LANG": "C", **agy_mod.AUTOUPDATE_ENV}
    assert agyhome.agy_env(tmp_path, environ, interactive=True)["TERM"] == "vt100"


# --------------------------------------------------------------------------- the login


def test_run_login_starts_agy_interactively_in_the_home(tmp_path):
    home = tmp_path / "agy-homes" / "1"
    calls: list[tuple[list[str], dict]] = []

    def run(argv, **kw):
        calls.append((list(argv), kw))
        return subprocess.CompletedProcess(argv, 0)

    environ = {"PATH": "/usr/bin:/bin", "HOME": "/person", "SECRET_TOKEN": "x"}
    assert agyhome.run_login("/bin/agy", home, environ=environ, run=run) == 0
    ((argv, kw),) = calls
    assert argv == ["/bin/agy"] and kw["cwd"] == str(home) and kw["check"] is False
    assert kw["env"]["HOME"] == str(home) and "SECRET_TOKEN" not in kw["env"]
    assert "stdout" not in kw and "stderr" not in kw and "stdin" not in kw  # the person's terminal
    assert _mode(home) == 0o700
    plan = agyhome.login_plan_ko("/bin/agy", home, 1)
    assert any(str(home) in line for line in plan)
    assert any("프롬프트는 입력하지 말고" in line for line in plan)
    assert any("토큰을 읽지 않습니다" in line for line in plan)


# --------------------------------------------------------------------------- the free status check


def _child(tmp_path: Path, body: str) -> list[str]:
    script = tmp_path / "child.py"
    script.write_text(body, encoding="utf-8")
    return [sys.executable, "-I", "-S", str(script)]


def test_account_query_stops_agy_at_the_login_prompt(tmp_path):
    """agy 1.5.25 waits 60 s for an OAuth code in a home that is not logged in: the
    runner stops it as soon as the prompt shows (recorded text)."""
    prompt = (RECORDED / "agy-home-mode-fresh.stderr.txt").read_text(encoding="utf-8").split("Or, paste")[0]
    argv = _child(
        tmp_path,
        f"import sys, time\nsys.stderr.write({prompt!r})\nsys.stderr.flush()\ntime.sleep(30)\n",
    )
    started = time.monotonic()
    cp = agyhome.run_account_query(argv, capture_output=True, timeout=20, stdin=subprocess.DEVNULL)
    assert time.monotonic() - started < 10
    assert cp.returncode != 0 and b"Authentication required" in cp.stderr
    state, _ = agy_mod.classify_usage_run(cp.returncode, cp.stdout.decode(), cp.stderr.decode())
    assert state == "auth"


def test_account_query_kills_the_group_on_timeout(tmp_path):
    argv = _child(tmp_path, "import time\ntime.sleep(30)\n")
    started = time.monotonic()
    with pytest.raises(subprocess.TimeoutExpired):
        agyhome.run_account_query(argv, capture_output=True, timeout=0.5, stdin=subprocess.DEVNULL)
    assert time.monotonic() - started < 10


def test_account_query_returns_the_output_of_a_normal_run(tmp_path):
    argv = _child(tmp_path, f"import sys\nsys.stdout.write({USAGE_JSON!r})\n")
    cp = agyhome.run_account_query(
        argv, capture_output=True, timeout=20, stdin=subprocess.DEVNULL, check=False
    )
    assert cp.returncode == 0 and json.loads(cp.stdout) == json.loads(USAGE_JSON)


def test_home_status_reads_the_free_usage_run(tmp_path):
    home = agyhome.ensure_login_home(tmp_path / "agy-homes" / "1")
    seen: list[tuple[list[str], dict]] = []

    def answer(code=0, out="", err="", exc=None):
        def run(argv, **kw):
            seen.append((list(argv), kw))
            if exc is not None:
                raise exc
            return subprocess.CompletedProcess(argv, code, out.encode(), err.encode())

        return run

    environ = {"PATH": "/usr/bin:/bin", "HOME": "/person"}
    ok = agyhome.home_status("/bin/agy", home, environ=environ, run=answer(out=USAGE_JSON))
    assert ok.ok and ok.home == home
    (argv, kw) = seen[-1]
    assert argv == list(agy_mod.AgyAdapter.usage_argv("/bin/agy"))
    assert kw["env"]["HOME"] == str(home) and kw["cwd"] == str(home) and kw["stdin"] is subprocess.DEVNULL
    prompt = (RECORDED / "agy-home-mode-fresh.stderr.txt").read_text(encoding="utf-8")
    assert agyhome.home_status("/bin/agy", home, environ=environ, run=answer(1, err=prompt)).state == "auth"
    late = answer(exc=subprocess.TimeoutExpired(["agy"], 60))
    assert agyhome.home_status("/bin/agy", home, environ=environ, run=late).state == "error"
    broken = answer(exc=PermissionError(13, "denied"))
    assert agyhome.home_status("/bin/agy", home, environ=environ, run=broken).state == "error"
    n = len(seen)
    missing = agyhome.home_status("/bin/agy", tmp_path / "agy-homes" / "2", environ=environ, run=answer())
    assert missing.state == "auth" and "로그인 홈이 아직 없습니다" in missing.reason_ko
    assert len(seen) == n  # no agy run for a home that does not exist
