"""orch.owner_names (owner decision 4, 2026-12-06): detection order and fallbacks, the
stored names, and the setup wiring in orch.cli.commands. Fake runners only: gh, scutil
and agy never run."""

from __future__ import annotations

import io
import json
import os
import plistlib
import stat
import subprocess
from pathlib import Path

import pytest

from cli_fakes import FakeIO, import_check_stdout, make_ctx, short_paths
from orch import owner_names
from orch.cli import commands
from orch.cli.setup import STATE_FILE, load_state, popen_runner, save_state
from orch.gitops import DEFAULT_IDENTITY, MANAGER_EMAIL, MANAGER_NAME, CommitIdentity
from orch.owner_names import LocalNames, OwnerNames
from orch.paths import Paths

GH = "/fake/bin/gh"
GIT = "/fake/bin/git"


@pytest.fixture
def paths():
    with short_paths() as pp:
        pp.state_root.mkdir(parents=True)
        yield pp


class Run:
    """Fake runner keyed by the program's base name: (rc, stdout) or an exception."""

    def __init__(self, answers: dict) -> None:
        self.answers = answers
        self.calls: list[tuple[list[str], dict]] = []

    def __call__(self, argv, **kw):
        self.calls.append((list(argv), kw))
        ans = self.answers.get(os.path.basename(argv[0]))
        if ans is None:
            raise AssertionError(f"unexpected command {argv!r}")
        if isinstance(ans, BaseException):
            raise ans
        rc, out = ans
        return subprocess.CompletedProcess(argv, rc, out.encode(), b"")

    def programs(self) -> list[str]:
        return [os.path.basename(a[0]) for a, _ in self.calls]


def which_of(*present: str):
    table = {"gh": GH, "git": GIT}

    def which(name, path=None):
        return table[name] if name in present else None

    return which


ENV = {"PATH": "/fake/bin", "HOME": "/nonexistent-home", "GH_HOST": "ghe.example", "TERM": "xterm"}


# --------------------------------------------------------------------------- detection order


def test_gh_login_first_with_no_prompt_and_a_time_limit():
    run = Run({"gh": (0, "Octo-Cat\n")})
    names = owner_names.detect(run=run, environ=ENV, which=which_of("gh", "git"), platform="darwin")
    assert names == OwnerNames(kind="github", name="Octo-Cat", via="gh")
    ((argv, kw),) = run.calls
    assert argv == [GH, "api", "--hostname", "github.com", "user", "--jq", ".login"]
    assert kw["timeout"] == 10.0 and kw["stdin"] == subprocess.DEVNULL
    assert kw["env"]["GH_PROMPT_DISABLED"] == "1"
    assert "GH_HOST" not in kw["env"] and "TERM" not in kw["env"]
    assert kw["env"]["HOME"] == "/nonexistent-home"
    assert names.label_prefix == "io.github.octo-cat"
    assert names.identity == CommitIdentity("Octo-Cat", "Octo-Cat@users.noreply.github.com")


@pytest.mark.parametrize(
    "gh_answer",
    [(1, ""), (0, "not a login!\n"), (0, "a" * 40), (0, "-dash"), (0, "two\nlines"), OSError(2, "gone")],
)
def test_git_config_when_gh_gives_nothing_usable(gh_answer):
    run = Run({"gh": gh_answer, "git": (0, "octo\n")})
    names = owner_names.detect(run=run, environ=ENV, which=which_of("gh", "git"), platform="darwin")
    assert names == OwnerNames(kind="github", name="octo", via="git config")
    assert run.programs() == ["gh", "git"]
    git_argv, git_kw = run.calls[1]
    assert git_argv == [GIT, "config", "--global", "--get", "github.user"]
    assert git_kw["env"]["GIT_CONFIG_NOSYSTEM"] == "1"


def test_gh_only_when_it_is_on_path():
    run = Run({"git": (0, "octo")})
    names = owner_names.detect(run=run, environ=ENV, which=which_of("git"), platform="darwin")
    assert names.via == "git config" and run.programs() == ["git"]


def test_computer_name_from_scutil_on_macos():
    run = Run({"gh": (1, ""), "git": (1, ""), "scutil": (0, "Desk_Mac 2\n")})
    names = owner_names.detect(
        run=run, environ=ENV, which=which_of("gh", "git"), platform="darwin", hostname=lambda: "x"
    )
    assert names == OwnerNames(kind="computer", name="desk-mac-2", via="scutil")
    assert run.calls[-1][0] == ["/usr/sbin/scutil", "--get", "LocalHostName"]
    assert names.label_prefix == "local.desk-mac-2"
    assert names.identity == CommitIdentity("desk-mac-2", "orch@desk-mac-2.local")


def test_hostname_before_the_first_dot_elsewhere_or_when_scutil_fails():
    run = Run({"scutil": subprocess.TimeoutExpired(["scutil"], 5)})
    names = owner_names.detect(
        run=run, environ=ENV, which=which_of(), platform="darwin", hostname=lambda: "Build-Box.example.org"
    )
    assert names == OwnerNames(kind="computer", name="build-box", via="hostname")
    linux = owner_names.detect(
        run=Run({}), environ=ENV, which=which_of(), platform="linux", hostname=lambda: "srv01.lan"
    )
    assert linux.name == "srv01" and linux.via == "hostname"


