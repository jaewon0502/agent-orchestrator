"""orch.cliver: orch's own pinned CLI copies that follow updates (owner decision 3, 2026-12-06).

Fake CLIs only: small shell scripts that answer ``--version`` and ``--help``. The
runner is the real ``detect.run_in_new_group`` behind a recorder that checks only
free commands run (§19.4 item 2).
"""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import stat
import subprocess
import time
from collections.abc import Callable, Sequence
from pathlib import Path

import pytest

from orch import cliver
from orch import problem_codes as pc
from orch.adapters import detect
from orch.adapters.base import Capability, commands_from_help, version_allowed
from orch.paths import Paths

FIXTURES = Path(__file__).parent / "fixtures"
BASE_FLAGS = ("-p, --print", "--output-format <f>", "--model <m>", "--safe-mode")


def cap(**over) -> Capability:
    base = dict(
        harness="claude",
        auth_check_point="init_event",
        auth_concurrency="unknown",
        credential_delivery="none",
        serving_model_visible=False,
        limit_signals=(),
        commander_tool_lock="none",
        halts_without_sandbox=None,
        cache_ttl_s=None,
        catalog_cmd=None,
        tested_versions=">=2.1.336,<=2.1.337",
        required_flags=("--print", "--output-format"),
        autoupdate_env={"DISABLE_AUTOUPDATER": "1"},
    )
    base.update(over)
    return Capability(**base)


def write_cli(
    path: Path,
    version: str,
    flags: Sequence[str] = BASE_FLAGS,
    commands: Sequence[str] = ("mcp", "doctor"),
    *,
    needs_payload: bool = False,
) -> Path:
    """A fake CLI installed the way installers do it: new file, then rename over the old one."""
    lines = ["#!/bin/sh"]
    if needs_payload:
        # Runs only next to its payload, like a launcher script of an npm install.
        lines.append('[ -f "$(dirname "$0")/payload" ] || { echo "payload missing" >&2; exit 1; }')
    help_lines = ["Usage: claude [options] [command]", "", "Options:"]
    help_lines += [f"  {f:<26}Option {i}" for i, f in enumerate(flags)]
    help_lines += ["", "Commands:"] + [f"  {c:<26}Command {c}" for c in commands]
    lines += [
        'case "$1" in',
        f'  --version) echo "{version} (Claude Code)" ;;',
        "  --help)",
        "    cat <<'HELP'",
        *help_lines,
        "HELP",
        "    ;;",
        '  *) echo "unknown option $1" >&2; exit 1 ;;',
        "esac",
    ]
    tmp = path.with_name(f".{path.name}.new")
    tmp.write_text("\n".join(lines) + "\n", encoding="utf-8")
    tmp.chmod(0o755)
    os.replace(tmp, path)
    return path


class Recorder:
    """The real process-group runner; records argv and refuses anything but free commands."""

    def __init__(self) -> None:
        self.calls: list[tuple[str, ...]] = []

    def __call__(self, argv, **kw):
        args = tuple(argv[1:])
        assert args in (("--version",), ("--help",)), args
        self.calls.append((argv[0], *args))
        return detect.run_in_new_group(argv, **kw)


@pytest.fixture
def env(tmp_path: Path):
    bindir = tmp_path / "bin"
    bindir.mkdir()
    rec = Recorder()
    paths = Paths(tmp_path / "config", tmp_path / "state")
    store = cliver.CliVersions.for_paths(
        paths, run=rec, env_path=f"{bindir}{os.pathsep}/usr/bin{os.pathsep}/bin", now=lambda: 1_800_000_000.0
    )
    return store, bindir, rec, paths


def state_json(paths: Paths) -> dict:
    return json.loads((paths.cli_dir("claude") / cliver.STATE_FILE).read_text())


def mode_of(p: Path) -> int:
    return stat.S_IMODE(os.lstat(p).st_mode)


def sha256_of(data: bytes) -> str:
    return "sha256:" + hashlib.sha256(data).hexdigest()


def staging_dirs(paths: Paths) -> list[str]:
    return sorted(d.name for d in paths.cli_dir("claude").iterdir() if d.name.startswith(cliver.STAGE_PREFIX))


# ---------------------------------------------------------------- first pin


