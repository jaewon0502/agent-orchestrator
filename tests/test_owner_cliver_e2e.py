"""Owner decision 3 end to end (2026-12-06): a CLI version orch followed after its free checks runs.

For claude and agy: a fake CLI on PATH moves from a tested version to a newer one with
the same flags. ``orch.cliver`` follows it (free checks only), then

- detection accepts the pinned copy only with the followed set (``in_allowed_set``),
  and ``orch-p0 detect`` says it passed as a followed version;
- the manager's wiring (``follow_allowed_versions`` on the real adapter, ``PinnedExe``)
  puts the set on the launch of a worker (``run_attempt``) AND of a judge
  (``run_judge``), and ``check_init`` accepts the version the CLI reports, so neither
  ends as harness_drift;
- a version outside the set (never followed, or rolled back after probation drift) is
  still refused: by detection and by ``check_init`` (harness_drift, cli_version_untested).

Fake CLIs only (``tests/fakes/fake_cli.py`` replays the stream). No real claude or agy,
no network, no keychain. Every spawned process group must be gone at the end of each
test (``spawned`` fixture from test_proc).
"""

from __future__ import annotations

import io
import json
import os
import sys
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import pytest

from orch import cliver
from orch import problem_codes as pc
from orch.adapters import agy as agy_mod
from orch.adapters import claude as claude_mod
from orch.adapters import detect
from orch.adapters.base import Capability, Credential, Launch, WorkerAdapter
from orch.dev import checks as ck
from orch.dev import cli as dev_cli
from orch.judge import run_judge
from orch.manager import __main__ as main_mod
from orch.model import Offering
from orch.types import Outcome
from test_attempt import STATUS_DONE, TOKEN, Env, init_line, result_line
from test_judge import AGY_OFFERING, CLAUDE_OFFERING, PASS_OUT, make_plan, make_snapshot
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)

TESTS = Path(__file__).resolve().parent
FAKE_CLI = TESTS / "fakes" / "fake_cli.py"
FIX = TESTS / "fixtures"
AGY_MODEL = "gemini-3.1-pro"

#: The fake CLI. Version and help are baked in (each version is its own file, as an
#: installer leaves it); a run replays the stream the test wrote for its role.
SCRIPT = """#!{python} -IS
# Fake {harness} {version} for tests: --version, help, else replay a stream (fake_cli.py).
import json, os, sys
args = sys.argv[1:]
if args == ["--version"]:
    print({version_line!r})
    raise SystemExit(0)
if args and args[-1] == "--help":
    if len(args) == 1:
        with open({help_file!r}, encoding="utf-8") as f:
            sys.stdout.write(f.read())
    else:
        sys.stdout.write("Usage: {harness} " + " ".join(args[:-1]) + " [flags]\\n")
    raise SystemExit(0)
with open({streams!r}, encoding="utf-8") as f:
    cfg = json.load(f)
flag, value = {judge_flag!r}, {judge_value!r}
judge = (flag not in args) if value is None else (flag in args and args[args.index(flag) + 1] == value)
role = "judge" if judge else "worker"
env = dict(os.environ, FAKE_FIXTURE=cfg[role], FAKE_MAX_LIFETIME="20")
env.update(cfg.get(role + "_env", {{}}))
os.execve(sys.executable, [sys.executable, "-I", "-S", {fake_cli!r}], env)
"""


@dataclass(frozen=True)
class Cli:
    harness: str
    capability: Capability
    tested: str  # inside tested_versions
    followed: str  # newer, same flags: followed by the free checks
    other: str  # newer still, never followed
    help_file: Path  # first line: the version; then the --help text
    version_suffix: str
    judge_flag: tuple[str, str | None]  # the flag and value that mark the R0 judge (None: flag absent)
    worker_offering: Offering
    judge_offering: Offering
    credential: Credential
    adapter: Callable[[], WorkerAdapter]


