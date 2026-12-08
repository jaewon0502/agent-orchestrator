"""Review fixes in orch.adapters (R6 secret paths, R73 agy version in init)."""

from __future__ import annotations

import os
from pathlib import Path

import pytest

from orch import problem_codes as pc
from orch.adapters import agy as agy_mod
from orch.adapters.agy import AgyAdapter
from orch.adapters.base import SECRET_HOME_PATHS, Role, home_secret_paths
from orch.adapters.claude import ClaudeAdapter
from test_adapter_agy import init_from, make_spec
from test_adapter_agy import settings_of as agy_settings
from test_adapter_claude import PROTECTED, settings_of, spec

# ---------------------------------------------------------------------------
# R73: an agy updated in place to an untested version is refused at init


def test_agy_init_version_outside_the_tested_range_is_refused(tmp_path):
    agy = AgyAdapter(login_home=tmp_path / "agy-home")
    s = make_spec(tmp_path)
    launch = agy.build_launch(s)
    fields = dict(permission_mode="accept-edits", cwd=str(s.workdir), mcp_servers=[])
    for tested in ("1.5.24", "1.5.25"):
        assert agy.check_init(init_from(agy, version=tested, **fields), launch) == [], tested
    bad = agy.check_init(init_from(agy, version="1.5.26", **fields), launch)
    assert [(p.code, p.detail) for p in bad] == [(pc.CLI_VERSION_UNTESTED, "1.5.26")]
    # A value without X.Y.Z (a protocol number, say) or none at all is not refused until P0
    # confirms the field (P0-CONFIRM); an X.Y.Z out of range always is.
    for other in ("garbage", "1", "v2"):
        assert agy.check_init(init_from(agy, version=other, **fields), launch) == [], other
    bad = agy.check_init(init_from(agy, version="agy 1.6.0", **fields), launch)
    assert [p.code for p in bad] == [pc.CLI_VERSION_UNTESTED]
    assert agy.check_init(init_from(agy, **fields), launch) == []
    assert agy_mod.TESTED_VERSIONS == ">=1.5.24,<=1.5.25"


# ---------------------------------------------------------------------------
# R6: the person's credential files are denied to the workers' file tools and sandbox


def test_home_secret_paths_lists_credentials_and_symlink_targets(tmp_path):
    home = tmp_path / "home"
    (home / ".ssh").mkdir(parents=True)
    real_aws = tmp_path / "vault" / "aws"
    real_aws.mkdir(parents=True)
    (home / ".aws").symlink_to(real_aws)
    key = tmp_path / "keys" / "vm_ed25519"
    paths = home_secret_paths(home, skip=(".gemini",), extra=(key,))
    ab = Path(os.path.abspath(home))
    for rel in (".ssh", ".aws", ".config/gh", ".netrc", ".git-credentials", ".docker", ".kube"):
        assert ab / rel in paths
    assert ab / ".gemini" not in paths
    assert Path(os.path.realpath(real_aws)) in paths  # the link's target too
    assert Path(os.path.abspath(key)) in paths
    assert len(paths) == len(set(paths))
    assert ".ssh" in SECRET_HOME_PATHS and ".aws" in SECRET_HOME_PATHS


@pytest.mark.parametrize("role", [Role.R0, Role.R1])
def test_claude_denies_secret_paths(role):
    secrets = (Path("/Users/u/.ssh"), Path("/Users/u/.aws"), Path("/Users/u/.netrc"))
    adapter = ClaudeAdapter(protected_dirs=PROTECTED, secret_paths=secrets)
    launch = adapter.build_launch(spec(role))
    s = settings_of(launch)
    deny = s["permissions"]["deny"]
    for p in secrets:
        assert f"Read(/{p})" in deny and f"Read(/{p}/**)" in deny
    if role is Role.R1:
        deny_read = s["sandbox"]["filesystem"]["denyRead"]
        assert all(str(p) in deny_read for p in secrets)
    assert adapter.precheck(launch) == []


def test_claude_without_secret_paths_is_unchanged():
    plain = settings_of(ClaudeAdapter(protected_dirs=PROTECTED).build_launch(spec(Role.R1)))
    assert not any(".ssh" in r for r in plain["permissions"]["deny"])


def test_claude_secret_path_holding_the_workdir_gets_no_blanket_deny():
    # A secret path above the workdir would lock the worker out of its own files.
    adapter = ClaudeAdapter(protected_dirs=PROTECTED, secret_paths=(Path("/orch-test"),))
    s = settings_of(adapter.build_launch(spec(Role.R1)))
    assert "Read(//orch-test/**)" not in s["permissions"]["deny"]
    assert "/orch-test" not in s["sandbox"]["filesystem"]["denyRead"]


@pytest.mark.parametrize("role", [Role.R0, Role.R1])
def test_agy_denies_secret_paths_to_the_file_tools(tmp_path, role):
    secrets = (Path("/Users/u/.ssh"), Path("/Users/u/.config/gh"))
    agy = AgyAdapter(secret_paths=secrets, login_home=tmp_path / "agy-home")
    launch = agy.build_launch(make_spec(tmp_path, role=role))
    deny = agy_settings(launch)["permissions"]["deny"]
    for p in secrets:
        assert f"read_file({p})" in deny and f"read_file({p}/**)" in deny
    assert agy.precheck(launch) == []