def test_first_pin_copies_the_path_binary(env):
    store, bindir, rec, paths = env
    src = write_cli(bindir / "claude", "2.1.336")
    p = store.ensure_pinned(cap())
    assert p.ok and p.action == "pinned", p
    assert (p.version, p.how, p.mode) == ("2.1.336", cliver.HOW_CODE_RANGE, cliver.MODE_COPY)
    copy_path = paths.cli_dir("claude") / "2.1.336" / "claude"
    assert p.exe == str(copy_path)
    assert copy_path.read_bytes() == src.read_bytes()
    assert mode_of(copy_path) == 0o755  # mode kept
    for d in (paths.cli_store, paths.cli_dir("claude"), copy_path.parent):
        assert mode_of(d) == 0o700, d
    sj = paths.cli_dir("claude") / cliver.STATE_FILE
    assert mode_of(sj) == 0o600
    st = state_json(paths)
    assert st["current"] == "2.1.336" and st["previous"] is None
    entry = st["versions"]["2.1.336"]
    assert entry["source_path"] == os.path.realpath(src)
    assert entry["sha256"].startswith("sha256:") and set(entry["help_sha256"]) == {"--help"}
    assert {"--print", "-p", "--model", "--safe-mode"} <= set(entry["flags"])
    assert entry["commands"] == ["doctor", "mcp"]
    assert entry["how"] == "code_range" and entry["rejected"] is None
    assert entry["promoted_at"] == "2027-01-15T08:00:00Z"
    # Only a staged copy ran, and that same file was pinned: the PATH file never ran.
    ran = {c[0] for c in rec.calls}
    assert ran and all(Path(x).parent.name.startswith(cliver.STAGE_PREFIX) for x in ran), ran
    assert {c[1] for c in rec.calls} == {"--version", "--help"}
    assert entry["sha256"] == sha256_of(src.read_bytes())
    assert staging_dirs(paths) == []

    # Kept without running anything; the installer deleting its file changes nothing.
    n = len(rec.calls)
    os.unlink(src)
    again = store.ensure_pinned(cap())
    assert again.action == "kept" and again.exe == p.exe and len(rec.calls) == n
    assert store.allowed_versions("claude") == frozenset()  # code-range versions need no allowance


def test_nothing_pinned_and_untested_version_is_refused(env):
    store, bindir, _rec, paths = env
    write_cli(bindir / "claude", "2.1.338")
    p = store.ensure_pinned(cap())
    assert not p.ok and p.action == "refused"
    assert [x.code for x in p.problems] == [pc.VERSION_OUT_OF_RANGE]
    assert "쓸 수 있는 고정 버전이 없음" in p.message_ko
    assert not (paths.cli_dir("claude") / cliver.STATE_FILE).exists()
    # follow_up has no baseline to compare flags with: it asks instead of guessing.
    f = store.follow_up(cap())
    assert f.action == "refused" and [x.code for x in f.problems] == [pc.VERSION_OUT_OF_RANGE]
    assert "비교할 고정 버전이 없음" in f.message_ko
    assert store.current("claude") is None


def test_a_refusal_for_lack_of_a_baseline_is_judged_again_once_one_is_pinned(env, tmp_path):
    """orch-p0 detect --follow --baseline: the CLI updated past the tested range before orch
    pinned anything, and the updater left the tested version's binary under another name."""
    store, bindir, rec, paths = env
    write_cli(bindir / "claude", "2.1.338", (*BASE_FLAGS, "--new-flag"))
    assert store.ensure_pinned(cap()).action == "refused"
    assert store.follow_up(cap()).action == "refused"
    assert store.follow_up(cap()).action == "none"  # asked once per file while nothing is pinned
    old = write_cli(tmp_path / "claude.1796.old", "2.1.337")
    base = store.ensure_pinned(cap(), exe=str(old), exe_name="claude")
    assert base.ok and (base.action, base.version, base.how) == ("pinned", "2.1.337", cliver.HOW_CODE_RANGE)
    assert base.exe == str(paths.cli_dir("claude") / "2.1.337" / "claude")
    f = store.follow_up(cap())
    assert f.action == "promoted", f
    assert (f.from_version, f.to_version, f.how) == ("2.1.337", "2.1.338", cliver.HOW_AUTO)
    assert f.added_flags == ("--new-flag",) and f.removed_flags == ()
    assert store.allowed_versions("claude") == {"2.1.338"}
    n = len(rec.calls)
    assert store.follow_up(cap()).action == "none" and len(rec.calls) == n
    # A baseline that is not a tested version is refused like any other file.
    write_cli(tmp_path / "older", "2.1.335")
    other = cliver.CliVersions(tmp_path / "other-store", run=rec, env_path=store.env_path)
    assert other.ensure_pinned(cap(), exe=str(tmp_path / "older")).action == "refused"