CLAUDE = Cli(
    harness="claude",
    capability=claude_mod.CAPABILITY,
    tested="2.1.337",
    followed="2.1.338",
    other="2.1.339",
    help_file=FIX / "claude" / "recorded_help_2.1.337.txt",
    version_suffix=" (Claude Code)",
    judge_flag=("--tools", "Read,Glob,Grep"),  # claude R0 starts in "default" too
    worker_offering=Offering(  # test_attempt's default offering
        id="claude.claude_plan.default.none",
        harness="claude",
        route="claude_plan",
        model_alias="default",
        model="claude-test-model",
        effort=None,
        model_vendor="anthropic",
        limit_owner="anthropic:subscription",
    ),
    judge_offering=CLAUDE_OFFERING,
    credential=Credential(kind="claude_oauth_token", value=TOKEN),
    adapter=lambda: claude_mod.ClaudeAdapter(protected_dirs=()),
)
AGY = Cli(
    harness="agy",
    capability=agy_mod.CAPABILITY,
    tested="1.5.24",
    followed="1.5.26",
    other="1.5.27",
    help_file=FIX / "agy" / "help_1.5.24.txt",
    version_suffix="",
    judge_flag=("--mode", None),  # agy R0 runs without --mode (Default via --settings, 1.5.25)
    worker_offering=Offering(
        id="agy.google_plan.pro.none",
        harness="agy",
        route="google_plan",
        model_alias="pro",
        model=AGY_MODEL,
        effort=None,
        model_vendor="google",
        limit_owner="google:subscription",
    ),
    judge_offering=AGY_OFFERING,
    credential=Credential(kind="agy_os_login"),
    adapter=lambda: agy_mod.AgyAdapter(protected_dirs=(), login_home=Path("/orch-test/agy-homes/1")),
)
CLIS = pytest.mark.parametrize("c", [CLAUDE, AGY], ids=lambda c: c.harness)


class FreeOnly:
    """The real process-group runner; refuses anything but ``--version`` and help (§19.4 item 2)."""

    def __init__(self) -> None:
        self.calls: list[tuple[str, ...]] = []

    def __call__(self, argv, **kw):
        args = tuple(argv[1:])
        assert args == ("--version",) or (args and args[-1] == "--help"), args
        self.calls.append(args)
        return detect.run_in_new_group(argv, **kw)


