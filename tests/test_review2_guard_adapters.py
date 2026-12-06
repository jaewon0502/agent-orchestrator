"""Review round 2 (guard), S4: R1's sandboxed commands may not read the person's whole home.

A fixed list of credential paths is never complete (~/.oci, other projects' .env files), so
the R1 sandbox denies the real home and re-opens only the attempt's paths and tool dirs.
"""

from __future__ import annotations

import os
from pathlib import Path

import pytest

from orch.adapters.base import SECRET_HOME_PATHS, Role, home_secret_paths, home_toolchain_paths
from orch.adapters.claude import ClaudeAdapter
from test_adapter_claude import GITCFG, HOME, SOURCE_ENV, TMP, WORK, settings_of, spec


def _home(tmp_path: Path) -> Path:
    home = tmp_path / "home"
    for rel in (
        ".local/bin",
        ".local/share/uv/tools",
        ".local/share/uv/python",
        ".local/share/uv/credentials",
        ".local/state/agent-orchestrator",
        ".config/agent-orchestrator",
        ".oci",
        ".ssh/bin",
        "tools/bin",
        "Desktop/other-project",
    ):
        (home / rel).mkdir(parents=True)
    (home / "Desktop/other-project/.env").write_text("TOKEN=x\n")
    return home


def _adapter(home: Path) -> ClaudeAdapter:
    protected = (home / ".config/agent-orchestrator", home / ".local/state/agent-orchestrator")
    secrets = tuple(p for p in home_secret_paths(home) if os.path.lexists(p))
    return ClaudeAdapter(protected_dirs=protected, secret_paths=secrets, user_home=home)


def _fs(adapter: ClaudeAdapter, role: Role = Role.R1, **kw) -> dict:
    return settings_of(adapter.build_launch(spec(role, **kw)))


def test_r1_sandbox_denies_the_whole_home_and_reopens_tool_dirs(tmp_path):
    home = _home(tmp_path)
    path = os.pathsep.join(
        [str(home / "tools/bin"), str(home / ".ssh/bin"), str(home), "relative/bin", "/usr/bin", "/bin"]
    )
    adapter = _adapter(home)
    fs = _fs(adapter, source_env={**SOURCE_ENV, "PATH": path})["sandbox"]["filesystem"]
    assert str(home) in fs["denyRead"]
    assert str(home / ".oci") in fs["denyRead"]
    assert fs["allowRead"] == [
        str(WORK),
        str(TMP),
        str(HOME),
        str(GITCFG),
        str(home / ".local/bin"),
        str(home / ".local/share/uv/python"),
        str(home / ".local/share/uv/tools"),
        str(home / "tools/bin"),
    ]
    assert str(home / ".local/share/uv/credentials") in fs["denyRead"]
    # Nothing re-opened reaches the other project's .env, a credential dir or the manager's dirs.
    for p in fs["allowRead"]:
        assert not (home / "Desktop/other-project/.env").is_relative_to(p)
        assert not (home / ".local/share/uv/credentials").is_relative_to(p)
        assert not Path(p).is_relative_to(home / ".ssh") and Path(p) != home
    assert adapter.precheck(adapter.build_launch(spec(Role.R1))) == []


def test_r1_workdir_under_the_home_is_reopened_not_skipped(tmp_path):
    # Production layout: the worktree and attempt dirs live under the manager's state dir.
    home = _home(tmp_path)
    state = home / ".local/state/agent-orchestrator"
    work, attempt = state / "worktrees/a1", state / "attempts/a1"
    fs = _fs(
        _adapter(home),
        workdir=work,
        home=attempt / "home",
        tmpdir=attempt / "tmp",
        state_dir=attempt / "state",
        git_config_global=state / "gitconfig",
    )["sandbox"]["filesystem"]
    assert str(home) in fs["denyRead"] and str(state) in fs["denyRead"]
    assert fs["allowRead"][:4] == [
        str(work),
        str(attempt / "tmp"),
        str(attempt / "home"),
        str(state / "gitconfig"),
    ]


def test_r1_workdir_holding_the_home_gets_no_home_deny(tmp_path):
    adapter = ClaudeAdapter(protected_dirs=(), user_home=WORK / "h")
    fs = _fs(adapter)["sandbox"]["filesystem"]
    assert str(WORK / "h") not in fs["denyRead"]
    assert fs["allowRead"] == [str(WORK), str(TMP), str(HOME), str(GITCFG)]


@pytest.mark.parametrize("role", [Role.R0, Role.COMMANDER])
def test_home_deny_is_only_for_the_r1_sandbox(tmp_path, role):
    home = _home(tmp_path)
    s = _fs(_adapter(home), role)
    assert "sandbox" not in s
    assert f"Read(/{home}/**)" not in s["permissions"].get("deny", [])


def test_default_user_home_is_the_managers_home():
    assert ClaudeAdapter().user_home == Path(os.path.abspath(Path.home()))


def test_secret_list_covers_the_reported_credential_stores(tmp_path):
    for rel in (
        ".oci",
        ".config/github-copilot",
        ".config/doctl",
        ".m2/settings.xml",
        ".gradle/gradle.properties",
        ".local/share/uv/credentials",
    ):
        assert rel in SECRET_HOME_PATHS
    assert tmp_path / ".oci" in home_secret_paths(tmp_path)


def test_toolchain_paths_skip_missing_and_denied_dirs(tmp_path):
    home = _home(tmp_path)
    got = home_toolchain_paths(
        home,
        f"{home / '.local'}:{home / 'missing/bin'}:{tmp_path}",
        denied=(home / ".local/state/agent-orchestrator",),
    )
    # .local holds a denied dir; a missing dir and a dir outside (or above) the home are left out.
    assert got == (home / ".local/bin", home / ".local/share/uv/python", home / ".local/share/uv/tools")