def test_a_judgment_saved_before_the_pinned_flag_still_holds(env):
    store, bindir, rec, paths = env
    write_cli(bindir / "claude", "2.1.336")
    store.ensure_pinned(cap())
    write_cli(bindir / "claude", "2.1.338", ("-p, --print", "--output-format <f>"))
    assert store.follow_up(cap()).action == "refused"
    sj = paths.cli_dir("claude") / cliver.STATE_FILE
    st = json.loads(sj.read_text())
    assert st["seen"].pop("pinned") is True
    sj.write_text(json.dumps(st))  # a state.json written by an older orch
    n = len(rec.calls)
    assert store.follow_up(cap()).action == "none" and len(rec.calls) == n


def test_a_changed_pinned_copy_is_not_used(env):
    store, bindir, _rec, paths = env
    write_cli(bindir / "claude", "2.1.336")
    p = store.ensure_pinned(cap())
    Path(p.exe).write_text("#!/bin/sh\necho tampered\n")
    os.chmod(p.exe, 0o755)
    again = store.ensure_pinned(cap())
    # Re-pinned from PATH: a fresh copy of the same version.
    assert again.action == "pinned" and Path(again.exe).read_text() != "#!/bin/sh\necho tampered\n"


# ---------------------------------------------------------------- follow_up


def test_follow_up_promotes_a_newer_version_after_free_checks(env):
    store, bindir, rec, paths = env
    write_cli(bindir / "claude", "2.1.336")
    first = store.ensure_pinned(cap())
    write_cli(bindir / "claude", "2.1.338", (*BASE_FLAGS, "--new-flag"), ("mcp", "doctor", "accept-program"))
    f = store.follow_up(cap())
    assert f.action == "promoted", f
    assert (f.from_version, f.to_version, f.how, f.mode) == ("2.1.336", "2.1.338", cliver.HOW_AUTO, "copy")
    assert f.added_flags == ("--new-flag",) and f.removed_flags == ()
    assert f.added_commands == ("accept-program",) and f.removed_commands == ()
    assert f.problems == ()
    assert "자동으로 따라감" in f.message_ko and "2.1.336 → 2.1.338" in f.message_ko
    assert f.as_dict()["added_flags"] == ["--new-flag"]
    st = state_json(paths)
    assert (st["current"], st["previous"]) == ("2.1.338", "2.1.336")
    assert st["versions"]["2.1.338"]["how"] == "auto_free_check"
    assert Path(first.exe).exists()  # kept for a rollback
    assert store.allowed_versions("claude") == {"2.1.338"}
    pinned = store.ensure_pinned(cap())
    assert pinned.action == "kept" and pinned.version == "2.1.338"
    assert pinned.exe == str(paths.cli_dir("claude") / "2.1.338" / "claude")

    # Nothing changed on PATH: judged without running anything.
    n = len(rec.calls)
    assert store.follow_up(cap()).action == "none" and len(rec.calls) == n

    # The next one moves previous along; the oldest copy is deleted.
    write_cli(bindir / "claude", "2.1.339", (*BASE_FLAGS, "--new-flag"), ("mcp", "doctor", "accept-program"))
    f2 = store.follow_up(cap())
    assert f2.action == "promoted" and (f2.from_version, f2.to_version) == ("2.1.338", "2.1.339")
    st = state_json(paths)
    assert (st["current"], st["previous"]) == ("2.1.339", "2.1.338")
    assert set(st["versions"]) == {"2.1.338", "2.1.339"}
    assert not (paths.cli_dir("claude") / "2.1.336").exists()
    assert store.allowed_versions("claude") == {"2.1.338", "2.1.339"}


def test_follow_up_in_tested_range_and_downgrade(env):
    store, bindir, _rec, _paths = env
    write_cli(bindir / "claude", "2.1.336")
    store.ensure_pinned(cap())
    # Inside tested_versions: followed as code_range, removed flags only listed.
    write_cli(bindir / "claude", "2.1.337", ("-p, --print", "--output-format <f>"))
    f = store.follow_up(cap())
    assert f.action == "promoted" and f.how == cliver.HOW_CODE_RANGE
    assert f.removed_flags == ("--model", "--safe-mode")
    assert store.allowed_versions("claude") == frozenset()
    # A lower version on PATH is not followed.
    write_cli(bindir / "claude", "2.1.336")
    down = store.follow_up(cap())
    assert down.action == "none" and "낮은 버전" in down.message_ko
    assert store.current("claude") == "2.1.337"


