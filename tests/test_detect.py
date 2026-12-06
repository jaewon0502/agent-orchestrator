"""Tests for orch.adapters.detect (DESIGN §4.7, §14 P0). Fake CLIs only, except one opt-in live test."""

from __future__ import annotations

import os
import shutil
import subprocess
import time
from dataclasses import replace
from pathlib import Path

import pytest

from orch import problem_codes as pc
from orch.adapters import detect as d
from orch.adapters.base import Capability

FAKES = Path(__file__).parent / "fakes_detect"


def cap(**over) -> Capability:
    base = dict(
        harness="fake",
        auth_check_point="init_event",
        auth_concurrency="unknown",
        credential_delivery="none",
        serving_model_visible=False,
        limit_signals=(),
        commander_tool_lock="none",
        halts_without_sandbox=None,
        cache_ttl_s=None,
        catalog_cmd=None,
        tested_versions=">=2.1.336,<2.2",
        required_flags=("--print", "--output-format"),
        autoupdate_env={"DISABLE_AUTOUPDATER": "1"},
    )
    base.update(over)
    return Capability(**base)


@pytest.fixture
def bindir(tmp_path: Path) -> Path:
    b = tmp_path / "bin"
    b.mkdir()
    for f in FAKES.glob("synthetic_*"):
        dst = b / f.name
        shutil.copyfile(f, dst)
        dst.chmod(0o755)
    return b


def codes(det) -> list[str]:
    out = [p.code for p in det.problems]
    assert set(out) <= pc.DETECT, f"not detection codes: {set(out) - pc.DETECT}"
    return out


def test_in_range_with_required_flags(bindir: Path):
    det = d.detect(cap(), str(bindir / "synthetic_claude"))
    assert det.ok, det.problems
    assert det.version == "2.1.336"
    assert det.in_tested_range
    assert det.missing_flags == ()
    assert {"--print", "-p", "--output-format", "--safe-mode", "--strict-mcp-config"} <= det.flags
    assert det.exe == os.path.realpath(bindir / "synthetic_claude")


def test_out_of_range_refuses(bindir: Path):
    det = d.detect(cap(tested_versions=">=2.2,<2.3"), str(bindir / "synthetic_claude"))
    assert not det.ok
    assert det.version == "2.1.336"
    assert not det.in_tested_range
    assert codes(det) == [d.VERSION_OUT_OF_RANGE]
    assert "refuse to start" in det.problems[0].detail


def test_allowed_set_accepts_a_followed_version(bindir: Path):
    """A version orch followed after its free checks (orch.cliver) passes; nothing else changes."""
    exe = str(bindir / "synthetic_claude")
    c = cap(tested_versions=">=2.2,<2.3")
    det = d.detect(c, exe, allowed_versions={"2.1.336"})
    assert det.ok, det.problems
    assert det.in_allowed_set and not det.in_tested_range
    # Not in the set: still refused.
    det = d.detect(c, exe, allowed_versions={"2.1.337"})
    assert codes(det) == [d.VERSION_OUT_OF_RANGE] and not det.in_allowed_set
    # Other refusals stay.
    det = d.detect(replace(c, required_flags=("--print", "--nope")), exe, allowed_versions={"2.1.336"})
    assert codes(det) == [d.MISSING_FLAGS] and det.in_allowed_set
    det = d.detect(replace(c, tested_versions="~2"), exe, allowed_versions={"2.1.336"})
    assert codes(det) == [d.TESTED_VERSIONS_INVALID] and not det.in_allowed_set
    # Inside the tested range the set plays no part.
    det = d.detect(cap(), exe, allowed_versions={"2.1.336"})
    assert det.ok and det.in_tested_range and not det.in_allowed_set


def test_missing_required_flag(bindir: Path):
    det = d.detect(cap(required_flags=("--print", "--no-such-flag")), str(bindir / "synthetic_claude"))
    assert det.missing_flags == ("--no-such-flag",)
    assert codes(det) == [d.MISSING_FLAGS]
    assert det.in_tested_range


def test_help_on_stderr_and_subcommand_flags(bindir: Path):
    c = cap(
        tested_versions=">=1.5.24,<1.6",
        required_flags=("--json-schema", "--settings", "-p", "usage --json"),
        autoupdate_env={"AGY_CLI_DISABLE_AUTO_UPDATE": "true"},
    )
    det = d.detect(c, str(bindir / "synthetic_agy"), extra_help=[("usage", "--help")])
    assert det.ok, det.problems
    assert det.version == "1.5.24"
    assert "usage --json" in det.flags
    # A sub-command flag never satisfies a top-level requirement.
    assert "--json" not in det.flags
    missing = d.detect(replace(c, required_flags=("--json",)), str(bindir / "synthetic_agy"))
    assert missing.missing_flags == ("--json",)


