"""One R1 worker attempt end to end, without the DB (DESIGN §2.1, §5, §6.3, §6.4, §7.1-7.3, §10).

The manager (wave 3) calls ``run_attempt`` from a worker thread. This module
never opens the DB: it reports through callbacks and returns an ``AttemptResult``;
the manager's main thread does every DB write (threading model of P1a wave 2).

Steps of ``run_attempt``:

1. Private 0700 dirs: ``paths.worktree(A)`` and ``paths.attempt_dir(A)/{home,tmp,state}``.
   Both must not exist yet (attempt ids are never reused).
2. ``canonical.materialize(seed_tree or start_tree, worktree)`` under ``canonical.lock()``:
   the start tree's files (or, after a stop, the stopped attempt's snapshot of the same
   start tree, §11.2) plus a fresh untrusted ``.git`` (§7.1 R1). The change set is
   always taken from ``start_tree``, so checks, the judge and the merge see the whole
   change, the stopped attempt's part included. Workspace rule files the CLI would put
   into the model (``Capability.workspace_rule_names``: agy AGENTS.md, GEMINI.md,
   .agents/) are left out and collected as the tree they were left out of had them
   (the seed or the start tree, §7.2, §9.3).
3. ``adapter.build_launch`` for role R1, then ``wrap_launch``: the CLI runs under
   ``orch/selfdeadline.py`` (§2.1), whose deadline is the manager's plus a margin,
   so the manager normally stops the worker first and the wrapper only acts when
   the manager is stopped or gone. ``PrecheckedAdapter`` lets the adapter check the
   CLI's own launch while ``proc.run`` spawns the wrapped one.
4. ``proc.run`` with the manager deadline (§7.3), a stop request fed by the
   caller's ``stop_event`` and by the watchdog, and callbacks: ``on_spawn`` (pgid
   for orphan cleanup), ``on_event`` (every normalized event). A collector thread
   snapshots the worktree to ``refs/orch/wip/<A>`` every ``collect_interval_s``
   under the lock (§7.3), reports it through ``on_snapshot``, samples CPU and runs
   the watchdog's time rules; a hit stops the attempt (``watchdog_rule_hit``).
5. A final snapshot gives ``result_tree`` (the wip ref keeps it) and the files it
   left out (``uncollected``: ignored files and nested repositories under the card's
   ``owns_paths``, DN-22), then
   ``classify`` (§5), the worker's structured status (§10), a leak scan (§6.4),
   usage for the ledger (§12), and cleanup: the worktree, HOME and TMPDIR are
   removed (P1a-DEFAULT; the wip ref keeps the work). The final snapshot retries
   a busy repository lock; when it still fails, a finished worker's result is
   transient (not counted) and the worktree is kept (the change set is unknown)
   and named in ``kept_worktree``, for the manager to remove later.
   After a leak of the attempt's own credential the wip ref and the CLI's state
   dir (its transcript) are removed (§6.4).

Clocks: the watchdog and the collector run on ``clock`` (P1a-DEFAULT:
``time.monotonic``, which stops while the machine sleeps, so a Mac sleep never
counts as quiet time); event-log timestamps and ``classify`` use the wall clock.

P1a limit: a tool process that leaves the worker's process group (``setsid``,
a daemon) is outside every group kill. What the run can see of it (leftover
group members, a held stdout pipe) is reported as ``leak_signals``; a fully
detached daemon is not seen.

Errors before spawn (dirs, materialize, build_launch) raise ``AttemptSetupError``
after removing what was created. After spawn, the attempt always returns a
result, unless a caller's callback raised: then the worker group is killed, the
work is snapshotted when possible, the dirs are removed and the error propagates.
"""

from __future__ import annotations

import contextlib
import dataclasses
import itertools
import json
import math
import os
import re
import shutil
import stat
import sys
import threading
import time
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import Any, Literal

from orch import ids, proc, protected, redact, selfdeadline
from orch import problem_codes as pc
from orch.adapters.base import Credential, Launch, LaunchSpec, Role, WorkerAdapter, workspace_rule_hider
from orch.checks import CODE_SUFFIXES
from orch.classify import Classification, agy_usage_needed, classify
from orch.dev.facts import NOT_SPAWNED, LeakSignals, events_for_classify, leak_signals, run_facts
from orch.gitops import (
    WIP_PREFIX,
    Canonical,
    Change,
    CollectError,
    GitError,
    RepoLockTimeout,
    Uncollected,
    WipSnapshot,
    WorkTreeRefused,
)
from orch.handoff import (
    STATUS_BLOCKED,
    WORKER_STATUS_SCHEMA,
    WorkerClaims,
    parse_worker_status,
    strip_controls,
)
from orch.model import Card, CardKind, Goal, Offering
from orch.paths import Paths
from orch.proc import StopReason, StopRequest
from orch.router import same_model
from orch.store.repo import AttemptUsage
from orch.types import Event, Init, Outcome, Problem, Result, Text, ToolUse, Unknown
from orch.watchdog import HitRule, Watchdog, WatchdogConfig, WatchdogSignal, ps_group_cpu_busy

#: Absolute path of the wrapper script, run with ``-I -S`` (§2.1, §7.2).
SELF_DEADLINE_SCRIPT = os.path.abspath(selfdeadline.__file__)
#: P1a-DEFAULT: the wrapper's deadline is the manager's plus this margin. It must
#: exceed the manager's own stop sequence (SIGINT 30 s + SIGTERM 10 s + SIGKILL 5 s).
DEFAULT_SELF_DEADLINE_MARGIN_S = 120.0
#: P1a-DEFAULT: no init event within this time ends the attempt (a silent hang is
#: timeout_infra with 0 tool calls, see orch.dev.facts; output without init is drift).
DEFAULT_INIT_TIMEOUT_S = 300.0
#: How often the collector thread wakes for the watchdog's time rules.
DEFAULT_TICK_S = 1.0
EVENTS_LOG = "events.jsonl"
#: Wrapper report reasons meaning the wrapper stopped the worker itself (§2.1).
SELF_STOP_REASONS = frozenset({"deadline", "parent_gone"})
SELF_DEADLINE_REPORT = "selfdeadline.json"
#: §10 / P1a-DEFAULT: a clean exit without a valid structured status is task_fail.
NO_STATUS_REASON = "정형 보고 없음"
#: DN-17 (a), P1a-DEFAULT: one that left a change is not counted here: the manager checks
#: it like a success (a failed check is the strike, a pass goes to the judge).
NO_STATUS_CHECK_REASON = "정형 보고 없음: 바뀐 내용을 결정적 검사로 확인"
#: P1a-DEFAULT: caps on what goes into events.jsonl per event.
LOG_TEXT_MAX = 20_000
LOG_VALUE_MAX = 4_000
#: Streamed text kept past LOG_TEXT_MAX before it is redacted and cut (``_JoinedText``):
#: longer than any secret a pattern matches, so a token cut at the end of what is kept
#: lies wholly in this stretch, which is dropped.
LOG_TEXT_MARGIN = 1_024
WRAPPED_MISMATCH = pc.WRAPPED_MISMATCH  # re-exported for callers
#: Keys the wrapper's interpreter sets in its own environment at start: PEP 538
#: C-locale coercion (``-I`` does not turn it off) and macOS CoreFoundation.
INTERPRETER_ENV_KEYS = ("LC_CTYPE", "__CF_USER_TEXT_ENCODING")
LEAK_STOP_DETAIL = "leak"
#: §6.4: the attempt's own credential showed up in its output; stopped at once.
LEAK_STOP_REASON = "자격증명이 출력에 보여 멈춤"
#: P1a-DEFAULT: the manager's own turn cap for one R1 attempt (§7.2: enforced from the
#: stream's tool calls, since ``--max-turns`` is not a documented flag). Generous: the
#: deadline and the watchdog stop runaways first; this bounds quota on distinct calls.
#: The cap follows the deadline: ATTEMPT_TOOL_CALLS_PER_MIN per started minute of it,
#: never below ATTEMPT_MAX_TOOL_CALLS (a call takes about 10-20 s, so a long card
#: that works normally stays well under it).
ATTEMPT_MAX_TOOL_CALLS = 500
ATTEMPT_TOOL_CALLS_PER_MIN = 12
#: ``AttemptPlan.max_tool_calls`` default: the cap comes from ``timeout_s``.
TOOL_CALLS_BY_DEADLINE: Literal["by_deadline"] = "by_deadline"
#: P1a-DEFAULT: the final snapshot waits for the repository lock this many times (each
#: the lock's own timeout) before the attempt gives up on collecting its result.
FINAL_SNAPSHOT_TRIES = 5
#: The final snapshot failed: the change set is unknown, the result is not usable (§5 infra).
SNAPSHOT_FAILED_REASON = "최종 스냅샷을 만들지 못해 결과를 쓸 수 없음(작업 트리는 남겨 둠)"
#: P1a-DEFAULT: the worker left a tree that cannot be collected as it is
#: (gitops.WorkTreeRefused: over a size or count limit, a path the manager may not read,
#: a FIFO .gitignore). That is the worker's failure (counted), not infra: an infra retry
#: would start another paid run that leaves the same kind of tree. A listing timeout or a
#: path that kept changing type stays transient (machine load, a delete race).
WORK_TREE_REFUSED_REASON = "작업 트리를 모을 수 없어 결과를 쓸 수 없음(작업 트리는 남겨 둠)"
#: P1a-DEFAULT: an OSError while writing the launch files or starting the process
#: (EAGAIN/ENOMEM/EMFILE on fork, ENOSPC) is a passing condition of the machine, not
#: harness_drift (§5: unexpected events, flag refusal, config mismatch): transient,
#: not counted, and no offering is turned off. So is a login home another orch process
#: holds (``login_home_busy``, ``orch.homelock``). Precheck refusals and unsafe launch
#: paths stay harness_drift.
TRANSIENT_START_CODES = frozenset({pc.SPAWN_FAILED, pc.LAUNCH_FILES_FAILED, pc.LOGIN_HOME_BUSY})
START_FAILED_REASON = "작업자를 시작하지 못함(잠시 뒤 다시 시도)"
#: P1a-DEFAULT: a launch planned with Google AI credits on that the adapter refuses
#: because a policy apply turned them off meanwhile. The refusal is right, but it is
#: not CLI drift (no offering is turned off): transient, not counted, replanned.
POLICY_START_CODES = frozenset({pc.G1_CREDITS_ENABLED})
POLICY_START_REASON = "정책이 바뀌어 크레딧 실행을 막음(다시 계획)"
#: P1a-DEFAULT: a stall with 0 tool calls is the provider or the CLI hanging, read
#: like §5's "도구 호출 0회 상태로 시간 초과" (timeout_infra, not counted).
STALL_NO_CALLS_REASON = "도구 호출 없이 정체(제공사·CLI 문제로 봄)"