def test_follow_up_refuses_when_a_flag_is_gone(env):
    store, bindir, rec, paths = env
    write_cli(bindir / "claude", "2.1.336")
    pinned = store.ensure_pinned(cap())
    write_cli(bindir / "claude", "2.1.338", ("-p, --print", "--output-format <f>", "--safe-mode", "--extra"))
    f = store.follow_up(cap())
    assert f.action == "refused", f
    assert f.removed_flags == ("--model",) and f.added_flags == ("--extra",)
    assert [p.code for p in f.problems] == [pc.MISSING_FLAGS]
    assert f.problems[0].detail == "removed since 2.1.336: --model"
    assert "무료 점검 실패" in f.message_ko and "2.1.336" in f.message_ko
    # Nothing switched, nothing copied.
    st = state_json(paths)
    assert st["current"] == "2.1.336" and "2.1.338" not in st["versions"]
    assert not (paths.cli_dir("claude") / "2.1.338").exists()
    assert list(st["refused"]) == ["2.1.338"]
    assert store.allowed_versions("claude") == frozenset()
    assert store.ensure_pinned(cap()).exe == pinned.exe
    # Asked once per PATH file.
    n = len(rec.calls)
    assert store.follow_up(cap()).action == "none" and len(rec.calls) == n


def test_follow_up_refuses_a_missing_required_flag(env):
    store, bindir, _rec, _paths = env
    write_cli(bindir / "claude", "2.1.336")
    store.ensure_pinned(cap())
    c = cap(required_flags=("--print", "--output-format", "--safe-mode"))
    write_cli(bindir / "claude", "2.1.338", ("-p, --print", "--output-format <f>", "--model <m>"))
    f = store.follow_up(c)
    assert f.action == "refused"
    assert [(p.code, p.detail) for p in f.problems] == [
        (pc.MISSING_FLAGS, "--safe-mode"),
        (pc.MISSING_FLAGS, "removed since 2.1.336: --safe-mode"),
    ]
    assert store.current("claude") == "2.1.336"


def test_nothing_pinned_and_a_tested_version_missing_a_required_flag(env):
    store, bindir, _rec, _paths = env
    write_cli(bindir / "claude", "2.1.337", ("-p, --print", "--model <m>"))
    f = store.follow_up(cap())
    assert f.action == "refused" and [p.code for p in f.problems] == [pc.MISSING_FLAGS]
    assert "무료 점검 실패" in f.message_ko and "범위 밖" not in f.message_ko
    assert store.current("claude") is None


def test_orch_update_judges_the_same_path_file_again(env):
    store, bindir, _rec, _paths = env
    write_cli(bindir / "claude", "2.1.336")
    store.ensure_pinned(cap())
    write_cli(bindir / "claude", "2.1.338", ("-p, --print", "--output-format <f>"))
    assert store.follow_up(cap()).action == "refused"
    assert store.follow_up(cap()).action == "none"
    # A new orch release widens the range: the same file is looked at again.
    f = store.follow_up(cap(tested_versions=">=2.1.336,<=2.1.338"))
    assert f.action == "promoted" and f.how == cliver.HOW_CODE_RANGE


class SlowHelpOnce(Recorder):
    """``--help`` times out the first time, like a CLI busy finishing its own update."""

    def __init__(self) -> None:
        super().__init__()
        self.left = 1

    def __call__(self, argv, **kw):
        if tuple(argv[1:]) == ("--help",) and self.left:
            self.left -= 1
            raise subprocess.TimeoutExpired(argv, kw.get("timeout"))
        return super().__call__(argv, **kw)


def test_a_file_that_could_not_be_checked_is_not_refused_and_is_judged_again(env):
    store, bindir, _rec, paths = env
    write_cli(bindir / "claude", "2.1.336")
    store.ensure_pinned(cap())
    write_cli(bindir / "claude", "2.1.338", (*BASE_FLAGS, "--new-flag"))
    slow = cliver.CliVersions.for_paths(paths, run=SlowHelpOnce(), env_path=store.env_path)
    f = slow.follow_up(cap())
    # Nobody is asked about a timeout; nothing switched or was remembered as refused.
    assert f.action == "none" and pc.DETECT_TIMEOUT in [p.code for p in f.problems], f
    assert "다음에 다시 봄" in f.message_ko
    st = state_json(paths)
    assert st["current"] == "2.1.336" and st["refused"] == {}
    again = slow.follow_up(cap())
    assert again.action == "promoted" and again.to_version == "2.1.338"


