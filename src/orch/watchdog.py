"""Watchdog rules for one worker attempt (DESIGN §7.3, §10, §16.5).

Pure and clock-injected: the caller feeds normalized events, collector snapshot
trees and "is the group busy on CPU" samples, each with the time it observed
them, and asks ``tick(now)`` for the time-based rules. Nothing here starts,
stops or reads a process; ``orch.attempt`` turns a hit into a stop.

Fixed rules (a hit stops the attempt; classify counts it as task_fail, §5, §7.3):

- stall: the snapshot tree unchanged for ``stall_s`` (10 min) AND no new event for
  ``stall_s`` AND the tool processes not busy on CPU (§7.3 "정체").
- repeat_call: the same tool call (name + input hash) ``repeat_calls`` (8) times in a
  row while the snapshot tree stays the same (§7.3 "반복"). The tree is confirmed
  by a snapshot taken after the count was reached (``wants_snapshot``).
- tool_no_result: a tool call without a result for max(30 min, 80% of the time
  limit) (§7.3 "결과 없는 도구 호출").
- same_error: the same failing tool call with the same error text 3 times (§10
  "같은 오류 3회") with the work tree unchanged: a snapshot taken after the third
  failure must show the tree the failures started from (``wants_snapshot``), and a
  tree change resets the counts (P1a-DEFAULT: red-green iteration that edits code
  between test runs is progress, not a runaway).

Warnings (information only, never a stop, §5 last bullet of 3연속 규칙, §16.5):
60% of the time used, stall suspected, a tool waiting for its result, a repeat
streak building up.

The ``detail`` of every signal is short Korean shown to the person (`orch top`).
"""

from __future__ import annotations

import hashlib
import json
import math
import re
import subprocess
from collections import Counter
from collections.abc import Callable, Iterable, Sequence
from dataclasses import dataclass
from enum import StrEnum
from typing import Any

from orch.types import Event, Result, ToolResult, ToolUse


class HitRule(StrEnum):
    STALL = "stall"
    REPEAT_CALL = "repeat_call"
    TOOL_NO_RESULT = "tool_no_result"
    SAME_ERROR = "same_error"


class WarnRule(StrEnum):
    TIME_60 = "time_60"
    STALL_SUSPECTED = "stall_suspected"
    TOOL_WAITING = "tool_waiting"
    REPEATING = "repeating"


@dataclass(frozen=True, kw_only=True)
class WatchdogConfig:
    stall_s: float = 600.0  # §7.3: 10 minutes
    #: P1a-DEFAULT: "정체 의심" after 5 quiet minutes, so the commander hears of it
    #: well before the fixed rule (§16.5: at least 3 minutes before a fixed rule).
    stall_warn_s: float = 300.0
    repeat_calls: int = 8  # §7.3
    #: P1a-DEFAULT: warn when a streak of identical calls reaches 5.
    repeat_warn_calls: int = 5
    tool_wait_min_s: float = 1800.0  # §7.3: max(30 min, 80% of the time limit)
    tool_wait_fraction: float = 0.8
    #: P1a-DEFAULT: "도구 대기" warning at half of the tool-wait limit.
    tool_wait_warn_fraction: float = 0.5
    same_error_count: int = 3  # §10
    time_warn_fraction: float = 0.6  # §16.5 "시간 60%"

    def __post_init__(self) -> None:
        if self.repeat_calls < 2 or self.same_error_count < 2:
            raise ValueError("repeat_calls and same_error_count must be at least 2")
        for name in ("stall_s", "stall_warn_s", "tool_wait_min_s"):
            if not getattr(self, name) > 0:
                raise ValueError(f"{name} must be positive")


@dataclass(frozen=True, kw_only=True)
class WatchdogSignal:
    """One rule outcome. ``hit``: a fixed rule (stop the attempt); else a warning."""

    rule: str  # a HitRule or WarnRule value
    hit: bool
    at: float
    detail: str  # short Korean for the person
    tool: str | None = None


_TOOL_NAME_RE = re.compile(r"[^A-Za-z0-9_.:\-]")
_DIGITS_RE = re.compile(r"\d+")
_SPACE_RE = re.compile(r"\s+")


def _tool_label(name: str | None) -> str:
    """Tool name from the worker's stream, reduced to a safe short label."""
    return _TOOL_NAME_RE.sub("", name or "")[:64] or "?"


def _safe_tool(name: str | None) -> str | None:
    return None if name is None else _tool_label(name)