class AttemptSetupError(Exception):
    """The attempt could not be prepared; nothing was spawned and nothing is left behind."""


# --------------------------------------------------------------------------- plan and result


@dataclass(frozen=True, kw_only=True)
class AttemptPlan:
    """Everything one R1 attempt needs, decided by the manager before it starts."""

    attempt_id: str  # "A1"
    card: Card
    goal: Goal
    offering: Offering
    effort: str | None
    exe: str  # absolute path of the pinned CLI (§4.7)
    base_commit: str  # main commit the attempt starts from (parent of the wip snapshots)
    start_tree: str  # base + acceptance overlay (§3.1)
    timeout_s: float  # the manager's deadline (§7.3)
    prompt: str
    json_schema: str | None = WORKER_STATUS_SCHEMA
    credential: Credential
    source_env: Mapping[str, str] = field(default_factory=dict, repr=False)
    allow_google_ai_credits: bool = False
    self_deadline_margin_s: float = DEFAULT_SELF_DEADLINE_MARGIN_S
    collect_interval_s: float = 60.0  # §7.3 "1분마다"
    #: §7.2 turn cap: a number, None (no cap) or TOOL_CALLS_BY_DEADLINE (see tool_call_limit).
    max_tool_calls: int | Literal["by_deadline"] | None = TOOL_CALLS_BY_DEADLINE
    #: §11.2 "스냅샷과 인계로 이어서": the worktree starts from this tree (a stopped
    #: attempt's snapshot taken from the same ``start_tree``), not from ``start_tree``.
    seed_tree: str | None = None
    #: DN-12: earlier agy attempts and judge runs of this card that ended on a 429 with
    #: quota left (``store.agy_429_quota_left_count``), for §4.4 rule 9.
    prior_content_blocks: int = 0
    #: agy's login home for this run (``Paths.agy_home(n)``, §6.3), held with the per_home
    #: seat by the manager. None for a CLI that logs in otherwise.
    login_home: Path | None = None
    #: DN-33: every acceptance glob of the goal (``manager.repos.goal_acceptance``), the
    #: list the post-run path checks read: a build or chore card may not write them.
    acceptance_paths: tuple[str, ...] = ()
    #: DN-33: the start tree's pytest config as the post-run checks read it
    #: (``pipeline.PytestCollect``): ``python_files`` globs under the searched directories,
    #: and the test roots. ``test_roots`` None: not read.
    test_globs: tuple[str, ...] = ()
    test_roots: tuple[str, ...] | None = None

    @property
    def tool_call_limit(self) -> int | None:
        """The tool-call cap in effect (``max_tool_calls`` resolved against the deadline)."""
        if self.max_tool_calls == TOOL_CALLS_BY_DEADLINE:
            return tool_call_cap(self.timeout_s)
        return self.max_tool_calls

    @property
    def write_deny(self) -> tuple[str, ...]:
        """``LaunchSpec.write_deny`` of this attempt (``write_deny_globs``, DN-33)."""
        return write_deny_globs(
            self.card.spec.kind,
            acceptance_paths=self.acceptance_paths,
            test_globs=self.test_globs,
            test_roots=self.test_roots,
        )


def tool_call_cap(timeout_s: float) -> int:
    """P1a-DEFAULT: the tool-call cap for an attempt with this deadline."""
    minutes = math.ceil(max(timeout_s, 0.0) / 60.0)
    return max(ATTEMPT_MAX_TOOL_CALLS, minutes * ATTEMPT_TOOL_CALLS_PER_MIN)


#: DN-33: names that make a file a test file wherever it lies, whatever the test roots
#: (``checks.is_test_file``): the Python and Go names, ``__tests__/`` and ``testdata/``, and
#: the JS/TS ``*.test.*``·``*.spec.*`` names of code files only (T8: ``openapi.spec.yaml``
#: is product data). ``*.snap`` is a protected file for every non-plan card anyway.
BUILD_TEST_NAME_GLOBS: tuple[str, ...] = (
    "**/test_*.py",
    "**/*_test.py",
    "**/__tests__/**",
    "**/*_test.go",
    "**/testdata/**",
    *(f"**/*.{word}{mid}{ext}" for word in ("test", "spec") for ext in CODE_SUFFIXES for mid in ("", ".*")),
)
#: DN-33: a file anywhere under these folders is a test file only when the pytest config
#: names no test roots (``checks.is_test_file``; with roots, a framework's
#: ``myfw/test/client.py`` outside them is product code, T8).
BUILD_TEST_DIR_GLOBS: tuple[str, ...] = ("**/tests/**", "**/test/**")


def write_deny_globs(
    kind: CardKind,
    *,
    acceptance_paths: Sequence[str] = (),
    test_globs: Sequence[str] = (),
    test_roots: Sequence[str] | None = None,
) -> tuple[str, ...]:
    """The repo-relative globs a card of ``kind`` may not write (``LaunchSpec.write_deny``,
    DN-33), each a rule the post-run path checks (§8.1 item 1, ``checks.nonexec``) already
    enforce, so a deny rule never refuses a write those checks would accept:

    - every card: the orchestrator control files (``protected.CONTROL_GLOBS``);
    - every card but plan: the protected files (``protected.PROTECTED``, §9.3);
    - build and chore: the goal's ``acceptance_paths``;
    - build: test files (§3.1, §8.1 item 1): ``BUILD_TEST_NAME_GLOBS``, the pytest config's
      ``test_globs``, and ``BUILD_TEST_DIR_GLOBS`` when ``test_roots`` is known to be empty
      (None: not read, so left out).

    The rules are an early refusal, not the enforcement: they cover file names as typed
    (not a case variant), a folder glob ``x/**`` covers what lies in ``x`` (not a file
    named ``x``), and only CLIs that take deny rules get them (claude R1; agy ends a run
    on a refused action as task_fail).
    """
    out = list(protected.CONTROL_GLOBS)
    if kind is not CardKind.PLAN:
        out += [glob for glob, _ in protected.PROTECTED]
    if kind in (CardKind.BUILD, CardKind.CHORE):
        out += acceptance_paths
    if kind is CardKind.BUILD:
        out += [*BUILD_TEST_NAME_GLOBS, *test_globs]
        if test_roots is not None and not test_roots:
            out += BUILD_TEST_DIR_GLOBS
    return tuple(g for g in dict.fromkeys(out) if _deny_glob_ok(g))