def test_unusable_host_name_falls_back_to_a_generic_name():
    names = owner_names.detect(
        run=Run({}), environ=ENV, which=which_of(), platform="linux", hostname=lambda: "맥북"
    )
    assert names == OwnerNames(kind="computer", name=owner_names.FALLBACK_COMPUTER_NAME, via="fallback")


@pytest.mark.parametrize(
    ("raw", "want"),
    [
        ("My MacBook Pro", "my-macbook-pro"),
        ("--a__b--", "a-b"),
        ("ÄBC-1", "bc-1"),
        ("x" * 80, "x" * 40),
        ("", ""),
    ],
)
def test_sanitize_computer_name(raw, want):
    assert owner_names.sanitize_computer_name(raw) == want


# --------------------------------------------------------------------------- stored names


def test_names_round_trip_and_share_the_setup_file_with_the_guide(paths):
    local = owner_names.local_names_for(OwnerNames(kind="github", name="Octo-Cat", via="gh"))
    save_state(paths, {"init": "done"})
    owner_names.save_local(paths, local)
    save_state(paths, {"init": "done", "claude_token": "done"})  # keeps the names
    assert owner_names.load_local(paths) == local
    assert load_state(paths) == {"init": "done", "claude_token": "done"}
    assert owner_names.load_label_prefix(paths) == "io.github.octo-cat"
    assert owner_names.load_commit_identity(paths) == CommitIdentity(
        "Octo-Cat", "Octo-Cat@users.noreply.github.com"
    )
    assert stat.S_IMODE(os.lstat(paths.state_root / STATE_FILE).st_mode) == 0o600


def test_identity_falls_back_to_the_manager_constants(paths):
    assert owner_names.load_local(paths) is None
    assert (
        owner_names.load_commit_identity(paths)
        == DEFAULT_IDENTITY
        == CommitIdentity(MANAGER_NAME, MANAGER_EMAIL)
    )
    bad = {"v": 1, "names": {"kind": "github", "name": "x", "label_prefix": "../x", "commit_name": "x"}}
    (paths.state_root / STATE_FILE).write_text(json.dumps(bad))
    assert owner_names.load_local(paths) is None and owner_names.load_label_prefix(paths) is None
    assert owner_names.load_commit_identity(paths) == DEFAULT_IDENTITY


def test_stored_names_are_not_read_through_a_symlink(paths, tmp_path):
    other = tmp_path / "elsewhere"
    other.mkdir()
    src = Paths(config_root=other / "c", state_root=other)
    owner_names.save_local(src, owner_names.local_names_for(OwnerNames(kind="computer", name="a", via="x")))
    os.symlink(other / STATE_FILE, paths.state_root / STATE_FILE)
    assert owner_names.load_local(paths) is None


def test_local_names_refuse_a_bad_prefix():
    from orch.launchd import LaunchdError

    with pytest.raises(LaunchdError):
        owner_names.local_names_for(OwnerNames(kind="computer", name="a", via="x"), label_prefix="-bad")


def test_commit_identity_refuses_header_breaking_values():
    for name, email in (
        ("a\nb", "a@b"),
        ("a", "a <b>@c"),
        ("", "a@b"),
        ("a", "no-at"),
        ("a\n", "a@b"),  # a trailing newline too
        ("a", "a@b.c\n"),
    ):
        with pytest.raises(ValueError):
            CommitIdentity(name, email)


# --------------------------------------------------------------------------- the CLI wiring


class FakeProc:
    def __init__(self, argv, out: bytes, rc: int = 0) -> None:
        self.argv, self.out, self.returncode, self.pid = argv, out, rc, 999_999
        # Streams and poll for the agy account-query runner (orch.agyhome), which reads
        # stderr while agy runs to stop it at a login prompt.
        self.stdout, self.stderr = io.BytesIO(out), io.BytesIO(b"")

    def poll(self):
        return self.returncode

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        return False

    def communicate(self, timeout=None):
        return self.out, b""

    def wait(self, timeout=None):
        return self.returncode


class Popen:
    """ctx.popen fake: answers gh, git, scutil and agy by base name; records every start."""

    def __init__(self, answers: dict[str, tuple[int, str]]) -> None:
        self.answers = answers
        self.calls: list[tuple[list[str], dict]] = []

    def __call__(self, argv, **kw):
        self.calls.append((list(argv), kw))
        rc, out = self.answers[os.path.basename(argv[0])]
        return FakeProc(argv, out.encode(), rc)


def _stub_bin(tmp_path: Path, *names: str) -> str:
    """Executable stub files so PATH lookups find them; never executed (popen is fake)."""
    bindir = tmp_path / "bin"
    bindir.mkdir()
    for name in names:
        f = bindir / name
        f.write_text("#!/bin/sh\nexit 97\n")
        f.chmod(0o755)
    return str(bindir)