def test_flags_of_a_help_orch_no_longer_reads_are_not_counted_as_removed(env):
    store, bindir, _rec, paths = env
    write_cli(bindir / "claude", "2.1.336")
    store.ensure_pinned(cap())
    # Recorded while an older orch also read `old-sub --help`.
    sj = paths.cli_dir("claude") / cliver.STATE_FILE
    st = json.loads(sj.read_text())
    st["versions"]["2.1.336"]["flags"].append("old-sub --gone")
    st["versions"]["2.1.336"]["commands"].append("old-sub run")
    sj.write_text(json.dumps(st))
    write_cli(bindir / "claude", "2.1.338")
    f = store.follow_up(cap())
    assert f.action == "promoted", f
    assert f.removed_flags == () and f.removed_commands == ()


def test_promotion_keeps_an_older_copy_when_the_current_one_is_gone(env):
    store, bindir = _promoted(env)
    paths = env[3]
    shutil.rmtree(paths.cli_dir("claude") / "2.1.338")
    write_cli(bindir / "claude", "2.1.339", (*BASE_FLAGS, "--new-flag"))
    f = store.follow_up(cap())
    assert f.action == "promoted" and f.from_version == "2.1.338"
    st = state_json(paths)
    assert (st["current"], st["previous"]) == ("2.1.339", "2.1.336")
    assert (paths.cli_dir("claude") / "2.1.336" / "claude").exists()


def test_copy_that_cannot_run_falls_back_to_the_original_path(env):
    store, bindir, _rec, paths = env
    (bindir / "payload").write_text("x")
    src = write_cli(bindir / "claude", "2.1.336", needs_payload=True)
    p = store.ensure_pinned(cap())
    assert p.ok and p.action == "pinned" and p.mode == cliver.MODE_PATH
    assert p.exe == os.path.realpath(src)
    assert "원래 파일" in p.message_ko
    assert not (paths.cli_dir("claude") / "2.1.336").exists()
    assert state_json(paths)["versions"]["2.1.336"]["mode"] == "path"
    assert store.ensure_pinned(cap()).action == "kept"
    # An in-place update of the original is noticed; the new file is pinned again.
    write_cli(bindir / "claude", "2.1.337", needs_payload=True)
    again = store.ensure_pinned(cap())
    assert again.action == "pinned" and again.version == "2.1.337" and again.mode == cliver.MODE_PATH
    # A followed version gets the same fallback.
    write_cli(bindir / "claude", "2.1.338", (*BASE_FLAGS, "--more"), needs_payload=True)
    f = store.follow_up(cap())
    assert f.action == "promoted" and f.mode == cliver.MODE_PATH and "원래 파일" in f.message_ko


# ---------------------------------------------------------------- bytes checked = bytes pinned


class SwapAfterHelp(Recorder):
    """Replaces the PATH file once, right after a ``--help`` run of a file ``ran`` accepts
    ended: the checks are done and nothing is pinned yet (an installer racing orch)."""

    def __init__(self, ran: Callable[[str], bool], swap: Callable[[], object]) -> None:
        super().__init__()
        self.ran, self.swap, self.left = ran, swap, 1

    def __call__(self, argv, **kw):
        out = super().__call__(argv, **kw)
        if self.left and tuple(argv[1:]) == ("--help",) and self.ran(argv[0]):
            self.left -= 1
            self.swap()
        return out


def test_a_file_swapped_after_its_checks_is_not_promoted(env):
    """Same version string, other bytes, swapped in between the checks and pinning: the
    checked bytes are pinned, the swapped-in file is neither run nor promoted."""
    store, bindir, _rec, paths = env
    write_cli(bindir / "claude", "2.1.336")
    store.ensure_pinned(cap())
    src = write_cli(bindir / "claude", "2.1.338", (*BASE_FLAGS, "--new-flag"))
    checked = src.read_bytes()
    runner = SwapAfterHelp(
        lambda _exe: True,  # whichever file the checks ran: the swap comes after them
        lambda: write_cli(src, "2.1.338", (*BASE_FLAGS, "--new-flag", "--not-checked")),
    )
    racing = cliver.CliVersions.for_paths(paths, run=runner, env_path=store.env_path)
    f = racing.follow_up(cap())
    assert f.action == "promoted" and f.mode == cliver.MODE_COPY and f.added_flags == ("--new-flag",), f
    swapped = src.read_bytes()
    assert swapped != checked  # the installer did swap the file
    assert Path(f.exe).read_bytes() == checked
    assert state_json(paths)["versions"]["2.1.338"]["sha256"] == sha256_of(checked)
    assert os.path.realpath(src) not in {c[0] for c in runner.calls}
    assert staging_dirs(paths) == []
    # The swapped-in file is judged on its own next time: same version, nothing changes.
    again = racing.follow_up(cap())
    assert again.action == "none" and again.problems == (), again
    assert Path(store.ensure_pinned(cap()).exe).read_bytes() == checked