def _deny_glob_ok(glob: str) -> bool:
    """Whether a deny rule can be made of ``glob`` (the claude adapter raises on any other,
    which failed the attempt's setup): repo-relative, no control character, no empty, "."
    or ".." segment. Leaving one out loses only the early refusal; the post-run checks
    still apply it (one with such a segment matches no repo path at all)."""
    if not glob or glob.startswith(("/", "~")) or any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in glob):
        return False
    return not any(seg in ("", ".", "..") for seg in glob.removesuffix("/").split("/"))


@dataclass(frozen=True, kw_only=True)
class SpawnInfo:
    """Passed to ``on_spawn`` right after the worker started (record pgid for §7.3 cleanup)."""

    attempt_id: str
    pid: int  # the self-deadline wrapper, leader of the group
    pgid: int
    #: Epoch at which the worker ends by itself even if the manager is gone (§2.1).
    self_deadline_epoch: float


@dataclass(frozen=True, kw_only=True)
class LeakFinding:
    """A secret seen in the attempt's output (§6.4). Kind and location only, never the value."""

    kind: str
    location: str  # "event 12 ToolUse", "stderr", "file src/a.py:3"
    #: The match is the attempt's own credential (a registered secret).
    registered: bool = False


@dataclass(frozen=True, kw_only=True)
class SelfDeadlineReport:
    reason: str  # running | child_exit | deadline | parent_gone | spawn_failed
    child_pid: int | None = None
    child_exit: int | None = None
    signal: int | None = None
    stages: tuple[str, ...] = ()


@dataclass(frozen=True, kw_only=True)
class AttemptResult:
    """What happened, for the manager to store and act on.

    ``outcome``/``reason``/``counts_as_failure`` are final. They equal
    ``classification`` except: a clean finish without a valid status is task_fail
    (``NO_STATUS_REASON``), or ``succeeded`` with ``worker_status`` None when it left a
    change (``NO_STATUS_CHECK_REASON``: the checks decide, DN-17), a finish with status
    ``blocked`` stays ``succeeded`` but is not a success (``worker_status ==
    "blocked"``: not a strike; the manager checks a change first, then holds the card,
    §10, DN-17), and a watchdog stop carries the watchdog's Korean detail as reason.
    """

    attempt_id: str
    outcome: Outcome
    reason: str
    counts_as_failure: bool
    classification: Classification
    worker_status: str | None  # "done" | "blocked" | None (no valid structured report)
    blocked_reason: str | None
    claims: WorkerClaims | None  # the worker's words, unverified (§10)
    result_tree: str | None  # None: not spawned or the final collection failed
    result_commit: str | None  # refs/orch/wip/<attempt> commit holding result_tree
    changed: tuple[Change, ...]  # start_tree -> result_tree
    usage: AttemptUsage
    served_models: tuple[str, ...]
    cli_version: str | None
    leak_findings: tuple[LeakFinding, ...]
    leak_stop: bool  # stopped early because the attempt's own credential showed up (§6.4)
    exit_code: int | None
    term_signal: int | None
    timed_out: bool
    killed_by_manager: bool
    tool_calls: int
    duration_s: float
    stop_reason: StopReason | None
    spawned: bool
    pgid: int | None
    watchdog_hit: WatchdogSignal | None
    watchdog_warnings: tuple[WatchdogSignal, ...]
    problems: tuple[Problem, ...]
    self_deadline: SelfDeadlineReport | None
    collect_error: str | None
    cleanup_errors: tuple[str, ...]
    exhausted_until: float | None
    limit_window: str | None
    events_log: Path | None
    #: Termination leftovers of the run (resource_leak candidates, §5); see the module docstring.
    leak_signals: LeakSignals = LeakSignals()
    #: The worktree left on disk because the final snapshot failed (the only copy of
    #: the work); the manager records it and removes it later. None otherwise.
    kept_worktree: Path | None = None
    #: Files under the card's owns_paths the final snapshot left out (ignored files,
    #: nested repositories; DN-22). None: no final snapshot, or the listing failed.
    uncollected: Uncollected | None = None
    #: DN-12: the run ended on an agy 429 and ``agy usage`` answered: True when quota was
    #: left (a content-block suspect, §4.4), False when spent. None otherwise.
    agy_quota_left: bool | None = None


# --------------------------------------------------------------------------- wrapping


def wrap_launch(
    launch: Launch,
    *,
    deadline_epoch: float,
    parent_pid: int,
    report_path: Path | str,
    grace_s: float = selfdeadline.DEFAULT_GRACE_S,
    python: str | None = None,
) -> Launch:
    """``launch`` run under the self-deadline wrapper (§2.1). Only argv changes."""
    exe = python or sys.executable
    if not exe or not os.path.isabs(exe):
        raise ValueError("no absolute Python interpreter for the self-deadline wrapper")
    argv = (
        exe,
        "-I",  # no PYTHONPATH, user site or cwd on sys.path: the workdir cannot hijack imports
        "-S",  # P1a-DEFAULT (beyond -I): no site-packages, no .pth files
        SELF_DEADLINE_SCRIPT,
        "--deadline",
        f"{deadline_epoch:.3f}",
        "--parent",
        str(parent_pid),
        "--report",
        os.fspath(Path(report_path).absolute()),
        "--grace",
        f"{grace_s:g}",
    )
    # Undo what the interpreter adds to its own environment at start (see selfdeadline).
    for key in INTERPRETER_ENV_KEYS:
        if key in launch.env:
            argv += ("--setenv", f"{key}={launch.env[key]}")
        else:
            argv += ("--unset", key)
    argv += ("--", *launch.argv)
    return dataclasses.replace(launch, argv=argv)


def _is_wrapping(wrapped: Launch, original: Launch) -> bool:
    n = len(original.argv)
    return (
        len(wrapped.argv) > n
        and tuple(wrapped.argv[-n:]) == tuple(original.argv)
        and wrapped.argv[-n - 1] == "--"
        and SELF_DEADLINE_SCRIPT in wrapped.argv[: -n - 1]
        and dict(wrapped.env) == dict(original.env)
        and wrapped.cwd == original.cwd
        and dict(wrapped.files) == dict(original.files)
        and wrapped.stdin == original.stdin
        and wrapped.role == original.role
    )


class PrecheckedAdapter:
    """Adapter proxy for a wrapped launch (§2.1, §7.2).

    ``precheck`` and ``check_init`` see the CLI's own launch (the wrapper's argv
    would hide the CLI flags behind its own ``--``); a launch that is not exactly
    the wrapped original is refused. Every other attribute is the adapter's.
    """

    def __init__(self, adapter: WorkerAdapter, original: Launch) -> None:
        self._adapter = adapter
        self._original = original

    def precheck(self, launch: Launch) -> list[Problem]:
        if launch is not self._original and not _is_wrapping(launch, self._original):
            return [Problem(code=pc.WRAPPED_MISMATCH, detail="the spawned launch is not the checked one")]
        return self._adapter.precheck(self._original)

    def check_init(self, init: Init, launch: Launch) -> list[Problem]:
        return self._adapter.check_init(init, self._original)

    def check_home_file(self, launch: Launch, path: Path, text: str | None) -> list[Problem]:
        # Called by orch.proc only for a launch with home_files (agy login homes, §6.3).
        return self._adapter.check_home_file(self._original, path, text)  # type: ignore[attr-defined]

    def __getattr__(self, name: str) -> Any:
        return getattr(self._adapter, name)