class LaunchctlRun:
    """launchctl fake; the import check before an install answers as a python with this orch."""

    def __init__(self) -> None:
        self.argvs: list[list[str]] = []

    def __call__(self, argv, **kw):
        self.argvs.append(list(argv))
        return subprocess.CompletedProcess(argv, 0, import_check_stdout(argv), b"")


def test_setup_deps_run_the_free_checks_through_ctx_popen(paths, tmp_path):
    bindir = _stub_bin(tmp_path, "gh", "git", "agy")
    usage = json.dumps(
        {
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [{"name": "g", "buckets": [{"window": "weekly", "remaining_fraction": 0.1}]}]
                },
            },
        }
    )
    popen = Popen({"gh": (0, "Octo-Cat\n"), "agy": (0, usage)})
    launchctl = LaunchctlRun()
    ctx = make_ctx(paths, popen=popen, launchd_run=launchctl, agents_dir=tmp_path / "la")
    ctx.environ = {"PATH": bindir, "HOME": str(tmp_path), "LANG": "C.UTF-8"}
    paths.agy_home(1).mkdir(parents=True)  # orch's agy login home (owner decision 2026-12-07)
    deps = commands._setup_deps(ctx, FakeIO([]))

    assert deps.detect_names() == OwnerNames(kind="github", name="Octo-Cat", via="gh")
    assert deps.check_agy().ok
    progs = [os.path.basename(a[0]) for a, _ in popen.calls]
    assert progs == ["gh", "agy"]
    for _, kw in popen.calls:
        assert kw["start_new_session"] is True and kw["stdin"] == subprocess.DEVNULL
    assert popen.calls[-1][1]["env"]["HOME"] == str(paths.agy_home(1))

    deps.install_launchd(paths, label_prefix="io.github.octo-cat")
    plists = sorted(p.name for p in (tmp_path / "la").glob("*.plist"))
    assert plists == [
        "io.github.octo-cat.agent-orchestrator.manager.plist",
        "io.github.octo-cat.agent-orchestrator.watchdog.plist",
    ]
    label = plistlib.loads((tmp_path / "la" / plists[0]).read_bytes())["Label"]
    assert label == "io.github.octo-cat.agent-orchestrator.manager"
    assert launchctl.argvs and not any("/dev.agent-orchestrator" in " ".join(a) for a in launchctl.argvs)


def test_context_install_launchd_needs_the_prefix(paths, tmp_path):
    """Owner decision 4: no install path falls back to the stored or library prefix."""
    launchctl = LaunchctlRun()
    ctx = make_ctx(paths, launchd_run=launchctl, agents_dir=tmp_path / "la")
    ctx.environ = {"PATH": "/usr/bin:/bin", "HOME": str(tmp_path), "LANG": "C.UTF-8"}
    with pytest.raises(TypeError):
        ctx.install_launchd(paths)  # type: ignore[call-arg]
    assert launchctl.argvs == [] and not (tmp_path / "la").exists()
    assert commands._setup_deps(ctx, FakeIO([])).install_launchd == ctx.install_launchd
    ctx.install_launchd(paths, label_prefix="local.example-mac")
    assert sorted(p.name for p in (tmp_path / "la").glob("*.plist")) == [
        "local.example-mac.agent-orchestrator.manager.plist",
        "local.example-mac.agent-orchestrator.watchdog.plist",
    ]


def test_popen_runner_kills_the_group_on_timeout(monkeypatch):
    killed: list[int] = []

    class SlowProc(FakeProc):
        def communicate(self, timeout=None):
            raise subprocess.TimeoutExpired(self.argv, timeout)

    def popen(argv, **kw):
        return SlowProc(argv, b"")

    monkeypatch.setattr("orch.cli.setup.os.killpg", lambda pid, sig: killed.append(pid))
    with pytest.raises(subprocess.TimeoutExpired):
        popen_runner(popen)(["x"], timeout=1, capture_output=True, check=False)
    assert killed == [999_999]


def test_local_names_type_is_what_setup_stores(paths):
    local = LocalNames(
        kind="computer", name="a", label_prefix="local.a", identity=CommitIdentity("a", "orch@a.local")
    )
    owner_names.save_local(paths, local)
    assert owner_names.load_local(paths) == local


@pytest.mark.parametrize(
    "names",
    [
        {"kind": "github", "name": "bad login"},
        {"kind": "computer", "name": "Not Sanitized"},
        {"kind": "other", "name": "a"},
        {"kind": "computer", "name": ""},
        {"kind": "github", "name": "octo\n"},
        {"kind": "github", "name": 5},
        {"kind": "github", "name": "octo", "label_prefix": "local.a\n"},
        {"kind": "github", "name": "octo", "commit_name": None},
    ],
)
def test_tampered_names_are_ignored(paths, names):
    good = {"label_prefix": "local.a", "commit_name": "a", "commit_email": "orch@a.local"}
    (paths.state_root / STATE_FILE).write_text(json.dumps({"v": 1, "names": {**good, **names}}))
    assert owner_names.load_local(paths) is None
    assert owner_names.load_commit_identity(paths) == DEFAULT_IDENTITY  # never raises