class World:
    """A PATH dir with the fake CLI, orch's CLI store, an attempt env and the stream file."""

    def __init__(self, tmp_path: Path, c: Cli) -> None:
        self.c = c
        self.tmp = tmp_path
        self.env = Env(tmp_path)  # paths, canonical repo, plan defaults (test_attempt)
        self.bindir = tmp_path / "path-bin"
        self.bindir.mkdir()
        self.help = tmp_path / f"{c.harness}-help.txt"
        lines = c.help_file.read_text(encoding="utf-8").splitlines(keepends=True)
        self.help.write_text("".join(lines[1:]), encoding="utf-8")  # drop the version line
        self.streams = tmp_path / "streams.json"
        self.runner = FreeOnly()
        self.store = cliver.CliVersions.for_paths(
            self.env.paths, run=self.runner, env_path=f"{self.bindir}{os.pathsep}/usr/bin{os.pathsep}/bin"
        )
        self.pins = main_mod.PinnedExe(self.store, (c.harness,))
        self.attempts = 0

    # ---------------------------------------------------------------- the CLI on PATH

    def install(self, version: str) -> Path:
        """A new file renamed over the old one, the way installers replace a CLI."""
        path = self.bindir / self.c.harness
        tmp = path.with_name(f".{self.c.harness}.new")
        tmp.write_text(
            SCRIPT.format(
                python=sys.executable,
                harness=self.c.harness,
                version=version,
                version_line=version + self.c.version_suffix,
                help_file=str(self.help),
                streams=str(self.streams),
                judge_flag=self.c.judge_flag[0],
                judge_value=self.c.judge_flag[1],
                fake_cli=str(FAKE_CLI),
            ),
            encoding="utf-8",
        )
        tmp.chmod(0o755)
        os.replace(tmp, path)
        return path

    def follow(self) -> str:
        """Pin the tested version, install the newer one and let the free checks follow it."""
        self.install(self.c.tested)
        first = self.store.ensure_pinned(self.c.capability)
        assert first.ok and first.version == self.c.tested and first.how == cliver.HOW_CODE_RANGE, first
        self.install(self.c.followed)
        up = self.store.follow_up(self.c.capability)
        assert up.action == "promoted" and up.to_version == self.c.followed, up
        assert self.store.allowed_versions(self.c.harness) == {self.c.followed}
        exe = self.pins(self.c.harness)  # the manager's pin: orch's own copy, not the PATH file
        assert Path(exe).is_relative_to(self.env.paths.cli_store) and exe != str(self.bindir / self.c.harness)
        return exe

    def wired_adapter(self) -> tuple[WorkerAdapter, list[Launch]]:
        """The real adapter wired as ``orch.manager.__main__.build`` does; launches are recorded."""
        adapter = main_mod.follow_allowed_versions(self.c.adapter(), self.store.allowed_versions)
        seen: list[Launch] = []
        build = adapter.build_launch

        def recording(spec):
            launch = build(spec)
            seen.append(launch)
            return launch

        adapter.build_launch = recording  # type: ignore[method-assign]
        return adapter, seen

    # ---------------------------------------------------------------- streams

    def write_streams(
        self, *, worktree: Path | None = None, snapshot: Path | None = None, reported: str
    ) -> None:
        cfg: dict[str, Any] = {}
        if worktree is not None:
            cfg["worker"] = self._jsonl("worker", self._worker_lines(worktree, reported))
            cfg["worker_env"] = {"FAKE_WRITE_FILES": json.dumps({"src/new.py": "def g():\n    return 2\n"})}
        if snapshot is not None:
            cfg["judge"] = self._jsonl("judge", self._judge_lines(snapshot, reported))
        self.streams.write_text(json.dumps(cfg), encoding="utf-8")

    def _jsonl(self, name: str, lines: list[dict]) -> str:
        path = self.tmp / f"stream-{name}.jsonl"
        path.write_text("".join(json.dumps(x, ensure_ascii=False) + "\n" for x in lines), encoding="utf-8")
        return str(path)

    def _worker_lines(self, worktree: Path, reported: str) -> list[dict]:
        if self.c is CLAUDE:
            init = init_line(worktree)
            init["claude_code_version"] = reported
            return [init, result_line(STATUS_DONE)]
        init = {
            "type": "init",
            "conversation_id": "conv-r1",
            "version": reported,
            "model": AGY_MODEL,
            "permission_mode": "accept-edits",
            "cwd": str(worktree),
            "tools": ["view_file", "write_to_file", "run_command"],
            "mcp_servers": [],
        }
        return [init, _agy_result("conv-r1", STATUS_DONE)]

    def _judge_lines(self, snapshot: Path, reported: str) -> list[dict]:
        model = self.c.judge_offering.model
        if self.c is CLAUDE:
            init = {
                "type": "system",
                "subtype": "init",
                "session_id": "s-r0",
                "apiKeySource": "none",
                "claude_code_version": reported,
                "cwd": str(snapshot),
                "tools": [*claude_mod.R0_TOOLS, "StructuredOutput"],
                "mcp_servers": [],
                "model": model,
                "permissionMode": "default",
                "slash_commands": [],
            }
            result = result_line(PASS_OUT)
            result["modelUsage"] = {model: result["modelUsage"].popitem()[1]}
            return [init, result]
        init = {
            "type": "init",
            "conversation_id": "conv-r0",
            "version": reported,
            "model": model,
            "permission_mode": "plan",
            "cwd": str(snapshot),
            "tools": ["view_file", "grep_search", "list_dir"],
            "mcp_servers": [],
        }
        return [init, _agy_result("conv-r0", PASS_OUT)]

    # ---------------------------------------------------------------- runs

    def attempt(self, exe: str, adapter: WorkerAdapter, *, reported: str):
        self.attempts += 1
        aid = f"A{self.attempts}"
        self.write_streams(worktree=self.env.paths.worktree(aid), reported=reported)
        plan = self.env.plan(
            attempt_id=aid,
            offering=self.c.worker_offering,
            exe=exe,
            credential=self.c.credential,
        )
        return self.env.run(plan, adapter=adapter)

    def judge(self, exe: str, adapter: WorkerAdapter, *, reported: str):
        jdir = self.tmp / f"judge-{self.attempts}"
        self.attempts += 1
        for sub in ("home", "state", "tmp"):
            (jdir / sub).mkdir(mode=0o700, parents=True)
        snap = make_snapshot(jdir)
        self.write_streams(snapshot=snap.dir, reported=reported)
        plan = make_plan(
            jdir,
            snap,
            offering=self.c.judge_offering,
            exe=exe,
            credential=self.c.credential,
            home=jdir / "home",
            state_dir=jdir / "state",
            tmpdir=jdir / "tmp",
            timeout_s=30.0,
        )
        return run_judge(plan, adapter=adapter, live_pgids=lambda pgids: [])


def _agy_result(conversation: str, structured: dict) -> dict:
    return {
        "type": "result",
        "status": "SUCCESS",
        "conversation_id": conversation,
        "response": json.dumps(structured, ensure_ascii=False),
        "structured_output": structured,
        "num_turns": 1,
        "duration_ms": 1000,
        "usage": {"input_tokens": 100, "output_tokens": 20, "cache_read_tokens": 0, "total_tokens": 120},
    }


def _codes(problems) -> set[str]:
    return {p.code for p in problems}


# ---------------------------------------------------------------- detection


@CLIS
def test_detection_accepts_a_followed_version_only_with_the_set(tmp_path, c):
    w = World(tmp_path, c)
    exe = w.follow()
    allowed = w.store.allowed_versions(c.harness)
    extra = cliver.EXTRA_HELP.get(c.harness, ())

    det = detect.detect(c.capability, exe, run=w.runner, extra_help=extra, allowed_versions=allowed)
    assert det.ok and det.version == c.followed, det.problems
    assert det.in_allowed_set and not det.in_tested_range

    bare = detect.detect(c.capability, exe, run=w.runner, extra_help=extra)
    assert not bare.ok and not bare.in_allowed_set
    assert _codes(bare.problems) == {pc.VERSION_OUT_OF_RANGE}
    # Only free commands ran (FreeOnly would have failed the test otherwise).
    assert ("--version",) in w.runner.calls and ("--help",) in w.runner.calls