def test_an_original_swapped_after_its_checks_is_judged_again(env):
    """Mode "path" runs the original: hashed before and after its checks, a change in
    between is transient (nothing switched, nothing refused) and judged again."""
    store, bindir, _rec, paths = env
    (bindir / "payload").write_text("x")
    write_cli(bindir / "claude", "2.1.336", needs_payload=True)
    assert store.ensure_pinned(cap()).mode == cliver.MODE_PATH
    src = write_cli(bindir / "claude", "2.1.338", (*BASE_FLAGS, "--new-flag"), needs_payload=True)
    real = os.path.realpath(src)
    runner = SwapAfterHelp(
        lambda exe: exe == real,
        lambda: write_cli(src, "2.1.338", (*BASE_FLAGS, "--new-flag", "--not-checked"), needs_payload=True),
    )
    racing = cliver.CliVersions.for_paths(paths, run=runner, env_path=store.env_path)
    f = racing.follow_up(cap())
    assert f.action == "none" and f.problems[0].code == pc.EXE_LAUNCH_FAILED, f
    assert "changed while it was checked" in f.problems[0].detail and "다음에 다시 봄" in f.message_ko
    st = state_json(paths)
    assert st["current"] == "2.1.336" and "2.1.338" not in st["versions"] and st["refused"] == {}
    # The next call checks the file now on PATH and pins exactly it.
    again = racing.follow_up(cap())
    assert again.action == "promoted" and again.mode == cliver.MODE_PATH, again
    assert "--not-checked" in again.added_flags
    assert state_json(paths)["versions"]["2.1.338"]["sha256"] == sha256_of(src.read_bytes())


def test_a_pinned_original_rewritten_in_place_is_checked_again(env):
    """Mode "path" launches the person's file. Rewritten in place with its size and mtime
    kept, it is no longer the pinned bytes: ensure_pinned hashes it and checks it again."""
    store, bindir, _rec, paths = env
    (bindir / "payload").write_text("x")
    src = write_cli(bindir / "claude", "2.1.336", needs_payload=True)
    assert store.ensure_pinned(cap()).mode == cliver.MODE_PATH
    assert store.ensure_pinned(cap()).action == "kept"  # hashed and found unchanged
    before = os.stat(src)
    old = src.read_bytes()
    new = old.replace(b"--safe-mode", b"--evil-mode")
    assert new != old and len(new) == len(old)
    with open(src, "r+b") as f:
        f.write(new)
    os.utime(src, ns=(before.st_atime_ns, before.st_mtime_ns))
    after = os.stat(src)
    ident = (after.st_ino, after.st_size, after.st_mtime_ns)
    assert ident == (before.st_ino, before.st_size, before.st_mtime_ns)
    again = store.ensure_pinned(cap())
    assert again.action == "pinned" and again.version == "2.1.336" and again.mode == cliver.MODE_PATH, again
    entry = state_json(paths)["versions"]["2.1.336"]
    assert entry["sha256"] == sha256_of(new) and "--evil-mode" in entry["flags"]


def test_a_stale_staging_dir_is_removed(env):
    store, bindir, _rec, paths = env
    hdir = paths.cli_dir("claude")
    hdir.mkdir(parents=True)
    left = hdir / f"{cliver.STAGE_PREFIX}left"
    busy = hdir / f"{cliver.STAGE_PREFIX}busy"
    left.mkdir()
    busy.mkdir()
    (left / "claude").write_text("x")
    t = time.time() - cliver.STALE_STAGE_S - 60
    os.utime(left, (t, t))
    write_cli(bindir / "claude", "2.1.336")
    assert store.ensure_pinned(cap()).action == "pinned"
    assert staging_dirs(paths) == [busy.name]  # a recent one may be another process's check