def read_self_deadline_report(path: Path | str) -> SelfDeadlineReport | None:
    """The wrapper's JSON report; None when missing or unreadable."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC)
    except OSError:
        return None
    try:
        with os.fdopen(fd, "rb") as f:
            data = json.loads(f.read(64 * 1024))
    except (OSError, ValueError):
        return None
    if not isinstance(data, dict) or not isinstance(data.get("reason"), str):
        return None

    def opt_int(key: str) -> int | None:
        v = data.get(key)
        return v if isinstance(v, int) and not isinstance(v, bool) else None

    stages = data.get("stages")
    return SelfDeadlineReport(
        reason=data["reason"],
        child_pid=opt_int("child_pid"),
        child_exit=opt_int("child_exit"),
        signal=opt_int("signal"),
        stages=tuple(s for s in stages if isinstance(s, str)) if isinstance(stages, list) else (),
    )


# --------------------------------------------------------------------------- internals


class _AttemptStop(StopRequest):
    """The run's stop request; the caller's ``stop_event`` counts as an external stop."""

    def __init__(self, external: threading.Event | None) -> None:
        super().__init__()
        self._external = external

    def is_set(self) -> bool:
        if not super().is_set() and self._external is not None and self._external.is_set():
            self.request(StopReason.EXTERNAL, "manager")
        return super().is_set()


class _Watch:
    """The watchdog behind a lock; a hit becomes a WATCHDOG stop (§7.3)."""

    def __init__(
        self,
        wd: Watchdog,
        stop: StopRequest,
        clock: Callable[[], float],
        on_signal: Callable[[WatchdogSignal], None] | None,
    ) -> None:
        self.wd = wd
        self._stop = stop
        self._clock = clock
        self._on_signal = on_signal
        self._lock = threading.Lock()
        self._open = True

    def close(self) -> None:
        with self._lock:
            self._open = False

    def _feed(self, fn: Callable[[float], list[WatchdogSignal]]) -> None:
        with self._lock:
            if not self._open:
                return
            signals = fn(self._clock())
            for s in signals:
                if s.hit:
                    self._stop.request(StopReason.WATCHDOG, s.detail)
        if self._on_signal is not None:
            for s in signals:
                self._on_signal(s)

    def event(self, ev: Event) -> None:
        self._feed(lambda now: self.wd.on_event(ev, now))

    def snapshot(self, tree: str) -> None:
        self._feed(lambda now: self.wd.on_snapshot(tree, now))

    def tick(self) -> None:
        self._feed(self.wd.tick)

    def cpu(self, busy: bool) -> None:
        with self._lock:
            if self._open:
                self.wd.on_cpu_sample(busy, self._clock())

    @property
    def wants_snapshot(self) -> bool:
        with self._lock:
            return self._open and self.wd.wants_snapshot


class _Collector:
    """§7.3 collector: wip snapshots, CPU samples and the watchdog's time rules."""

    def __init__(
        self,
        *,
        plan: AttemptPlan,
        canonical: Canonical,
        worktree: Path,
        watch: _Watch,
        stop: StopRequest,
        clock: Callable[[], float],
        tick_s: float,
        on_snapshot: Callable[[WipSnapshot], None] | None,
        cpu_busy_fn: Callable[[int], bool | None],
        hidden: Callable[[str], bool] | None = None,
        link_guard: Sequence[Path] = (),
    ) -> None:
        self.plan = plan
        self.hidden = hidden
        self.link_guard = tuple(link_guard)
        self.canonical = canonical
        self.worktree = worktree
        self.watch = watch
        self.stop = stop
        self.clock = clock
        self.tick_s = tick_s
        self.on_snapshot = on_snapshot
        self.cpu_busy_fn = cpu_busy_fn
        self.pgid: int | None = None
        self.errors: list[str] = []
        self.callback_error: BaseException | None = None
        self.snapshots = 0
        self._wake = threading.Event()
        self._done = False
        self._thread = threading.Thread(target=self._run, name=f"collector-{plan.attempt_id}", daemon=True)

    def start(self) -> None:
        self._thread.start()

    def poke(self) -> None:
        self._wake.set()

    def finish(self) -> None:
        self._done = True
        self._wake.set()
        if self._thread.is_alive():
            self._thread.join()  # a snapshot in flight is bounded by git's own timeouts

    def _run(self) -> None:
        next_at = self.clock() + self.plan.collect_interval_s
        while True:
            self._wake.wait(self.tick_s)
            self._wake.clear()
            if self._done:
                return
            try:
                now = self.clock()
                if now >= next_at or self.watch.wants_snapshot:
                    next_at = now + self.plan.collect_interval_s
                    self._sample_cpu()
                    self._snapshot()
                self.watch.tick()
            except Exception as e:
                # A caller's callback (on_snapshot, on_watchdog, cpu_busy_fn) or a bug:
                # stop the worker and let run_attempt raise it. Git errors are handled below.
                self.callback_error = e
                self.stop.request(StopReason.EXTERNAL, "collector error")
                return

    def _sample_cpu(self) -> None:
        if self.pgid is None:
            return
        busy = self.cpu_busy_fn(self.pgid)
        if busy is not None:
            self.watch.cpu(busy)

    def _snapshot(self) -> None:
        try:
            # The work tree is read outside the repository lock (it can be large); the
            # lock covers only the commit and the ref (§7.3, see snapshot_wip).
            tree = self.canonical.collect_tree(
                self.worktree,
                base_tree=self.plan.start_tree,
                keep_hidden=self.hidden,
                hidden_tree=self.plan.seed_tree,
                refuse_links_into=self.link_guard,
            )
            with self.canonical.lock():
                snap = self.canonical.snapshot_wip(
                    self.worktree,
                    self.plan.attempt_id,
                    self.plan.base_commit,
                    start_tree=self.plan.start_tree,
                    tree=tree,
                )
        except (GitError, CollectError, RepoLockTimeout, OSError) as e:
            self.errors.append(f"snapshot: {type(e).__name__}: {e}")
            return
        self.snapshots += 1
        self.watch.snapshot(snap.tree)
        if self.on_snapshot is not None:
            self.on_snapshot(snap)


def _jsonable(value: Any) -> Any:
    if dataclasses.is_dataclass(value) and not isinstance(value, type):
        return {f.name: _jsonable(getattr(value, f.name)) for f in dataclasses.fields(value)}
    if isinstance(value, Enum):
        return value.value
    if isinstance(value, Mapping):
        return {str(k): _jsonable(v) for k, v in value.items()}
    if isinstance(value, list | tuple):
        return [_jsonable(v) for v in value]
    if value is None or isinstance(value, bool | int | float | str):
        return value
    return str(value)


def _cut(text: str, limit: int) -> str:
    return text if len(text) <= limit else text[:limit] + f" … ({len(text) - limit} more chars)"


def _clean_obj(obj: Any, redactor: redact.Redactor) -> Any:
    """Controls stripped first (so nothing splits a token), then secrets masked."""

    def strip(v: Any) -> Any:
        if isinstance(v, str):
            return strip_controls(v)
        if isinstance(v, dict):
            return {strip_controls(str(k)): strip(x) for k, x in v.items()}
        if isinstance(v, list):
            return [strip(x) for x in v]
        return v

    return redactor.redact_obj(strip(obj))


def _event_record(index: int, ev: Event, t: float, redactor: redact.Redactor) -> dict[str, Any]:
    rec: dict[str, Any] = {"i": index, "t": round(t, 3), "type": type(ev).__name__, "harness": ev.harness}
    for f in dataclasses.fields(ev):
        if f.name in ("raw", "harness"):
            continue
        rec[f.name] = _jsonable(getattr(ev, f.name))
    if isinstance(ev, Text):
        rec["text"] = _cut(ev.text, LOG_TEXT_MAX)
    if isinstance(ev, ToolUse | Result):
        for key in ("input", "structured", "text", "denials"):
            if key in rec and rec[key] is not None:
                dumped = json.dumps(rec[key], ensure_ascii=False, default=str)
                if len(dumped) > LOG_VALUE_MAX:
                    rec[key] = _cut(dumped, LOG_VALUE_MAX)
    if isinstance(ev, Unknown):
        rec["raw"] = _cut(json.dumps(_jsonable(ev.raw), ensure_ascii=False, default=str), LOG_VALUE_MAX)
    return _clean_obj(rec, redactor)


@dataclass
class _JoinedText:
    """Consecutive Text events of a CLI that streams one answer in pieces (agy 1.5.25
    ``text_delta`` chunks, ``Capability.text_chunks``), logged as one Text record: redacted
    whole, so a secret split across chunks never lands in events.jsonl as two halves no
    pattern matches. Keeps LOG_TEXT_MAX + LOG_TEXT_MARGIN characters; the rest is counted."""

    index: int
    t: float
    harness: str
    parts: list[str] = field(default_factory=list)
    kept: int = 0
    dropped: int = 0
    chunks: int = 0

    def add(self, text: str) -> None:
        self.chunks += 1
        keep = text[: max(0, LOG_TEXT_MAX + LOG_TEXT_MARGIN - self.kept)]
        if keep:
            self.parts.append(keep)
            self.kept += len(keep)
        self.dropped += len(text) - len(keep)

    def record(self, redactor: redact.Redactor) -> dict[str, Any]:
        text = redactor.redact(strip_controls("".join(self.parts)))
        if self.dropped:
            # What was kept ends inside the text that came next; its last stretch may hold
            # a token cut in two, which no pattern matches, so that stretch goes too.
            text = text[: max(0, len(text) - LOG_TEXT_MARGIN)] + f" … ({self.dropped}+ more chars)"
        rec = {
            "i": self.index,
            "t": round(self.t, 3),
            "type": Text.__name__,
            "harness": self.harness,
            "text": _cut(text, LOG_TEXT_MAX),
            "chunks": self.chunks,
        }
        return _clean_obj(rec, redactor)