def _minutes(seconds: float) -> int:
    return max(0, int(seconds // 60))


def call_key(name: str, tool_input: Any) -> str:
    """Identity of a tool call: name + input, hashed (§7.3 "같은 도구 호출")."""
    text = json.dumps([name, tool_input], sort_keys=True, default=str, ensure_ascii=False)
    return hashlib.sha256(text.encode("utf-8")).hexdigest()[:16]


def error_fingerprint(ev: ToolResult) -> str:
    """Hash of a failed tool result's error text, numbers and spacing normalized.

    The text is taken from the vendor object: the content of the block whose
    ``tool_use_id`` matches (Claude), else the first ``error`` value (agy
    ``tool_info.error``). Empty when none is found. P1a-DEFAULT: numbers are
    folded so timings and counts do not make the same error look new.
    """
    found = _find_block_content(ev.raw, ev.tool_use_id, depth=0) if ev.tool_use_id else None
    if found is None:
        found = _find_key(ev.raw, "error", depth=0)
    if found is None:
        return ""
    text = found if isinstance(found, str) else json.dumps(found, sort_keys=True, default=str)
    norm = _SPACE_RE.sub(" ", _DIGITS_RE.sub("0", text)).strip()
    return hashlib.sha256(norm.encode("utf-8")).hexdigest()[:16]


_MAX_DEPTH = 8


def _find_block_content(obj: Any, tool_use_id: str, depth: int) -> Any:
    if depth > _MAX_DEPTH:
        return None
    if isinstance(obj, dict):
        if obj.get("tool_use_id") == tool_use_id and "content" in obj:
            return obj["content"]
        children: Iterable[Any] = obj.values()
    elif isinstance(obj, list):
        children = obj
    else:
        return None
    for child in children:
        got = _find_block_content(child, tool_use_id, depth + 1)
        if got is not None:
            return got
    return None


def _find_key(obj: Any, key: str, depth: int) -> Any:
    if depth > _MAX_DEPTH:
        return None
    if isinstance(obj, dict):
        value = obj.get(key)
        if value not in (None, "", False):
            return value
        children: Iterable[Any] = obj.values()
    elif isinstance(obj, list):
        children = obj
    else:
        return None
    for child in children:
        got = _find_key(child, key, depth + 1)
        if got is not None:
            return got
    return None


class Watchdog:
    """Rule state of one attempt. Not thread-safe: the caller serializes calls."""

    def __init__(
        self,
        *,
        started_at: float,
        timeout_s: float,
        start_tree: str | None = None,
        config: WatchdogConfig | None = None,
    ) -> None:
        if not timeout_s > 0:
            raise ValueError("timeout_s must be positive")
        self.cfg = config or WatchdogConfig()
        self.started_at = started_at
        self.timeout_s = timeout_s
        self.last_event_at = started_at
        self.last_change_at = started_at
        self.last_busy_at: float | None = None
        self.cpu_busy: bool | None = None
        #: The worktree starts as the start tree, so the first unchanged snapshot is no change.
        self.latest_tree = start_tree
        self.last_snapshot_at: float | None = None
        self.pending: dict[str, tuple[str, float]] = {}  # tool_use_id -> (name, started)
        self._call_of: dict[str, tuple[str, str]] = {}  # tool_use_id -> (name, call key)
        self._streak_key: str | None = None
        self._streak_tool = ""
        self._streak_len = 0
        self._streak_base_len = 0
        self._streak_base_tree: str | None = None
        self._streak_reached_at: float | None = None
        self._streak_warned = False
        self._errors: Counter[str] = Counter()
        #: (fingerprint, tool, time) of the error count that reached the limit; a fresh
        #: snapshot must confirm the tree did not change since (like repeat_call).
        self._error_reached: tuple[str, str, float] | None = None
        self._warned: set[str] = set()
        self._stall_warned_for: float | None = None
        self.hit: WatchdogSignal | None = None
        self.warnings: list[WatchdogSignal] = []

    # ------------------------------------------------------------------ inputs

    def on_event(self, ev: Event, now: float) -> list[WatchdogSignal]:
        """Feed one normalized event observed at ``now``."""
        if self.hit is not None:
            return []
        self.last_event_at = max(self.last_event_at, now)
        out: list[WatchdogSignal] = []
        if isinstance(ev, ToolUse):
            key = call_key(ev.name, ev.input)
            if ev.id:
                self.pending[ev.id] = (ev.name, now)
                self._call_of[ev.id] = (ev.name, key)
            if key == self._streak_key:
                self._streak_len += 1
            else:
                self._streak_key, self._streak_tool = key, ev.name
                self._streak_len, self._streak_base_len = 1, 0
                self._streak_base_tree = self.latest_tree
                self._streak_reached_at = None
                self._streak_warned = False
            reps = self._streak_len - self._streak_base_len
            if reps >= self.cfg.repeat_warn_calls and not self._streak_warned:
                self._streak_warned = True
                warn = self._warn(
                    WarnRule.REPEATING,
                    now,
                    f"같은 도구 호출 {reps}회 연속({_tool_label(ev.name)})",
                    ev.name,
                    once=False,
                )
                if warn is not None:
                    out.append(warn)
            if reps >= self.cfg.repeat_calls and self._streak_reached_at is None:
                self._streak_reached_at = now  # a fresh snapshot must confirm the tree
            out += self._check_repeat(now)
        elif isinstance(ev, ToolResult):
            name, key = ("?", "?")
            if ev.tool_use_id:
                self.pending.pop(ev.tool_use_id, None)
                name, key = self._call_of.pop(ev.tool_use_id, (name, key))
            if ev.is_error:
                fp = f"{key}:{error_fingerprint(ev)}"
                self._errors[fp] += 1
                if self._errors[fp] >= self.cfg.same_error_count and self._error_reached is None:
                    self._error_reached = (fp, name, now)  # a fresh snapshot must confirm
        elif isinstance(ev, Result):
            self.pending.clear()  # the turn ended; nothing is still running
        return out

    def on_snapshot(self, tree: str, now: float) -> list[WatchdogSignal]:
        """Feed one collector snapshot tree taken at ``now``."""
        if self.hit is not None:
            return []
        changed = tree != self.latest_tree
        self.latest_tree = tree
        self.last_snapshot_at = now
        if changed:
            self.last_change_at = max(self.last_change_at, now)
            if self._streak_key is not None:
                # The work tree moved during the streak: count again from here.
                self._streak_base_tree = tree
                self._streak_base_len = self._streak_len
                self._streak_reached_at = None
            # The work tree moved between the failures: progress, count errors again.
            self._errors.clear()
            self._error_reached = None
        return self._check_repeat(now) or self._check_same_error(now)

    def on_cpu_sample(self, busy: bool, now: float) -> None:
        """Feed whether the worker's tool processes were busy on CPU at ``now`` (§7.3)."""
        self.cpu_busy = busy
        if busy:
            self.last_busy_at = now if self.last_busy_at is None else max(self.last_busy_at, now)

    @property
    def wants_snapshot(self) -> bool:
        """A repeat streak or an error count reached the limit and needs a snapshot taken after that."""
        if self.hit is not None:
            return False
        for reached in (self._streak_reached_at, self._error_reached[2] if self._error_reached else None):
            if reached is not None and (self.last_snapshot_at is None or self.last_snapshot_at < reached):
                return True
        return False

    # ------------------------------------------------------------------ time rules

    def tick(self, now: float) -> list[WatchdogSignal]:
        """Time-based rules and warnings at ``now``."""
        if self.hit is not None:
            return []
        out: list[WatchdogSignal] = []
        cfg = self.cfg
        if now - self.started_at >= cfg.time_warn_fraction * self.timeout_s:
            warn = self._warn(WarnRule.TIME_60, now, "시간 제한의 60%를 썼습니다")
            if warn is not None:
                out.append(warn)

        limit = max(cfg.tool_wait_min_s, cfg.tool_wait_fraction * self.timeout_s)
        for tool_id, (name, started) in sorted(self.pending.items(), key=lambda kv: kv[1][1]):
            waited = now - started
            if waited >= limit:
                out.append(
                    self._hit(
                        HitRule.TOOL_NO_RESULT,
                        now,
                        f"결과 없는 도구 호출 {_minutes(waited)}분({_tool_label(name)})",
                        name,
                    )
                )
                return out
            if waited >= limit * cfg.tool_wait_warn_fraction:
                warn = self._warn(
                    WarnRule.TOOL_WAITING,
                    now,
                    f"도구 결과 대기 {_minutes(waited)}분({_tool_label(name)})",
                    name,
                    key=f"{WarnRule.TOOL_WAITING}:{tool_id}",
                )
                if warn is not None:
                    out.append(warn)

        quiet_since = max(self.last_event_at, self.last_change_at, self.last_busy_at or -math.inf)
        quiet = now - quiet_since
        if quiet >= cfg.stall_s and self.cpu_busy is not True:
            out.append(
                self._hit(
                    HitRule.STALL,
                    now,
                    f"정체: {_minutes(quiet)}분 동안 작업 트리 변화, 새 이벤트, CPU 사용이 없음",
                )
            )
        elif quiet >= cfg.stall_warn_s and self._stall_warned_for != quiet_since:
            self._stall_warned_for = quiet_since
            sig = WatchdogSignal(
                rule=WarnRule.STALL_SUSPECTED.value,
                hit=False,
                at=now,
                detail=f"정체 의심: {_minutes(quiet)}분 동안 변화 없음",
            )
            self.warnings.append(sig)
            out.append(sig)
        return out

    # ------------------------------------------------------------------ helpers

    def _check_repeat(self, now: float) -> list[WatchdogSignal]:
        reached = self._streak_reached_at
        if (
            reached is None
            or self.last_snapshot_at is None
            or self.last_snapshot_at < reached
            or self.latest_tree != self._streak_base_tree
        ):
            return []
        reps = self._streak_len - self._streak_base_len
        return [
            self._hit(
                HitRule.REPEAT_CALL,
                now,
                f"같은 도구 호출 {reps}회 연속({_tool_label(self._streak_tool)}), 작업 트리 변화 없음",
                self._streak_tool,
            )
        ]

    def _check_same_error(self, now: float) -> list[WatchdogSignal]:
        got = self._error_reached
        if got is None or self.last_snapshot_at is None or self.last_snapshot_at < got[2]:
            return []
        fp, name, _ = got
        return [
            self._hit(HitRule.SAME_ERROR, now, f"같은 오류 {self._errors[fp]}회({_tool_label(name)})", name)
        ]

    def _hit(self, rule: HitRule, now: float, detail: str, tool: str | None = None) -> WatchdogSignal:
        sig = WatchdogSignal(rule=rule.value, hit=True, at=now, detail=detail, tool=_safe_tool(tool))
        if self.hit is None:
            self.hit = sig
        return sig

    def _warn(
        self,
        rule: WarnRule,
        now: float,
        detail: str,
        tool: str | None = None,
        *,
        key: str | None = None,
        once: bool = True,
    ) -> WatchdogSignal | None:
        k = key or rule.value
        if once and k in self._warned:
            return None
        self._warned.add(k)
        sig = WatchdogSignal(rule=rule.value, hit=False, at=now, detail=detail, tool=_safe_tool(tool))
        self.warnings.append(sig)
        return sig


# ---------------------------------------------------------------------- CPU busy (§7.3)

#: ``ps`` with absolute path, every process, no header (macOS ps(1) and procps).
PS_ARGV: tuple[str, ...] = ("/bin/ps", "-A", "-o", "pid=,pgid=,pcpu=")
#: P1a-DEFAULT: a process group counts as busy at this summed %CPU. macOS ``%cpu``
#: is a decaying average over up to a minute (ps(1)); Linux procps reports the
#: lifetime average, so P1c should use /proc deltas there.
CPU_BUSY_PERCENT = 10.0
PS_TIMEOUT_S = 10.0


@dataclass(frozen=True)
class PsRow:
    pid: int
    pgid: int
    pcpu: float


def parse_ps(text: str) -> list[PsRow]:
    """Rows of ``ps -A -o pid=,pgid=,pcpu=`` output; malformed lines are skipped.

    A decimal comma (a locale ps was not asked to avoid) is read as a point.
    """
    rows: list[PsRow] = []
    for line in text.splitlines():
        parts = line.split()
        if len(parts) != 3:
            continue
        try:
            pid, pgid = int(parts[0]), int(parts[1])
            pcpu = float(parts[2].replace(",", "."))
        except ValueError:
            continue
        if pid > 0 and pgid > 0 and math.isfinite(pcpu) and pcpu >= 0:
            rows.append(PsRow(pid, pgid, pcpu))
    return rows


def group_cpu_percent(rows: Sequence[PsRow], pgid: int, *, exclude_pids: Iterable[int] = ()) -> float:
    """Summed %CPU of the members of ``pgid``, without ``exclude_pids`` (e.g. the wrapper)."""
    skip = set(exclude_pids)
    return sum(r.pcpu for r in rows if r.pgid == pgid and r.pid not in skip)


def _run_ps(argv: Sequence[str]) -> str | None:
    try:
        res = subprocess.run(
            list(argv),
            capture_output=True,
            timeout=PS_TIMEOUT_S,
            env={"PATH": "/usr/bin:/bin", "LC_ALL": "C"},
            stdin=subprocess.DEVNULL,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    if res.returncode != 0:
        return None
    return res.stdout.decode("utf-8", "replace")


def ps_group_cpu_busy(
    pgid: int,
    *,
    threshold: float = CPU_BUSY_PERCENT,
    exclude_pids: Iterable[int] = (),
    runner: Callable[[Sequence[str]], str | None] = _run_ps,
) -> bool | None:
    """Whether the group's processes use at least ``threshold`` %CPU. None: unknown."""
    text = runner(PS_ARGV)
    if text is None:
        return None
    return group_cpu_percent(parse_ps(text), pgid, exclude_pids=exclude_pids) >= threshold