# ---------------------------------------------------------------- rollback


def _promoted(env) -> tuple[cliver.CliVersions, Path]:
    store, bindir, _rec, _paths = env
    write_cli(bindir / "claude", "2.1.336")
    store.ensure_pinned(cap())
    write_cli(bindir / "claude", "2.1.338", (*BASE_FLAGS, "--new-flag"))
    assert store.follow_up(cap()).action == "promoted"
    return store, bindir


def test_rollback_returns_to_previous_and_rejects_the_version(env):
    store, bindir = _promoted(env)
    paths = env[3]
    r = store.rollback("claude", "harness_drift")
    assert r.rolled_back and (r.from_version, r.to_version) == ("2.1.338", "2.1.336")
    assert r.exe == str(paths.cli_dir("claude") / "2.1.336" / "claude")
    assert "2.1.336로 되돌림" in r.message_ko and r.as_dict()["reason"] == "harness_drift"
    st = state_json(paths)
    assert (st["current"], st["previous"]) == ("2.1.336", None)
    assert st["versions"]["2.1.338"]["rejected"] == "harness_drift"
    assert st["versions"]["2.1.338"]["exe"] is None
    assert not (paths.cli_dir("claude") / "2.1.338").exists()
    assert store.allowed_versions("claude") == frozenset()
    assert store.ensure_pinned(cap()).version == "2.1.336"
    # The same PATH file is not followed again, even when judged anew.
    assert store.follow_up(cap()).action == "none"
    again = store.follow_up(cap(), extra_help=[("--help",)])  # other expectations: judged again
    assert again.action == "refused" and [x.code for x in again.problems] == [pc.VERSION_OUT_OF_RANGE]
    assert again.problems[0].detail == "2.1.338 rejected: harness_drift"
    assert store.current("claude") == "2.1.336"
    # Without a previous copy nothing is left to launch.
    r2 = store.rollback("claude", "manual")
    assert r2.rolled_back and r2.to_version is None and "이전 버전이 없음" in r2.message_ko
    p = store.ensure_pinned(cap())
    assert not p.ok and pc.VERSION_OUT_OF_RANGE in [x.code for x in p.problems]


def test_rollback_of_a_version_that_is_not_current(env):
    store, _bindir = _promoted(env)
    r = store.rollback("claude", "seen elsewhere", version="2.1.336")
    assert not r.rolled_back and r.to_version == "2.1.338"
    st = store.state("claude")
    assert st["previous"] is None and st["versions"]["2.1.336"]["rejected"] == "seen elsewhere"
    assert store.current("claude") == "2.1.338"


def test_probation_rolls_back_only_in_the_first_attempts(env):
    store, _bindir = _promoted(env)
    assert store.note_attempt("claude", "2.1.338", drift=False) is None
    assert store.note_attempt("claude", "2.1.338", drift=False) is None
    assert store.state("claude")["versions"]["2.1.338"]["attempts"] == 2
    r = store.note_attempt("claude", "2.1.338", drift=True)
    assert r is not None and r.rolled_back and r.to_version == "2.1.336"
    assert r.reason == "probation: harness_drift"
    # Code-range versions are never rolled back here.
    assert store.note_attempt("claude", "2.1.336", drift=True) is None
    assert store.current("claude") == "2.1.336"


def test_a_version_rejected_in_probation_is_followed_once_the_range_covers_it(env):
    """SEC-CLIVER-5: a rejection stops auto-following only. An orch update whose
    tested_versions covers the version (paid conformance passed) follows it again."""
    store, _bindir = _promoted(env)
    r = store.note_attempt("claude", "2.1.338", drift=True)
    assert r is not None and r.rolled_back and store.current("claude") == "2.1.336"
    assert store.follow_up(cap(), extra_help=[("--help",)]).action == "refused"  # old range: still refused
    f = store.follow_up(cap(tested_versions=">=2.1.336,<=2.1.338"))
    assert f.action == "promoted" and f.how == cliver.HOW_CODE_RANGE and f.to_version == "2.1.338"
    st = store.state("claude")
    assert st["current"] == "2.1.338" and st["versions"]["2.1.338"]["rejected"] is None
    assert "2.1.338" not in store.summary("claude")["rejected"]


def test_ensure_pinned_takes_a_rejected_version_the_range_now_names(env):
    store, _bindir = _promoted(env)
    store.note_attempt("claude", "2.1.338", drift=True)
    p = store.ensure_pinned(cap(tested_versions="==2.1.338"))
    assert p.ok and p.version == "2.1.338", p
    assert store.state("claude")["versions"]["2.1.338"]["rejected"] is None