class _EventLog:
    """``attempt_dir/events.jsonl`` (0600): cleaned, redacted events for `orch log attempt`.

    ``join_text``: consecutive Text events become one record (``_JoinedText``), written
    when another event or record comes or the log closes."""

    def __init__(self, path: Path, redactor: redact.Redactor, *, join_text: bool = False) -> None:
        flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_APPEND | os.O_CLOEXEC
        fd = os.open(path, flags, 0o600)
        self.path = path
        self._f = os.fdopen(fd, "w", encoding="utf-8")
        self._redactor = redactor
        self._lock = threading.Lock()
        self._join_text = join_text
        self._text: _JoinedText | None = None

    def write(self, record: Mapping[str, Any]) -> None:
        line = json.dumps(_clean_obj(_jsonable(record), self._redactor), ensure_ascii=False, sort_keys=True)
        self._write(line)

    def event(self, index: int, ev: Event, t: float) -> None:
        if self._join_text and isinstance(ev, Text):
            with self._lock:
                if self._text is not None and self._text.harness != ev.harness:
                    self._flush_text()
                if self._text is None:
                    self._text = _JoinedText(index=index, t=t, harness=ev.harness)
                self._text.add(ev.text)
            return
        record = _event_record(index, ev, t, self._redactor)
        self._write(json.dumps(record, ensure_ascii=False, sort_keys=True, default=str))

    def _write(self, line: str) -> None:
        with self._lock:
            self._flush_text()
            if not self._f.closed:
                self._f.write(line + "\n")
                self._f.flush()

    def _flush_text(self) -> None:
        """Write the joined text so far (the lock held)."""
        joined, self._text = self._text, None
        if joined is None or self._f.closed:
            return
        self._f.write(json.dumps(joined.record(self._redactor), ensure_ascii=False, sort_keys=True) + "\n")
        self._f.flush()

    def close(self) -> None:
        with self._lock:
            self._flush_text()
            self._f.close()


def _redactor(credential: Credential, *, patterns: bool = True) -> redact.Redactor:
    known = [credential.value] if credential.value and len(credential.value) >= redact.MIN_SECRET_LEN else []
    return redact.Redactor(known, patterns=redact.PATTERNS if patterns else ())


def _dump(value: Any) -> str:
    if isinstance(value, str):
        return value
    return json.dumps(value, ensure_ascii=False, default=str)


#: A finding and the text it matched. The text stays in memory: it goes to git on
#: stdin (``_already_in_tree``) and is never logged or returned.
_Match = tuple[LeakFinding, str]


def _matches(redactor: redact.Redactor, text: str, location: str) -> list[_Match]:
    clean = strip_controls(text)
    return [
        (LeakFinding(kind=f.kind, location=location, registered=f.registered), clean[f.start : f.end])
        for f in redactor.find(clean)
    ]


def _file_matches(redactor: redact.Redactor, path: str, text: str) -> list[_Match]:
    clean = strip_controls(text)
    return [
        (
            LeakFinding(
                kind=f.kind,
                location=f"file {path}:{clean.count(chr(10), 0, f.start) + 1}",
                registered=f.registered,
            ),
            clean[f.start : f.end],
        )
        for f in redactor.find(clean)
    ]


def _already_in_tree(canonical: Canonical, tree: str, texts: set[str]) -> set[str]:
    """The ``texts`` that the tree's files already hold. One ``git grep`` over the
    tree, patterns on stdin (never in argv). On a git error none are (all count)."""
    if not texts:
        return set()
    try:
        res = canonical.run(
            ["grep", "-I", "-h", "-o", "-F", "--no-line-number", "--no-column", "-f", "-", tree],
            input="\n".join(sorted(texts)).encode("utf-8"),
            ok=(0, 1),
        )
    except (GitError, OSError):
        return set()
    lines = res.stdout.decode("utf-8", "replace").splitlines()
    return {t for t in texts if any(t in line for line in lines)}


def _new_leaks(canonical: Canonical, start_tree: str, found: list[_Match]) -> list[LeakFinding]:
    """§6.4 findings that this attempt brought in. P1a-DEFAULT: a pattern match whose
    exact text is already in the start tree (example keys in docs and fixtures, read
    back by a tool, copied or kept in an edited file) is not a new leak and is left
    out, wherever it shows (stream, stderr, changed file). A registered credential
    (the attempt's own) always counts."""
    pieces = {t: _text_lines(t) for f, t in found if not f.registered}
    in_tree = _already_in_tree(canonical, start_tree, {p for ps in pieces.values() for p in ps})
    # A multi-line match (a PEM key) is known when each of its lines is in the tree.
    known = {t for t, ps in pieces.items() if ps and all(p in in_tree for p in ps)}
    return [f for f, t in found if f.registered or t not in known]


#: Line breaks of a match, real or as the two characters a JSON dump writes.
_LINE_BREAKS = re.compile(r"\r\n|\r|\n|\\r\\n|\\n|\\r")


def _text_lines(text: str) -> list[str]:
    return [p.strip() for p in _LINE_BREAKS.split(text) if p.strip()]


def _served_model(served: Sequence[str], requested: str) -> str | None:
    """The model recorded for the attempt (§8.4 diversity reads it).

    P1a-DEFAULT: the served model that is the requested one (exact, else a CLI alias
    such as "sonnet" naming a full served id, ``router.same_model``), else the first
    one reported. A helper model the CLI also used (a small model for side tasks)
    is not the build's model.
    """
    return next(
        (m for m in served if m == requested),
        next((m for m in served if same_model(m, requested)), served[0] if served else None),
    )


def _private_dir(path: Path) -> None:
    os.mkdir(path, 0o700)
    os.chmod(path, 0o700)  # umask may have removed bits; never adds


def _remove_tree(path: Path) -> str | None:
    """Remove a directory the worker may have made read-only. Error text or None."""
    if not os.path.lexists(path):
        return None

    def onexc(func: Callable[..., Any], p: str, exc: BaseException) -> None:
        with contextlib.suppress(OSError):
            os.chmod(os.path.dirname(p), 0o700)
        with contextlib.suppress(OSError):
            if not stat.S_ISLNK(os.lstat(p).st_mode):
                os.chmod(p, 0o700)
        func(p)

    try:
        shutil.rmtree(path, onexc=onexc)
    except OSError as e:
        return f"{path.name}: {type(e).__name__}: {e.strerror or e}"
    return None


def remove_worktree(path: Path) -> str | None:
    """Remove an attempt's worktree (read-only parts included). Error text or None."""
    return _remove_tree(path)


def _default_cpu_busy(pgid: int) -> bool | None:
    # The wrapper (pid == pgid) only waits; the CLI and its tools count.
    return ps_group_cpu_busy(pgid, exclude_pids=(pgid,))


def _validate(plan: AttemptPlan, adapter: WorkerAdapter) -> None:
    if not ids.is_id(plan.attempt_id, ids.Kind.ATTEMPT):
        raise ValueError(f"bad attempt id: {plan.attempt_id!r}")
    if not plan.timeout_s > 0 or not plan.collect_interval_s > 0 or not plan.self_deadline_margin_s >= 0:
        raise ValueError("timeout_s and collect_interval_s must be positive, the margin not negative")
    cap = plan.max_tool_calls
    if isinstance(cap, str) and cap != TOOL_CALLS_BY_DEADLINE:
        raise ValueError(f"bad max_tool_calls: {cap!r}")
    if isinstance(cap, int) and cap < 1:
        raise ValueError("max_tool_calls must be at least 1")
    if not os.path.isabs(plan.exe):
        raise ValueError("exe must be an absolute path (§4.7)")
    if not (os.path.isfile(plan.exe) and os.access(plan.exe, os.X_OK)):
        # Gone between detection and spawn (an update replaced it): a setup problem
        # that may pass, not a harness drift that turns every offering of it off.
        raise AttemptSetupError(f"CLI executable is missing or not executable: {os.path.basename(plan.exe)}")
    if plan.offering.harness != adapter.harness:
        raise ValueError(f"offering harness {plan.offering.harness!r} != adapter {adapter.harness!r}")


def _not_started(plan: AttemptPlan, outcome: Outcome, reason: str) -> AttemptResult:
    cls = Classification(outcome=outcome, reason=reason, counts_as_failure=False)
    return _result(plan, cls, outcome=outcome, reason=reason, counts=False, events_log=None)