def test_nonzero_exit(bindir: Path):
    det = d.detect(cap(tested_versions=">=3,<4", required_flags=()), str(bindir / "synthetic_bad_exit"))
    assert codes(det) == [d.NONZERO_EXIT]
    assert "--help" in det.problems[0].detail and "exited 2" in det.problems[0].detail
    assert det.version == "3.0.0"


def test_version_unparsable(bindir: Path):
    det = d.detect(cap(required_flags=()), str(bindir / "synthetic_no_version"))
    assert det.version is None
    assert not det.in_tested_range
    assert codes(det) == [d.VERSION_UNPARSABLE]
    # Its help is only "Usage: nover [--print]": a usage line is not the option column.
    assert "--print" not in det.flags


def test_flag_only_mentioned_in_a_description_is_missing(bindir: Path):
    """Strict help parsing (§4.7): a mention inside another option's text is not support."""
    help_text = (
        b"Options:\n"
        b"  -p, --print              Print and exit (pair with --json-schema\n"
        b"                           --output-format=stream-json for JSON)\n"
        b"  --model <model>          Model for the session\n"
    )

    def fake_run(argv, **kw):
        out = b"2.1.336 (Claude Code)\n" if argv[1:] == ["--version"] else help_text
        return subprocess.CompletedProcess(argv, 0, out, b"")

    c = cap(required_flags=("-p", "--model", "--json-schema", "--output-format"))
    det = d.detect(c, str(bindir / "synthetic_claude"), run=fake_run)
    assert det.missing_flags == ("--json-schema", "--output-format")
    assert codes(det) == [d.MISSING_FLAGS]
    assert det.flags == {"-p", "--print", "--model"}


def test_timeout_kills_process_group(tmp_path: Path):
    pidfile = tmp_path / "child.pids"
    sleeper = tmp_path / "sleeper"
    sleeper.write_text(f'#!/bin/sh\nsleep 30 &\necho $! >> "{pidfile}"\nwait\n')
    sleeper.chmod(0o755)
    t0 = time.monotonic()
    # Two invocations (--version, --help), each killed at timeout_s.
    det = d.detect(cap(), str(sleeper), timeout_s=2.0)
    assert time.monotonic() - t0 < 10
    assert codes(det)[:2] == [d.TIMEOUT, d.TIMEOUT]
    assert d.MISSING_FLAGS in codes(det)
    assert det.version is None
    pids = [int(p) for p in pidfile.read_text().split()]
    # Under load the group can be killed before `echo $!` in one invocation.
    assert 1 <= len(pids) <= 2
    deadline = time.monotonic() + 3
    alive = pids
    while alive and time.monotonic() < deadline:
        alive = [p for p in alive if _alive(p)]
        time.sleep(0.05)
    assert not alive, "grandchild outlived detection"


def _alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:  # pid reused by another user's process
        return False
    return True


def test_missing_exe(tmp_path: Path):
    det = d.detect(cap(), str(tmp_path / "nope"))
    assert codes(det) == [d.EXE_MISSING]
    assert det.missing_flags == ("--print", "--output-format")
    assert det.version is None and not det.in_tested_range

    det = d.detect(cap(), "definitely-not-a-cli-7f3a", env_path=str(tmp_path))
    assert codes(det) == [d.EXE_MISSING]


def test_not_executable(tmp_path: Path):
    f = tmp_path / "plain"
    f.write_text("#!/bin/sh\necho 1.0.0\n")
    f.chmod(0o644)
    assert codes(d.detect(cap(), str(f))) == [d.EXE_NOT_EXECUTABLE]
    assert codes(d.detect(cap(), str(tmp_path))) == [d.EXE_NOT_EXECUTABLE]


def test_relative_paths_refused(bindir: Path, monkeypatch: pytest.MonkeyPatch):
    monkeypatch.chdir(bindir.parent)
    assert codes(d.detect(cap(), "bin/synthetic_claude")) == [d.EXE_RELATIVE]
    assert codes(d.detect(cap(), "./bin/synthetic_claude")) == [d.EXE_RELATIVE]
    # A bare name found only through a relative PATH entry is refused too.
    assert codes(d.detect(cap(), "synthetic_claude", env_path="bin")) == [d.EXE_RELATIVE]


def test_bare_name_resolved_on_path_and_symlink_followed(bindir: Path, tmp_path: Path):
    links = tmp_path / "links"
    links.mkdir()
    (links / "claude").symlink_to(bindir / "synthetic_claude")
    det = d.detect(cap(), "claude", env_path=f"{links}{os.pathsep}/usr/bin{os.pathsep}/bin")
    assert det.ok, det.problems
    assert det.exe == os.path.realpath(bindir / "synthetic_claude")