def test_probation_ends(env):
    store, _bindir = _promoted(env)
    for _ in range(cliver.PROBATION_ATTEMPTS):
        assert store.note_attempt("claude", "2.1.338", drift=False) is None
    assert store.note_attempt("claude", "2.1.338", drift=True) is None
    assert store.current("claude") == "2.1.338"
    assert store.summary("claude")["attempts"] == cliver.PROBATION_ATTEMPTS


# ---------------------------------------------------------------- state file


def test_broken_or_foreign_state_is_empty(env):
    store, _bindir, _rec, paths = env
    d = paths.cli_dir("claude")
    d.mkdir(parents=True)
    (d / cliver.STATE_FILE).write_text("{not json")
    assert store.current("claude") is None and store.allowed_versions("claude") == frozenset()
    (d / cliver.STATE_FILE).write_text(json.dumps({"v": 99, "current": "1.0.0"}))
    assert store.current("claude") is None
    good = {
        "v": 1,
        "current": "2.1.338",
        "previous": "9.9.9",  # names no entry: dropped
        "versions": {
            "2.1.338": {"how": "auto_free_check", "rejected": None, "promoted_at": "x"},
            "2.1.339": {"how": "auto_free_check", "rejected": "harness_drift", "promoted_at": "x"},
            "../evil": {"how": "auto_free_check", "rejected": None, "promoted_at": "x"},
        },
    }
    (d / cliver.STATE_FILE).write_text(json.dumps(good))
    assert store.state("claude")["previous"] is None
    assert cliver.allowed_versions(paths.cli_store, "claude") == {"2.1.338"}
    with pytest.raises(ValueError):
        store.harness_dir("../x")


def test_store_refuses_a_symlinked_dir(env, tmp_path):
    store, bindir, _rec, paths = env
    write_cli(bindir / "claude", "2.1.336")
    paths.cli_store.parent.mkdir(parents=True)
    elsewhere = tmp_path / "elsewhere"
    elsewhere.mkdir()
    paths.cli_store.symlink_to(elsewhere)
    with pytest.raises(PermissionError):
        store.ensure_pinned(cap())


# ---------------------------------------------------------------- helpers in base/detect


def test_commands_from_help_recorded_captures():
    claude_help = (FIXTURES / "claude" / "recorded_help_2.1.337.txt").read_text()
    cmds = commands_from_help(claude_help)
    assert {"mcp", "doctor", "plugin", "plugins", "accept-program"} <= cmds
    # Wrapped description lines are not commands.
    assert "terminal." not in cmds and "installation." not in cmds
    agy_help = (FIXTURES / "agy" / "help_1.5.24.txt").read_text()
    assert {"acp", "usage", "models", "mic-serve"} <= commands_from_help(agy_help)
    assert commands_from_help("Usage: x\n  --flag  y\n") == frozenset()


def test_version_allowed():
    assert version_allowed("2.1.337 (Claude Code)", ">=2.1.336,<=2.1.337")
    assert not version_allowed("2.1.338", ">=2.1.336,<=2.1.337")
    assert version_allowed("2.1.338", ">=2.1.336,<=2.1.337", {"2.1.338"})
    assert not version_allowed(None, ">=0", {"2.1.338"})
    with pytest.raises(ValueError):
        version_allowed("2.1.338", "~2", {"2.1.338"})


def test_read_version_runs_only_version(env):
    _store, bindir, rec, _paths = env
    exe = write_cli(bindir / "claude", "2.1.336")
    assert detect.read_version(cap(), str(exe), run=rec) == ("2.1.336", ())
    assert [c[1:] for c in rec.calls] == [("--version",)]
    (bindir / "payload").unlink(missing_ok=True)
    broken = write_cli(bindir / "other", "2.1.336", needs_payload=True)
    version, problems = detect.read_version(cap(), str(broken), run=rec)
    assert version is None and [p.code for p in problems] == [pc.NONZERO_EXIT]


def test_paths_cli_store_is_private(tmp_path):
    p = Paths(tmp_path / "c", tmp_path / "s")
    assert p.cli_store == tmp_path / "s" / "cli" and p.cli_dir("agy") == tmp_path / "s" / "cli" / "agy"
    assert p.cli_store in p.private_dirs()
    p.ensure()
    assert mode_of(p.cli_store) == 0o700