def _result(
    plan: AttemptPlan,
    cls: Classification,
    *,
    outcome: Outcome,
    reason: str,
    counts: bool,
    events_log: Path | None,
    **kw: Any,
) -> AttemptResult:
    fields: dict[str, Any] = {
        "worker_status": None,
        "blocked_reason": None,
        "claims": None,
        "result_tree": None,
        "result_commit": None,
        "changed": (),
        "usage": AttemptUsage(),
        "served_models": (),
        "cli_version": None,
        "leak_findings": (),
        "leak_stop": False,
        "exit_code": None,
        "term_signal": None,
        "timed_out": False,
        "killed_by_manager": False,
        "tool_calls": 0,
        "duration_s": 0.0,
        "stop_reason": None,
        "spawned": False,
        "pgid": None,
        "watchdog_hit": None,
        "watchdog_warnings": (),
        "problems": (),
        "self_deadline": None,
        "collect_error": None,
        "cleanup_errors": (),
    }
    fields.update(kw)
    return AttemptResult(
        attempt_id=plan.attempt_id,
        outcome=outcome,
        reason=reason,
        counts_as_failure=counts,
        classification=cls,
        exhausted_until=cls.exhausted_until,
        limit_window=cls.limit_window,
        events_log=events_log,
        **fields,
    )


# --------------------------------------------------------------------------- run


def run_attempt(
    plan: AttemptPlan,
    *,
    canonical: Canonical,
    paths: Paths,
    adapter: WorkerAdapter,
    on_spawn: Callable[[SpawnInfo], None] | None = None,
    on_snapshot: Callable[[WipSnapshot], None] | None = None,
    on_event: Callable[[Event], None] | None = None,
    on_watchdog: Callable[[WatchdogSignal], None] | None = None,
    stop_event: threading.Event | None = None,
    clock: Callable[[], float] = time.monotonic,
    cpu_busy_fn: Callable[[int], bool | None] | None = None,
    pressure_fraction_fn: Callable[[], float] | None = None,
    shed_flag: threading.Event | None = None,
    watchdog_config: WatchdogConfig | None = None,
    tick_s: float = DEFAULT_TICK_S,
    sigint_grace: float = 30.0,
    term_grace: float = 10.0,
    self_deadline_grace_s: float = selfdeadline.DEFAULT_GRACE_S,
    init_timeout_s: float | None = DEFAULT_INIT_TIMEOUT_S,
    manager_pid: int | None = None,
    keep_worktree: bool = False,
    agy_usage: Callable[[str], bool | None] | None = None,
) -> AttemptResult:
    """Run one R1 attempt (see the module docstring). Never touches the DB.

    Threads: ``on_spawn`` and ``on_event`` run on the calling thread (proc's
    supervisor loop); ``on_snapshot`` and ``on_watchdog`` run on the collector
    thread (``on_watchdog`` also on the calling thread for event-driven rules).
    Callbacks must only hand data to the manager's main thread. One that raises
    stops the worker and the error propagates from ``run_attempt``.

    ``stop_event``: set by the manager to stop the attempt (orch stop, shedding);
    classified superseded unless a fixed rule was hit (§5). ``shed_flag``: set
    before ``stop_event`` when the stop is a §17.5 shed (resource_pressure).
    ``clock`` drives the watchdog and the collector (default monotonic, see the
    module docstring); event-log timestamps, ``classify`` and the self-deadline use
    the wall clock. ``cpu_busy_fn(pgid)``: default samples ``ps`` (§7.3).
    ``pressure_fraction_fn()``: share of the attempt the place was under pressure (§17.3).
    ``agy_usage(model)``: the free ``agy usage`` check (DN-12), asked once when an agy run
    ended on a 429 that §4.4 rule 9 decides; True: quota left, False: spent, None: unknown.
    """
    _validate(plan, adapter)
    if shed_flag is not None and shed_flag.is_set():
        return _not_started(plan, Outcome.RESOURCE_PRESSURE, "시작 전에 덜어냄")
    if stop_event is not None and stop_event.is_set():
        return _not_started(plan, Outcome.SUPERSEDED, "시작 전에 멈춤")

    worktree = paths.worktree(plan.attempt_id)
    adir = paths.attempt_dir(plan.attempt_id)
    home, tmp, state = adir / "home", adir / "tmp", adir / "state"
    # P1a-DEFAULT (§7.2, §9.3): workspace rule files the CLI would put into the model
    # (agy AGENTS.md, GEMINI.md, .agents/) are left out of the worktree and kept from the
    # seed or start tree at collection; one the worker writes is a protected-file change.
    hidden = workspace_rule_hider(getattr(adapter, "capability", None))
    redactor = _redactor(plan.credential)
    started_at = clock()

    # 1-3. Setup. Nothing is spawned yet; on error remove what we made.
    for d in (worktree, adir):
        if os.path.lexists(d):
            raise AttemptSetupError(f"{d.name} already exists: attempt ids are never reused")
    created: list[Path] = []
    try:
        for parent in (worktree.parent, adir.parent):
            parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        for d in (worktree, adir, home, tmp, state):
            _private_dir(d)
            created.append(d)
        with canonical.lock():
            canonical.materialize(plan.seed_tree or plan.start_tree, worktree, hide=hidden)
        spec = LaunchSpec(
            role=Role.R1,
            exe=plan.exe,
            workdir=worktree,
            home=home,
            state_dir=state,
            tmpdir=tmp,
            git_config_global=paths.git_config,
            model=plan.offering.model,
            credential=plan.credential,
            effort=plan.effort,
            prompt=plan.prompt,
            json_schema=plan.json_schema,
            source_env=plan.source_env,
            allow_google_ai_credits=plan.allow_google_ai_credits,
            login_home=plan.login_home,
            write_deny=plan.write_deny,
        )
        # allowed_cli_versions (versions orch.cliver followed) is added by the manager's
        # adapter wrapper (manager.__main__.follow_allowed_versions), not here.
        launch = adapter.build_launch(spec)
        deadline_epoch = time.time() + plan.timeout_s + plan.self_deadline_margin_s
        report_path = adir / SELF_DEADLINE_REPORT
        wrapped = wrap_launch(
            launch,
            deadline_epoch=deadline_epoch,
            parent_pid=manager_pid if manager_pid is not None else os.getpid(),
            report_path=report_path,
            grace_s=self_deadline_grace_s,
        )
        capability = getattr(adapter, "capability", None)
        log = _EventLog(
            adir / EVENTS_LOG, redactor, join_text=bool(getattr(capability, "text_chunks", False))
        )
    except Exception as e:
        for d in (worktree, adir):
            if d in created:
                _remove_tree(d)
        raise AttemptSetupError(f"attempt {plan.attempt_id} setup failed: {type(e).__name__}: {e}") from e

    # 4. Run.
    stop = _AttemptStop(stop_event)
    wd = Watchdog(
        started_at=started_at, timeout_s=plan.timeout_s, start_tree=plan.start_tree, config=watchdog_config
    )
    watch = _Watch(wd, stop, clock, on_watchdog)
    collector = _Collector(
        plan=plan,
        canonical=canonical,
        worktree=worktree,
        watch=watch,
        stop=stop,
        clock=clock,
        tick_s=tick_s,
        on_snapshot=on_snapshot,
        cpu_busy_fn=cpu_busy_fn or _default_cpu_busy,
        hidden=hidden,
        link_guard=launch.link_guard,
    )
    # P1a-DEFAULT: only the attempt's own (registered) credential stops the worker at
    # once (§6.4 "즉시"); pattern-only findings are reported after the run, since test
    # fixtures, docs and code legitimately contain token-shaped text.
    live = _redactor(plan.credential, patterns=False)
    counter = itertools.count()
    leak_stop = False

    def _on_spawn(running: proc.Running) -> None:
        collector.pgid = running.pgid
        log.write({"type": "spawn", "t": time.time(), "pid": running.pid, "pgid": running.pgid})
        if on_spawn is not None:
            on_spawn(
                SpawnInfo(
                    attempt_id=plan.attempt_id,
                    pid=running.pid,
                    pgid=running.pgid,
                    self_deadline_epoch=deadline_epoch,
                )
            )

    def _on_event(ev: Event) -> None:
        nonlocal leak_stop
        log.event(next(counter), ev, time.time())
        if ev.raw is not None and live.find(_dump(ev.raw)):
            # §6.4 "즉시": no SIGINT turn end, the group gets SIGTERM at once.
            leak_stop = stop.request(StopReason.EXTERNAL, LEAK_STOP_DETAIL, immediate=True) or leak_stop
        watch.event(ev)
        if watch.wants_snapshot:
            collector.poke()
        if on_event is not None:
            on_event(ev)

    error: BaseException | None = None
    run: proc.RunResult | None = None
    collector.start()
    try:
        run = proc.run(
            wrapped,
            PrecheckedAdapter(adapter, launch),
            deadline_s=plan.timeout_s,
            sigint_grace=sigint_grace,
            term_grace=term_grace,
            max_tool_calls=plan.tool_call_limit,
            init_timeout_s=init_timeout_s,
            on_event=_on_event,
            on_spawn=_on_spawn,
            stop_event=stop,
        )
    except BaseException as e:  # a callback raised; proc already killed the group
        error = e
    finally:
        collector.finish()
        watch.close()
    if error is None and collector.callback_error is not None:
        error = collector.callback_error

    # 5. Final snapshot (the wip ref keeps the work), then everything read-only.
    snap: WipSnapshot | None = None
    collect_error: str | None = None
    spawned = run is not None and run.spawned and run.stop_reason not in NOT_SPAWNED
    if spawned or error is not None:
        snap, collect_error = _final_snapshot(canonical, worktree, plan, hidden, launch.link_guard)
    uncollected = _uncollected(canonical, worktree, plan) if snap is not None and error is None else None
    # The work tree itself was refused (gitops.WorkTreeRefused), see WORK_TREE_REFUSED_REASON.
    tree_refused = snap is None and (collect_error or "").startswith(f"{WorkTreeRefused.__name__}:")
    # P1a-DEFAULT: without a final snapshot the change set is unknown; the worktree
    # stays so the work is not lost (the last collector snapshot may be older).
    kept = (spawned or error is not None) and snap is None
    keep = keep_worktree or kept

    cleanup_errors: list[str] = []
    try:
        if error is not None:
            log.write({"type": "attempt_error", "t": time.time(), "error": type(error).__name__})
            raise error
        assert run is not None
        result = _finish(
            plan,
            canonical=canonical,
            run=run,
            spawned=spawned,
            snap=snap,
            collect_error=collect_error,
            tree_refused=tree_refused,
            adapter=adapter,
            redactor=redactor,
            wd=wd,
            stop=stop,
            leak_stop=leak_stop,
            report=read_self_deadline_report(adir / SELF_DEADLINE_REPORT),
            shed=shed_flag is not None and shed_flag.is_set(),
            pressure=pressure_fraction_fn() if pressure_fraction_fn is not None else 0.0,
            now=time.time(),
            collector_errors=tuple(collector.errors),
            agy_usage=agy_usage,
        )
        log.write(
            {
                "type": "attempt_end",
                "t": time.time(),
                "outcome": result.outcome,
                "reason": result.reason,
                "worker_status": result.worker_status,
                "result_tree": result.result_tree,
                "leaks": len(result.leak_findings),
            }
        )
    finally:
        log.close()
        # P1a-DEFAULT: the state dir (adapter settings, events.jsonl, wrapper report)
        # stays for `orch log attempt`; the wip ref keeps the work tree.
        for d in (home, tmp) if keep else (worktree, home, tmp):
            err = _remove_tree(d)
            if err is not None:
                cleanup_errors.append(err)
    if kept and worktree.exists():
        result = dataclasses.replace(result, kept_worktree=worktree)
    if uncollected is not None:
        result = dataclasses.replace(result, uncollected=uncollected)
    if result.leak_stop or any(f.registered for f in result.leak_findings):
        result = _quarantine_leak(
            result, canonical=canonical, plan=plan, dirs=(worktree, state), errors=cleanup_errors
        )
    return dataclasses.replace(result, cleanup_errors=tuple(cleanup_errors), events_log=log.path)