@CLIS
def test_orch_p0_detect_marks_the_followed_version(tmp_path, c):
    w = World(tmp_path, c)
    exe = w.follow()
    other = "agy" if c is CLAUDE else "claude"

    def p0_detect(store: Path, *args: str) -> tuple[int, str]:
        # The other harness points nowhere: nothing real is ever run.
        exes = {c.harness: exe, other: str(tmp_path / "missing" / other)}
        ctx = ck.CheckContext(exe=exes, cli_store=store, repo_root=tmp_path)
        out = io.StringIO()
        code = dev_cli.main(["detect", *args], context=ctx, out=out, err=io.StringIO())
        return code, out.getvalue()

    def line_of(text: str) -> str:
        return next(x for x in text.splitlines() if x.startswith(f"{c.harness}:"))

    code, text = p0_detect(w.env.paths.cli_store)
    assert code == dev_cli.EXIT_FAILED  # the other harness is missing
    line = line_of(text)
    assert line.startswith(f"{c.harness}: 사용 가능") and c.followed in line
    assert "자동으로 따라간 버전" in line

    _, text = p0_detect(w.env.paths.cli_store, "--json")
    rows = {r["harness"]: r for r in json.loads(text)["detections"]}
    assert rows[c.harness]["ok"] and rows[c.harness]["auto_promoted"] is True
    assert rows[other]["auto_promoted"] is False

    # An empty store: the same file is refused and not marked.
    _, text = p0_detect(tmp_path / "empty-store")
    line = line_of(text)
    assert line.startswith(f"{c.harness}: 거부") and "자동으로 따라간 버전" not in line


# ---------------------------------------------------------------- worker and judge runs


@CLIS
def test_worker_and_judge_run_a_followed_version(tmp_path, c):
    w = World(tmp_path, c)
    exe = w.follow()
    adapter, launches = w.wired_adapter()

    res = w.attempt(exe, adapter, reported=c.followed)
    assert res.outcome is Outcome.SUCCEEDED and not res.counts_as_failure, (res.reason, res.problems)
    assert res.cli_version and c.followed in res.cli_version
    assert launches[-1].allowed_cli_versions == {c.followed}
    assert launches[-1].argv[0] == exe  # orch's own copy runs

    jr = w.judge(exe, adapter, reported=c.followed)
    assert jr.started and jr.outcome is Outcome.SUCCEEDED, (jr.outcome, jr.problems)
    assert jr.verdict is not None
    assert launches[-1].allowed_cli_versions == {c.followed}
    assert launches[-1].argv[0] == exe


@CLIS
def test_a_version_outside_the_set_is_still_drift(tmp_path, c):
    w = World(tmp_path, c)
    exe = w.follow()
    adapter, launches = w.wired_adapter()

    # The pinned copy reports a version nobody followed (updated in place, say).
    res = w.attempt(exe, adapter, reported=c.other)
    assert res.outcome is Outcome.HARNESS_DRIFT, (res.reason, res.problems)
    assert pc.CLI_VERSION_UNTESTED in _codes(res.problems)
    jr = w.judge(exe, adapter, reported=c.other)
    assert jr.outcome is Outcome.HARNESS_DRIFT and pc.CLI_VERSION_UNTESTED in _codes(jr.problems)

    # Probation drift rolls the followed version back: the set is empty again, detection
    # refuses the PATH file and a run that still reports it is drift.
    rb = w.store.note_attempt(c.harness, c.followed, drift=True, codes=res.classification.drift_codes)
    assert rb is not None and rb.from_version == c.followed and rb.to_version == c.tested
    assert w.store.state(c.harness)["versions"][c.followed]["rejected"]
    assert w.store.allowed_versions(c.harness) == frozenset()
    det = detect.detect(
        c.capability,
        str(w.bindir / c.harness),
        run=w.runner,
        extra_help=cliver.EXTRA_HELP.get(c.harness, ()),
        allowed_versions=w.store.allowed_versions(c.harness),
    )
    assert not det.ok and _codes(det.problems) == {pc.VERSION_OUT_OF_RANGE}
    back = w.pins(c.harness)
    assert back != exe
    res = w.attempt(back, adapter, reported=c.followed)
    assert launches[-1].allowed_cli_versions == frozenset()
    assert res.outcome is Outcome.HARNESS_DRIFT and pc.CLI_VERSION_UNTESTED in _codes(res.problems)
    # The tested version itself still runs.
    res = w.attempt(back, adapter, reported=c.tested)
    assert res.outcome is Outcome.SUCCEEDED, (res.reason, res.problems)