def test_minimal_env_no_stdin_fresh_home(monkeypatch: pytest.MonkeyPatch, bindir: Path):
    monkeypatch.setenv("ANTHROPIC_API_KEY", "not-a-real-key-for-tests")
    calls = []

    def fake_run(argv, **kw):
        home = Path(kw["env"]["HOME"])
        calls.append((argv, kw, home.is_dir() and not any(home.iterdir())))
        out = (
            b"2.1.336 (Claude Code)\n" if argv[1:] == ["--version"] else b"  -p, --print\n  --output-format\n"
        )
        return subprocess.CompletedProcess(argv, 0, out, b"")

    det = d.detect(
        cap(autoupdate_env={"DISABLE_AUTOUPDATER": "1"}),
        str(bindir / "synthetic_claude"),
        run=fake_run,
        timeout_s=7,
        env_path="/usr/bin:/bin",
    )
    assert det.ok, det.problems
    assert [c[0][1:] for c in calls] == [["--version"], ["--help"]]
    for argv, kw, home_was_empty in calls:
        assert argv[0] == det.exe
        assert set(kw["env"]) == {"PATH", "HOME", "DISABLE_AUTOUPDATER"}
        assert kw["env"]["PATH"] == "/usr/bin:/bin"
        assert kw["stdin"] is subprocess.DEVNULL
        assert kw["timeout"] == 7
        assert kw["cwd"] == kw["env"]["HOME"]
        assert home_was_empty
    assert not Path(calls[0][1]["env"]["HOME"]).exists(), "temporary HOME not removed"


def test_launch_failure_and_invalid_spec(bindir: Path):
    def boom(argv, **kw):
        raise PermissionError(13, "Permission denied")

    det = d.detect(cap(), str(bindir / "synthetic_claude"), run=boom)
    assert codes(det)[:2] == [d.EXE_LAUNCH_FAILED, d.EXE_LAUNCH_FAILED]

    det = d.detect(cap(tested_versions="~2.1"), str(bindir / "synthetic_claude"))
    assert d.TESTED_VERSIONS_INVALID in codes(det)
    assert not det.in_tested_range


def test_nonzero_detail_is_redacted(bindir: Path):
    token = "sk-ant-" + "oat01-" + "Zq8" * 10

    def leaky(argv, **kw):
        if argv[1:] == ["--version"]:
            return subprocess.CompletedProcess(argv, 0, b"2.1.336\n", b"")
        return subprocess.CompletedProcess(argv, 1, b"", f"bad token {token}\n".encode())

    det = d.detect(cap(required_flags=()), str(bindir / "synthetic_claude"), run=leaky)
    assert codes(det) == [d.NONZERO_EXIT]
    assert token not in det.problems[0].detail
    assert "[REDACTED:anthropic_oauth_token]" in det.problems[0].detail


def test_help_snapshot_notices_changes(bindir: Path):
    c = cap(tested_versions=">=1.5.24,<1.6", required_flags=())
    exe = str(bindir / "synthetic_agy")
    first = d.help_snapshot(d.probe(c, exe, extra_help=[("usage", "--help")]))
    again = d.help_snapshot(d.probe(c, exe, extra_help=[("usage", "--help")]))
    assert set(first) == {"--help", "usage --help"}
    assert all(v.startswith("sha256:") for v in first.values())
    assert d.help_changes(first, again) == ()

    script = bindir / "synthetic_agy"
    script.write_text(script.read_text().replace("--print-timeout", "--print-deadline"))
    changed = d.help_snapshot(d.probe(c, exe, extra_help=[("usage", "--help")]))
    assert d.help_changes(first, changed) == ("--help",)
    assert d.help_changes(first, {"--help": first["--help"]}) == ("usage --help",)


@pytest.mark.skipif(os.environ.get("ORCH_LIVE_DETECT") != "1", reason="opt-in: set ORCH_LIVE_DETECT=1")
@pytest.mark.parametrize("name", ["claude", "agy"])
def test_live_version_parses(name: str):
    """Runs only the free `<cli> --version` and `<cli> --help` (§19.4 item 2)."""
    if shutil.which(name) is None:
        pytest.skip(f"{name} not installed")
    autoupdate = {"claude": {"DISABLE_AUTOUPDATER": "1"}, "agy": {"AGY_CLI_DISABLE_AUTO_UPDATE": "true"}}
    det = d.detect(
        cap(harness=name, tested_versions=">=0.0.0", required_flags=(), autoupdate_env=autoupdate[name]),
        name,
        timeout_s=30,
    )
    assert det.version is not None, det.problems