def _final_snapshot(
    canonical: Canonical,
    worktree: Path,
    plan: AttemptPlan,
    hidden: Callable[[str], bool] | None = None,
    link_guard: Sequence[Path] = (),
) -> tuple[WipSnapshot | None, str | None]:
    """The last wip snapshot, or the error as ``"<exception type>: <message>"`` (a
    ``WorkTreeRefused`` one is the worker's doing, see WORK_TREE_REFUSED_REASON). A busy
    repository lock is waited for again, up to ``FINAL_SNAPSHOT_TRIES`` times; any other
    error ends the collection."""
    error: str | None = None
    # Read once, outside the repository lock: after `orch stop` every attempt of a repo
    # takes its final snapshot at the same time, and holding the lock while each work
    # tree is hashed would make them wait for one another (and keep their cards RUNNING).
    try:
        # Hidden paths come back from the tree the worktree was made from: a resumed
        # attempt's seed may hold a stopped (claude) attempt's change to them.
        tree = canonical.collect_tree(
            worktree,
            base_tree=plan.start_tree,
            keep_hidden=hidden,
            hidden_tree=plan.seed_tree,
            refuse_links_into=link_guard,
        )
    except (GitError, CollectError, OSError) as e:
        return None, f"{type(e).__name__}: {e}"
    for _ in range(FINAL_SNAPSHOT_TRIES):
        try:
            with canonical.lock():
                snap = canonical.snapshot_wip(
                    worktree, plan.attempt_id, plan.base_commit, start_tree=plan.start_tree, tree=tree
                )
            return snap, None
        except RepoLockTimeout as e:
            error = f"{type(e).__name__}: {e}"
        except (GitError, CollectError, OSError) as e:
            return None, f"{type(e).__name__}: {e}"
    return None, error


def _quarantine_leak(
    result: AttemptResult,
    *,
    canonical: Canonical,
    plan: AttemptPlan,
    dirs: tuple[Path, ...],
    errors: list[str],
) -> AttemptResult:
    """§6.4: the attempt's own credential leaked. Its snapshot (``refs/orch/wip/<A>``),
    a kept worktree and the CLI's state dir (its unredacted transcript) are removed;
    events.jsonl, redacted, stays. P1a-DEFAULT: the unreachable git objects go at the
    next gc."""
    ref = WIP_PREFIX + plan.attempt_id
    try:
        with canonical.lock():
            if canonical.ref_value(ref) is not None:
                canonical.delete_ref(ref)
    except (GitError, RepoLockTimeout, OSError) as e:
        errors.append(f"leak: wip ref not removed: {type(e).__name__}")
    for d in dirs:
        err = _remove_tree(d)
        if err is not None:
            errors.append(f"leak: {err}")
    return dataclasses.replace(
        result, result_tree=None, result_commit=None, changed=(), kept_worktree=None, uncollected=None
    )


def _uncollected(canonical: Canonical, worktree: Path, plan: AttemptPlan) -> Uncollected | None:
    """What the final snapshot left out under the card's ``owns_paths`` (DN-22). Best
    effort: None when the listing fails (the result does not depend on it)."""
    owns = tuple(plan.card.spec.owns_paths)

    def in_owns(path: str) -> bool:
        if path.endswith("/"):
            return any(protected.globs_may_overlap(path + "**", g, casefold=False) for g in owns)
        return protected.matches_any(path, owns)

    try:
        return canonical.uncollected(worktree, base_tree=plan.start_tree, keep=in_owns)
    except Exception:  # git trouble, a racing tree: the handoff just lacks the note
        return None


def snapshot_leaks(canonical: Canonical, start_tree: str, tree: str) -> list[LeakFinding]:
    """§6.4 pattern findings in the files ``tree`` changed from ``start_tree`` that the
    start tree does not already hold (the same rule as an attempt's own file scan). For
    a snapshot read back without its attempt (DN-15, recovery). Raises GitError."""
    found: list[_Match] = []
    redactor = redact.Redactor()
    for ch in canonical.changes(start_tree, tree):
        if ch.new_blob is None or ch.is_symlink or ch.status == "D":
            continue
        blob = canonical.blob_text(ch.new_blob)
        if not blob.binary:
            found += _file_matches(redactor, ch.path, blob.text)
    return _new_leaks(canonical, start_tree, found)


def _finish(
    plan: AttemptPlan,
    *,
    canonical: Canonical,
    run: proc.RunResult,
    spawned: bool,
    snap: WipSnapshot | None,
    collect_error: str | None,
    tree_refused: bool = False,
    adapter: WorkerAdapter,
    redactor: redact.Redactor,
    wd: Watchdog,
    stop: StopRequest,
    leak_stop: bool,
    report: SelfDeadlineReport | None,
    shed: bool,
    pressure: float,
    now: float,
    collector_errors: tuple[str, ...],
    agy_usage: Callable[[str], bool | None] | None = None,
) -> AttemptResult:
    harness = adapter.harness
    events = list(run.events)
    hit = wd.hit
    watchdog_hit = hit is not None and run.stop_reason is StopReason.WATCHDOG

    # Classification (§5).
    exit_code, term_signal = run.exit_code, run.term_signal
    self_stopped = report is not None and report.reason in SELF_STOP_REASONS
    agy_quota_left: bool | None = None
    if not spawned:
        codes = ", ".join(p.code for p in run.problems) or "none"
        stage = run.stop_reason.value if run.stop_reason is not None else "not spawned"
        if run.problems and all(p.code in TRANSIENT_START_CODES for p in run.problems):
            cls = Classification(
                outcome=Outcome.TRANSIENT,
                reason=f"{START_FAILED_REASON} ({stage}: {codes})",
                counts_as_failure=False,
            )
        elif run.problems and all(p.code in POLICY_START_CODES for p in run.problems):
            cls = Classification(
                outcome=Outcome.TRANSIENT,
                reason=f"{POLICY_START_REASON} ({stage}: {codes})",
                counts_as_failure=False,
            )
        else:
            cls = Classification(
                outcome=Outcome.HARNESS_DRIFT,
                reason=f"시작 전 검사에서 거부 ({stage}: {codes})",
                counts_as_failure=False,
            )
    else:
        facts = run_facts(
            run,
            harness=harness,
            pressure_fraction=pressure,
            shed_by_manager=shed,
            watchdog_rule_hit=watchdog_hit,
        )
        if self_stopped:
            # The wrapper stopped the worker itself (§2.1): the manager's deadline in effect.
            facts = dataclasses.replace(facts, timed_out=True, killed_by_manager=True)
        stalled_idle = watchdog_hit and hit is not None and hit.rule == HitRule.STALL and run.tool_calls == 0
        if stalled_idle:
            # P1a-DEFAULT (STALL_NO_CALLS_REASON): classified like a 0-call timeout (§5).
            facts = dataclasses.replace(facts, timed_out=True)
        if report is not None and report.reason != "running" and report.child_pid is not None:
            # The CLI's own ending, not the wrapper's (they differ only after a self stop).
            exit_code, term_signal = report.child_exit, report.signal
            facts = dataclasses.replace(facts, exit_code=exit_code, term_signal=term_signal)
        evs = events_for_classify(run, harness)
        cls = classify(evs, facts, now=now)
        if agy_usage is not None and agy_usage_needed(evs, facts, now=now):
            # DN-12 (§4.4 rule 9): the free `agy usage` once, then classify with both facts.
            try:
                answer = agy_usage(plan.offering.model)
            except Exception:  # the check failed: the 429 stays a transient refusal
                answer = None
            if isinstance(answer, bool):
                agy_quota_left = answer
                facts = dataclasses.replace(
                    facts,
                    agy_quota_remaining=answer,
                    prior_content_blocks_same_card=max(0, plan.prior_content_blocks),
                )
                cls = classify(evs, facts, now=now)

    # Worker status (§10).
    results = [e for e in events if isinstance(e, Result)]
    final = results[-1] if results else None
    status = (
        parse_worker_status(final.structured) if final is not None and final.structured is not None else None
    )
    outcome, reason, counts = cls.outcome, cls.reason, cls.counts_as_failure
    if watchdog_hit and hit is not None and outcome is Outcome.TASK_FAIL:
        reason = f"감시 규칙으로 멈춤: {hit.detail}"
    if watchdog_hit and hit is not None and outcome is Outcome.TIMEOUT_INFRA and hit.rule == HitRule.STALL:
        reason = f"{STALL_NO_CALLS_REASON}: {hit.detail}"
    if run.stop_reason is StopReason.MAX_TOOL_CALLS and outcome is Outcome.TASK_FAIL:
        reason = f"감시 규칙으로 멈춤: 도구 호출 상한({plan.tool_call_limit}회)을 넘음"
    if leak_stop and stop.detail == LEAK_STOP_DETAIL and outcome is Outcome.SUPERSEDED:
        reason = LEAK_STOP_REASON
    no_status = outcome is Outcome.SUCCEEDED and status is None
    if outcome is Outcome.SUCCEEDED:
        if status is None:
            # P1a-DEFAULT: a clean exit without a valid structured status is task_fail.
            outcome, reason, counts = Outcome.TASK_FAIL, NO_STATUS_REASON, True
        elif status.status == STATUS_BLOCKED:
            # Not a failure: the manager holds the card (§10, §14 P1a).
            reason, counts = f"작업자가 막힘을 보고함: {status.blocked_reason}", False

    # Leak scan (§6.4): stream (every raw object once), stderr tail, changed files.
    found: list[_Match] = []
    seen: set[int] = set()
    for i, ev in enumerate(events):
        if ev.raw is None or id(ev.raw) in seen:
            continue
        seen.add(id(ev.raw))
        found += _matches(redactor, _dump(ev.raw), f"event {i} {type(ev).__name__}")
    if run.stderr_tail:
        found += _matches(redactor, run.stderr_tail, "stderr")
    changed: tuple[Change, ...] = ()
    changes_known = False
    if snap is not None:
        try:
            changed = tuple(canonical.changes(plan.start_tree, snap.tree))
            changes_known = True
            for ch in changed:
                if ch.new_blob is None or ch.is_symlink or ch.status == "D":
                    continue
                blob = canonical.blob_text(ch.new_blob)
                if blob.binary:  # P1a-DEFAULT: binary files are not scanned
                    continue
                found += _file_matches(redactor, ch.path, blob.text)
        except (GitError, OSError) as e:
            collect_error = collect_error or f"{type(e).__name__}: {e}"
    leaks = _new_leaks(canonical, plan.start_tree, found)
    finished = outcome is Outcome.SUCCEEDED and status is not None and status.status != STATUS_BLOCKED
    if finished and not changes_known and tree_refused:
        # The tree it left cannot be collected (gitops.WorkTreeRefused): a counted failure,
        # or each infra retry would start another paid run on the same kind of tree.
        detail = strip_controls(collect_error or "")[:200]
        outcome, reason, counts = Outcome.TASK_FAIL, f"{WORK_TREE_REFUSED_REASON}: {detail}", True
    elif finished and not changes_known:
        # A finished worker whose change set is unknown: not its fault, not usable (§5 infra).
        outcome, reason, counts = Outcome.TRANSIENT, SNAPSHOT_FAILED_REASON, False
    elif no_status and changes_known and changed:
        # DN-17 (a): a status-less clean exit that left a change goes to the checks like
        # a success; they, not the missing report, decide (NO_STATUS_CHECK_REASON).
        outcome, reason, counts = Outcome.SUCCEEDED, NO_STATUS_CHECK_REASON, False
    unique: dict[tuple[str, str], LeakFinding] = {}
    for f in leaks:
        key = (f.kind, f.location)
        if key not in unique or f.registered:
            unique[key] = f

    # Usage (§12) and versions.
    usage = final.usage if final is not None else None
    served = final.served_models if final is not None else ()
    served_model = _served_model(served, plan.offering.model)
    ledger = AttemptUsage(
        served_model=served_model,
        tokens_in=usage.input_tokens if usage else 0,
        tokens_out=usage.output_tokens if usage else 0,
        cache_read_tokens=usage.cache_read_tokens if usage else 0,
        cache_write_tokens=usage.cache_write_tokens if usage else 0,
        usd_est=final.cost_usd if final is not None else None,
    )
    init = next((e for e in events if isinstance(e, Init)), None)
    if collect_error is None and collector_errors and snap is None:
        collect_error = collector_errors[-1]

    return _result(
        plan,
        cls,
        outcome=outcome,
        reason=reason,
        counts=counts,
        events_log=None,
        worker_status=status.status if status is not None else None,
        blocked_reason=status.blocked_reason if status is not None else None,
        claims=status.claims if status is not None else None,
        result_tree=snap.tree if snap is not None else None,
        result_commit=snap.commit if snap is not None else None,
        changed=changed,
        usage=ledger,
        served_models=tuple(served),
        cli_version=init.cli_version if init is not None else None,
        leak_findings=tuple(unique.values()),
        leak_stop=leak_stop,
        exit_code=exit_code,
        term_signal=term_signal,
        timed_out=run.timed_out or self_stopped,
        killed_by_manager=run.killed_by_manager,
        tool_calls=run.tool_calls,
        duration_s=run.duration_s,
        stop_reason=run.stop_reason,
        spawned=spawned,
        pgid=run.pgid,
        watchdog_hit=hit if watchdog_hit else None,
        watchdog_warnings=tuple(wd.warnings),
        problems=tuple(run.problems),
        self_deadline=report,
        collect_error=collect_error,
        leak_signals=leak_signals(run),
        agy_quota_left=agy_quota_left,
    )
