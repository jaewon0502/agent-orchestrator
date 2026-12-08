"""orch's own pinned copy of each agent CLI (DESIGN §4.7; owner decision 3, 2026-12-06).

orch never launches the person's CLI in place: the vendor's installer replaces or
deletes old version files, which would swap the binary under running attempts. It
keeps a copy per version under ``<state_root>/cli/<harness>/`` (dirs 0700)::

    <version>/<exe>   the copied binary (its mode kept)
    .stage-*/<exe>    a private copy while it is checked (removed afterwards)
    state.json        {"v": 1, "harness", "current", "previous", "versions", "refused", "seen", "fp"}

``versions[<version>]``: ``exe`` (the path to launch), ``mode`` ("copy", or "path"
when the copy could not be made or could not run and the original file is used),
``source_path``, ``sha256``/``size``/``mtime_ns`` of the launched file,
``help_sha256`` (``detect.help_snapshot``), ``flags``, ``commands``, ``promoted_at``,
``how`` ("code_range": inside the adapter's ``tested_versions``; "auto_free_check":
followed after the free checks below; "paid_conformance": the owner accepted it after
the paid checks, ``accepted`` holds their evidence), ``baseline`` (the version an
auto_free_check one was compared with, null: required flags only), ``rejected`` (reason
or null, with ``rejected_fp``: the capability fingerprint then, and ``rejected_at``) and
``attempts`` (finished attempts counted during probation), ``rejected_in_range``,
``drift_cards`` (version signal -> cards it showed on) and ``stopped`` (the manager stopped
it: why, when). ``fp``: the capability fingerprint orch last ran with. ``refused`` keeps the
last free-check refusals; ``seen`` is the PATH file last judged, so an unchanged
file costs one ``stat`` and is never asked about twice. It also records whether a
version was pinned then: a refusal for lack of a pinned version to compare with is
judged again once one is pinned.

Free checks for a newer version on PATH (``follow_up``), the owner's manual check
of 2.1.337 made automatic. Only ``--version`` and help commands run (§19.4 item 2):

- the version parses and is newer than the current one;
- detection finds every flag the capability requires (``orch.adapters.detect``);
- the flags of ``--help`` and of the harness's sub-command helps (``EXTRA_HELP``)
  include every flag the current pinned version had. New flags and commands are
  allowed and listed.

The checks run on the bytes that get pinned: the PATH file is first copied into a
private staging dir and only that copy runs; a pass moves that very file into
``<version>/`` (its sha256 checked again). When the copy cannot run (mode "path"),
the original runs instead, hashed before and after its checks and again when it is
pinned; a change in between is transient (nothing switches, nothing is refused, the
next call judges again). A pinned original is hashed again on every ``ensure_pinned``,
since it can be rewritten in place with its size and mtime kept.

Pass: the checked copy becomes ``current``, the old one stays as
``previous`` for a rollback, older copies are deleted. Fail: nothing switches; the
result carries the problems and a Korean line so the manager can ask the person,
once per PATH file. A file that could not be checked now (timeout, launch failure)
gives action "none" with the problems and is judged again on the next call.
With no usable copy (``ensure_pinned``; owner decision 2026-12-08) orch pins, in order:
the PATH version when allowed, ``previous``, a tested build the vendor's updater left on
this Mac (``discover_builds``: claude's ``versions/`` dir, ``<exe>.<digits>.old``), then
a PATH version above the tested range on probation, compared with the newest recorded
flags or, with none, checked for the required flags only (P1a-DEFAULT).

An auto-promoted version is on probation for its first attempts (``note_attempt``). A
harness drift of the current version that points at the version (``VERSION_DRIFT_CODES``)
goes back to a usable ``previous`` or a discovered tested build and marks the version
rejected: at once in probation, else once the same signal showed on two different cards.
With nothing to go back to the version stays current, marked ``stopped``, and the caller
stops that harness. Any other drift rejects nothing (in probation it goes back without
rejecting). A rejection stops auto-following only: an orch update whose capability
fingerprint differs and whose tested_versions newly cover the version lifts it (not for a
version rejected inside the range), and so does the owner's acceptance (``candidate`` then
``accept``, after ``orch-p0 cli accept`` ran the paid checks on the candidate copy), which
holds for those bytes only. Paid conformance stays manual otherwise.

One writer at a time: a thread lock plus ``flock`` on ``<harness>/.lock``. Every
write is atomic (temp file, fsync, ``os.replace``). Readers need no lock.
"""

from __future__ import annotations

import contextlib
import copy
import dataclasses
import errno
import fcntl
import hashlib
import json
import os
import re
import shutil
import stat
import tempfile
import threading
import time
from collections.abc import Callable, Iterable, Iterator, Mapping, Sequence
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from types import MappingProxyType
from typing import Any

from orch import problem_codes as pc
from orch.adapters import agy as agy_mod
from orch.adapters import claude as claude_mod
from orch.adapters import detect
from orch.adapters.base import (
    Capability,
    Detection,
    commands_from_help,
    parse_version,
    version_allowed,
    version_in_range,
)
from orch.classify import DRIFT_CLI_REFUSED
from orch.paths import Paths
from orch.types import Problem

STATE_FILE = "state.json"
LOCK_FILE = ".lock"
STATE_VERSION = 1
DIR_MODE = 0o700
FILE_MODE = 0o600
#: state.json is small; anything larger is not ours.
MAX_STATE_BYTES = 1 << 20

HOW_CODE_RANGE = "code_range"
HOW_AUTO = "auto_free_check"
#: The owner ran that harness's paid conformance checks on this very copy and every one
#: passed (``orch-p0 cli accept``): allowed and followed without an orch release.
HOW_OWNER = "paid_conformance"
MODE_COPY = "copy"
MODE_PATH = "path"

#: Finished attempts an auto-promoted version stays on probation for (P1a-DEFAULT). A drift
#: rolls back to a usable previous copy at any time; probation only says how far a version
#: got and marks the rejection reason.
PROBATION_ATTEMPTS = 3
#: Drift signals that point at the CLI version itself (P1a-DEFAULT, review safety-1): the
#: init event contradicts the launch (an MCP server that did not connect is the network's
#: or the server's), or the CLI refused or misapplied the launch on its own. Any other drift
#: (no init event, an init timeout, a watched settings or login-home file that changed
#: during the run, a judge's lock breach) may come from the Mac or from the run: it rejects
#: nothing, and only a version in probation goes back to its previous copy for it.
VERSION_DRIFT_CODES: frozenset[str] = frozenset(
    (pc.INIT_CHECK - {pc.MCP_NOT_CONNECTED}) | {DRIFT_CLI_REFUSED}
)
#: Outside probation a version is rejected only when the same version signal showed on this
#: many different cards (P1a-DEFAULT): one card cannot walk orch through its fallbacks.
DRIFT_CARDS_TO_REJECT = 2
#: Card ids kept per signal in ``versions[v].drift_cards``.
DRIFT_CARDS_KEEP = 8
#: Builds of a CLI the vendor's updater left on this Mac, checked at most per call
#: (P1a-DEFAULT): each check copies the file and runs --version/--help.
MAX_DISCOVERED = 3
#: Free-check refusals kept in state.json for status lines (P1a-DEFAULT).
KEEP_REFUSED = 5
#: Staging dirs (``.stage-*``) of the copy being checked.
STAGE_PREFIX = ".stage-"
#: A staging dir older than this was left by a killed process and is deleted (P1a-DEFAULT).
STALE_STAGE_S = 24 * 3600

# Problems reuse detection's codes (orch.problem_codes.DETECT); the detail says which case:
# - pc.MISSING_FLAGS "removed since <current>: ...": a flag the current pinned version had is gone;
# - pc.VERSION_OUT_OF_RANGE "<version> rejected: <reason>": rolled back earlier after drift;
#   without a "rejected" detail and with nothing pinned: no baseline to compare flags with;
# - pc.EXE_LAUNCH_FAILED "cannot pin: ...": the file vanished, could not be read, or its
#   bytes changed after they were checked (transient for the manager's schedule too).

#: Problems that may pass on a later try: the PATH file is judged again.
_TRANSIENT = frozenset({pc.DETECT_TIMEOUT, pc.EXE_LAUNCH_FAILED, pc.EXE_MISSING, pc.EXE_NOT_EXECUTABLE})
#: A copy that failed for one of these may work later (disk full, too many open files): the
#: check is transient instead of falling back to the person's own file (mode "path").
_COPY_RETRY_ERRNOS = frozenset(
    {errno.ENOSPC, errno.EDQUOT, errno.EIO, errno.ENFILE, errno.EMFILE, errno.ENOMEM, errno.EAGAIN}
)

CAPABILITIES: Mapping[str, Capability] = MappingProxyType(
    {claude_mod.HARNESS: claude_mod.CAPABILITY, agy_mod.HARNESS: agy_mod.CAPABILITY}
)
#: Sub-command help read with ``--help`` (free, §4.7). One source for the manager,
#: ``orch-p0`` and this module.
EXTRA_HELP: Mapping[str, tuple[tuple[str, ...], ...]] = MappingProxyType(
    {agy_mod.HARNESS: (("usage", "--help"), ("models", "--help"), ("acp", "--help"))}
)

_VERSION_DIR_RE = re.compile(r"^\d+\.\d+\.\d+$")
_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")
#: agy's self-updater keeps the file it replaced as ``<exe>.<digits>.old`` (2026-12-07).
_OLD_SUFFIX_RE = re.compile(r"^\.(?:\d+\.)?old$")

Runner = Callable[..., Any]


# ============================================================== results


def _problems_plain(problems: Iterable[Problem]) -> list[dict[str, str]]:
    return [{"code": p.code, "detail": p.detail} for p in problems]


@dataclass(frozen=True, kw_only=True)
class Pinned:
    """``ensure_pinned``: the binary to launch now."""

    harness: str
    action: str  # "kept" | "pinned" | "refused"
    exe: str | None = None
    version: str | None = None
    how: str | None = None
    mode: str | None = None
    problems: tuple[Problem, ...] = ()
    message_ko: str = ""

    @property
    def ok(self) -> bool:
        return self.exe is not None and not self.problems


@dataclass(frozen=True, kw_only=True)
class FollowUp:
    """``follow_up``: what happened to a changed CLI on PATH."""

    harness: str
    action: str  # "none" | "promoted" | "refused"
    from_version: str | None = None
    to_version: str | None = None
    added_flags: tuple[str, ...] = ()
    removed_flags: tuple[str, ...] = ()
    added_commands: tuple[str, ...] = ()
    removed_commands: tuple[str, ...] = ()
    problems: tuple[Problem, ...] = ()
    how: str | None = None
    mode: str | None = None
    exe: str | None = None
    message_ko: str = ""
    #: The current copy could not be used and another one was pinned first (a tested
    #: build found on this Mac, the previous copy, or the PATH file itself); the PATH file
    #: was not judged against it yet, so the caller follows up again at once.
    judge_again: bool = False
    #: The store's current version after the call and when it was pinned (``promoted_at``):
    #: the manager compares them with a harness it stopped (``Rollback.pinned_at``).
    current: str | None = None
    current_at: str | None = None

    def as_dict(self) -> dict[str, Any]:
        """JSON-able payload for an event."""
        return {
            "harness": self.harness,
            "action": self.action,
            "from_version": self.from_version,
            "to_version": self.to_version,
            "added_flags": list(self.added_flags),
            "removed_flags": list(self.removed_flags),
            "added_commands": list(self.added_commands),
            "removed_commands": list(self.removed_commands),
            "problems": _problems_plain(self.problems),
            "how": self.how,
            "mode": self.mode,
            "message_ko": self.message_ko,
            "current": self.current,
        }


@dataclass(frozen=True, kw_only=True)
class Rollback:
    """``rollback`` / ``note_attempt``: a version marked rejected, maybe a switch back.

    From ``note_attempt``, ``rolled_back`` False with ``to_version`` None means the version
    drifted with nothing to go back to: it stays current and the harness stays off until a
    newer version is followed or the person acts (nothing was rejected).
    """

    harness: str
    rolled_back: bool  # current changed
    from_version: str | None  # the rejected (or drifting) version
    to_version: str | None  # the working version afterwards (None: none, the harness stays off)
    exe: str | None
    reason: str
    message_ko: str = ""
    #: The drifting version is no longer the one launched (an earlier drift already rolled
    #: it back, or the run started before another version was pinned): nothing changed now,
    #: the offerings this run's drift turned off may come back on, quietly.
    again: bool = False
    #: When ``from_version`` was pinned (its ``promoted_at``), for a harness left with
    #: nothing to run: pinning that version again (``accept``) is a change too.
    pinned_at: str | None = None
    #: The drifting version was the previous copy: it is no longer kept to go back to.
    previous_dropped: bool = False
    #: ``note_attempt(upgrade=True)``: the vendor refused the pinned ``from_version``
    #: (§4.7); nothing switched, the version is marked stopped.
    upgrade: bool = False

    def as_dict(self) -> dict[str, Any]:
        return {
            "harness": self.harness,
            "rolled_back": self.rolled_back,
            "from_version": self.from_version,
            "to_version": self.to_version,
            "reason": self.reason,
            "message_ko": self.message_ko,
        }


@dataclass(frozen=True, kw_only=True)
class Candidate:
    """``CliVersions.candidate``: a private copy of a CLI build to run the paid checks on
    before ``accept`` pins that very file (its sha256 is checked again)."""

    harness: str
    exe: str  # the file to run: the staged copy, or the original in mode "path"
    version: str | None
    sha256: str | None
    mode: str
    source: str
    #: Free-check problems other than a version outside tested_versions (expected here).
    problems: tuple[Problem, ...] = ()
    checked: Any = None  # the store's internal record of the checked bytes

    @property
    def ok(self) -> bool:
        return self.version is not None and not self.problems


# ============================================================== file helpers


def _iso(t: float) -> str:
    return datetime.fromtimestamp(t, UTC).strftime("%Y-%m-%dT%H:%M:%SZ")


def _vkey(v: str | None) -> tuple[int, int, int]:
    return parse_version(v) or (-1, -1, -1)


def _fsync_dir(d: Path) -> None:
    with contextlib.suppress(OSError):
        fd = os.open(d, os.O_RDONLY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)


def _private_dir(d: Path) -> None:
    """Create ``d`` and missing parents with mode 0700; refuse a link or another owner's dir."""
    missing: list[Path] = []
    p = d
    while not os.path.lexists(p):
        missing.append(p)
        p = p.parent
    for m in reversed(missing):
        with contextlib.suppress(FileExistsError):
            m.mkdir(mode=DIR_MODE)
    st = os.lstat(d)
    if not stat.S_ISDIR(st.st_mode) or st.st_uid != os.getuid():
        raise PermissionError(f"not a private directory of this user: {d}")
    if stat.S_IMODE(st.st_mode) != DIR_MODE:
        os.chmod(d, DIR_MODE)


def _hash_file(path: str | Path) -> tuple[str, int]:
    h = hashlib.sha256()
    size = 0
    with open(path, "rb") as f:
        while chunk := f.read(1 << 20):
            h.update(chunk)
            size += len(chunk)
    return "sha256:" + h.hexdigest(), size


def _copy_exe(src: str, dest: Path) -> str:
    """Copy ``src`` to ``dest`` (temp file in the same dir, fsync, ``os.replace``).

    Keeps the permission bits (no set-id bits). Returns the copy's sha256.
    """
    mode = stat.S_IMODE(os.stat(src).st_mode) & 0o777
    fd, tmp = tempfile.mkstemp(prefix=f".{dest.name}.", suffix=".tmp", dir=dest.parent)
    try:
        h = hashlib.sha256()
        with open(src, "rb") as fin, os.fdopen(fd, "wb") as fout:
            while chunk := fin.read(1 << 20):
                h.update(chunk)
                fout.write(chunk)
            fout.flush()
            os.fsync(fout.fileno())
        os.chmod(tmp, mode)
        os.replace(tmp, dest)
    except BaseException:
        with contextlib.suppress(OSError):
            os.unlink(tmp)
        raise
    _fsync_dir(dest.parent)
    return "sha256:" + h.hexdigest()


def _empty(harness: str) -> dict[str, Any]:
    return {
        "v": STATE_VERSION,
        "harness": harness,
        "current": None,
        "previous": None,
        "versions": {},
        "refused": {},
        "seen": None,
        # Capability fingerprint of the orch that last wrote this file (rejections record it).
        "fp": None,
    }


def _clean_state(harness: str, obj: Any) -> dict[str, Any]:
    """A loaded state.json with odd parts dropped; a foreign or broken file is empty."""
    st = _empty(harness)
    if not isinstance(obj, dict) or obj.get("v") != STATE_VERSION:
        return st
    versions = obj.get("versions")
    if isinstance(versions, dict):
        st["versions"] = {
            v: dict(e) for v, e in versions.items() if _VERSION_DIR_RE.match(str(v)) and isinstance(e, dict)
        }
    refused = obj.get("refused")
    if isinstance(refused, dict):
        st["refused"] = {v: e for v, e in refused.items() if isinstance(e, dict)}
    for key in ("current", "previous"):
        v = obj.get(key)
        st[key] = v if isinstance(v, str) and v in st["versions"] else None
    if st["previous"] == st["current"]:
        st["previous"] = None
    if isinstance(obj.get("seen"), dict):
        st["seen"] = obj["seen"]
    if isinstance(obj.get("fp"), str):
        st["fp"] = obj["fp"]
    return st


def _capability_fingerprint(capability: Capability, extra_help: Sequence[Sequence[str]]) -> str:
    """Changes when orch's own expectations change (a code update), so a PATH file is judged again."""
    data = json.dumps(
        [
            capability.tested_versions,
            sorted(capability.required_flags),
            [list(a) for a in extra_help],
            sorted(capability.autoupdate_env.items()),
        ]
    )
    return hashlib.sha256(data.encode("utf-8")).hexdigest()[:16]


def _above_range(version: str | None, spec: str) -> bool:
    """``version`` is newer than ``spec`` allows: it meets the lower bounds, not the range."""
    parsed = parse_version(version)
    if parsed is None:
        return False
    lower = ",".join(c for c in spec.split(",") if c.strip().startswith((">", "==")))
    try:
        return version_in_range(parsed, lower) and not version_in_range(parsed, spec)
    except ValueError:
        return False


def discover_builds(found: str) -> list[tuple[str | None, str]]:
    """Other builds of a CLI the vendor's updater left on this Mac: ``(version from the file
    name or None, path)``, newest first. Read only: lists two directories, runs nothing.

    ``found``: the CLI as PATH names it (before its symlinks are resolved).

    - claude's native installer links ``~/.local/bin/claude`` to ``.../claude/versions/<X.Y.Z>``
      and keeps a few older ``X.Y.Z`` files next to it (P0-CONFIRM: how many, for how long).
    - agy's self-updater replaces its file in place and keeps the old one as
      ``<exe>.<digits>.old`` next to it (2026-12-07; P0-CONFIRM: when agy deletes it).
    Homebrew and npm keep no older build to fall back on (P0-CONFIRM).
    """
    real = os.path.realpath(found)
    named: list[str] = []
    old: dict[str, float] = {}
    if _VERSION_DIR_RE.match(os.path.basename(real)):
        d = os.path.dirname(real)
        with contextlib.suppress(OSError):
            for name in os.listdir(d):
                if _VERSION_DIR_RE.match(name) and name != os.path.basename(real):
                    named.append(os.path.join(d, name))
    for d, base in {
        (os.path.dirname(found), os.path.basename(found)),
        (os.path.dirname(real), os.path.basename(real)),
    }:
        with contextlib.suppress(OSError):
            for name in os.listdir(d):
                if name.startswith(base) and _OLD_SUFFIX_RE.match(name[len(base) :]):
                    path = os.path.join(d, name)
                    with contextlib.suppress(OSError):
                        old[path] = os.stat(path).st_mtime
    out: list[tuple[str | None, str]] = []
    for path in sorted(named, key=lambda x: _vkey(os.path.basename(x)), reverse=True):
        out.append((os.path.basename(path), path))
    for path in sorted(old, key=lambda x: old[x], reverse=True):
        out.append((None, path))
    return [
        (v, path)
        for v, path in out
        if os.path.isfile(path) and os.access(path, os.X_OK) and os.path.realpath(path) != real
    ]


def _cannot_pin(e: OSError) -> Problem:
    return Problem(code=pc.EXE_LAUNCH_FAILED, detail=f"cannot pin: {type(e).__name__}: {e.strerror or e}")


class BytesChanged(OSError):
    """The file to pin is not the bytes that were checked (reported as ``_cannot_pin``)."""


def _older_than(p: Path, seconds: float) -> bool:
    """Real file age (not the injectable clock); False when it cannot be read."""
    try:
        return time.time() - p.lstat().st_mtime > seconds
    except OSError:
        return False


def _sha_or_none(path: str | Path) -> str | None:
    try:
        return _hash_file(path)[0]
    except OSError:
        return None


@dataclass(frozen=True, kw_only=True)
class _Checked:
    """A probe bound to the bytes it ran (``CliVersions._checked``)."""

    probe: detect.Probe
    mode: str  # MODE_COPY: the staged copy ran; MODE_PATH: the original ran
    source: str  # the resolved PATH file
    sha256: str | None  # of the bytes that ran; None: the original could not be read
    staged: Path | None = None  # MODE_COPY: the file _install moves into <version>/
    problems: tuple[Problem, ...] = ()  # the original changed while it ran: judge again later


@dataclass(frozen=True)
class _PathTry:
    """``CliVersions._pin_from_path``: one file checked, maybe installed (not yet current)."""

    version: str | None
    problems: tuple[Problem, ...]
    installed: dict[str, Any] | None = None
    #: The only problem: a version newer than the tested range (it may be followed).
    above_range: bool = False
    #: A rejection of this version was lifted (an orch update covers it now).
    lifted: bool = False


def _copy_judged_as_is(probe: detect.Probe) -> bool:
    """The staged copy's own probe decides: it ran cleanly, or it was only slow.

    Clean: every command exited 0 and the version parsed. Slow (a timeout): judged
    as it is, so the result is transient and checked again later; mode "path" is for
    a copy that cannot run where it is, not for a CLI busy finishing its update.
    """
    clean = probe.detection.version is not None and all(r.returncode == 0 for r in probe.runs)
    return clean or any(r.timed_out for r in probe.runs)


def _help_prefix(args: Sequence[str]) -> str:
    """Sub-command words of a help argv: ("usage", "--help") -> "usage", ("--help",) -> ""."""
    return " ".join(a for a in args if not a.startswith("-"))


def _scope(name: str) -> str:
    """The help a recorded flag or command came from: "" (top level) or its sub-command words."""
    return name.rpartition(" ")[0]


def _commands(probe: detect.Probe) -> frozenset[str]:
    """Sub-commands from the top-level help, and prefixed ones from sub-command helps."""
    out: set[str] = set()
    for run in probe.runs[1:]:
        if run.returncode != 0:
            continue
        prefix = _help_prefix(run.args)
        found = commands_from_help(run.text)
        out |= {f"{prefix} {c}" for c in found} if prefix else set(found)
    return frozenset(out)


# ============================================================== store


class CliVersions:
    """Pinned CLI copies of all harnesses under one store root (``Paths.cli_store``).

    ``run``: ``subprocess.run``-like runner for ``--version``/``--help`` (tests inject
    one). ``env_path``: PATH used to find the person's CLI and given to it (default:
    the manager's PATH). ``now``: wall clock for ``promoted_at``.
    """

    def __init__(
        self,
        root: Path,
        *,
        run: Runner = detect.run_in_new_group,
        timeout_s: float = 15,
        env_path: str | None = None,
        now: Callable[[], float] = time.time,
    ) -> None:
        self.root = Path(os.path.abspath(root))
        self._run = run
        self.timeout_s = timeout_s
        self.env_path = env_path
        self._now = now
        #: One thread lock per harness: a slow probe of one CLI does not hold up the other.
        self._locks: dict[str, threading.Lock] = {}
        self._locks_guard = threading.Lock()
        #: exe -> (dev, ino, size, mtime_ns) whose sha256 matched the record.
        self._verified: dict[str, tuple[int, int, int, int]] = {}

    @classmethod
    def for_paths(cls, paths: Paths, **kw: Any) -> CliVersions:
        return cls(paths.cli_store, **kw)

    # ---------------------------------------------------------- reading

    def harness_dir(self, harness: str) -> Path:
        if not _NAME_RE.match(harness):
            raise ValueError(f"bad harness name: {harness!r}")
        return self.root / harness

    def _load(self, harness: str) -> dict[str, Any]:
        path = self.harness_dir(harness) / STATE_FILE
        try:
            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC)
        except OSError:
            return _empty(harness)
        try:
            if not stat.S_ISREG(os.fstat(fd).st_mode):
                return _empty(harness)
            data = os.read(fd, MAX_STATE_BYTES + 1)
        finally:
            os.close(fd)
        if len(data) > MAX_STATE_BYTES:
            return _empty(harness)
        try:
            obj = json.loads(data.decode("utf-8"))
        except (UnicodeDecodeError, ValueError):
            return _empty(harness)
        return _clean_state(harness, obj)

    def state(self, harness: str) -> dict[str, Any]:
        """A copy of the harness's state.json (empty when there is none)."""
        return copy.deepcopy(self._load(harness))

    def current(self, harness: str) -> str | None:
        return self._load(harness)["current"]

    def allowed_versions(self, harness: str) -> frozenset[str]:
        """Versions outside tested_versions that orch followed after the free checks, or the
        owner accepted after the paid checks, and not rejected: detection and adapters
        accept these too."""
        return self._allowed(self._load(harness))

    @staticmethod
    def _allowed(st: Mapping[str, Any]) -> frozenset[str]:
        return frozenset(
            v
            for v, e in st["versions"].items()
            if e.get("how") in (HOW_AUTO, HOW_OWNER) and not e.get("rejected") and e.get("promoted_at")
        )

    def summary(self, harness: str) -> dict[str, Any]:
        """Short status for ``orch status``-like output (no paths)."""
        st = self._load(harness)
        cur = st["versions"].get(st["current"] or "", {})
        return {
            "harness": harness,
            "current": st["current"],
            "previous": st["previous"],
            "how": cur.get("how"),
            "mode": cur.get("mode"),
            "attempts": cur.get("attempts", 0),
            "probation": bool(st["current"]) and self._in_probation(st, st["current"]),
            "baseline": cur.get("baseline"),
            "allowed": sorted(self._allowed(st), key=_vkey),
            "rejected": sorted((v for v, e in st["versions"].items() if e.get("rejected")), key=_vkey),
            "rejected_why": {v: str(e["rejected"]) for v, e in st["versions"].items() if e.get("rejected")},
            "refused": sorted(st["refused"], key=_vkey),
            "accepted": cur.get("accepted") if cur.get("how") == HOW_OWNER else None,
            # The manager stopped this version: a drift with nothing to go back to, or the
            # vendor refused it (``note_attempt``); cleared by a run that works.
            "stopped": cur.get("stopped") if isinstance(cur.get("stopped"), dict) else None,
        }

    # ---------------------------------------------------------- writing

    @contextlib.contextmanager
    def _locked(self, harness: str) -> Iterator[None]:
        """Thread lock, then ``flock`` on the harness's lock file. Not re-entered."""
        with self._locks_guard:
            lock = self._locks.setdefault(harness, threading.Lock())
        with lock:
            _private_dir(self.root)
            hdir = self.harness_dir(harness)
            _private_dir(hdir)
            fd = os.open(hdir / LOCK_FILE, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_CLOEXEC, FILE_MODE)
            try:
                fcntl.flock(fd, fcntl.LOCK_EX)
                yield
            finally:
                os.close(fd)

    def _save(self, harness: str, st: Mapping[str, Any]) -> None:
        hdir = self.harness_dir(harness)
        final = hdir / STATE_FILE
        data = json.dumps(st, indent=2, sort_keys=True, ensure_ascii=False) + "\n"
        fd, tmp = tempfile.mkstemp(prefix=f".{STATE_FILE}.", suffix=".tmp", dir=hdir)
        try:
            os.fchmod(fd, FILE_MODE)
            with os.fdopen(fd, "wb") as f:
                f.write(data.encode("utf-8"))
                f.flush()
                os.fsync(f.fileno())
            os.replace(tmp, final)
        except BaseException:
            with contextlib.suppress(OSError):
                os.unlink(tmp)
            raise
        _fsync_dir(hdir)

    # ---------------------------------------------------------- checks

    def _code_allows(self, capability: Capability, st: Mapping[str, Any], version: str) -> bool:
        try:
            return version_allowed(version, capability.tested_versions, self._allowed(st))
        except ValueError:
            return False

    def _file_ok(self, entry: Mapping[str, Any]) -> bool:
        """The recorded file is still there, unchanged (size, mtime, sha256).

        orch's own copy is hashed once per process and file identity. The person's
        file (mode "path") is hashed on every call: it can be rewritten in place with
        its size and mtime kept, and a changed file must be checked again.
        """
        exe = entry.get("exe")
        if not isinstance(exe, str):
            return False
        try:
            st = os.stat(exe)
        except OSError:
            return False
        if not stat.S_ISREG(st.st_mode) or not os.access(exe, os.X_OK):
            return False
        if st.st_size != entry.get("size") or st.st_mtime_ns != entry.get("mtime_ns"):
            return False
        ident = (st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns)
        if entry.get("mode") == MODE_PATH or self._verified.get(exe) != ident:
            try:
                sha, _ = _hash_file(exe)
            except OSError:
                return False
            if sha != entry.get("sha256"):
                return False
            self._verified[exe] = ident
        return True

    def _usable(self, capability: Capability, st: Mapping[str, Any], version: str | None) -> bool:
        if version is None:
            return False
        entry = st["versions"].get(version)
        if not entry or entry.get("rejected"):
            return False
        return self._code_allows(capability, st, version) and self._file_ok(entry)

    def _keepable(self, capability: Capability, st: Mapping[str, Any], version: str | None) -> bool:
        """``_usable`` and not stopped by the manager: a copy worth keeping to go back to."""
        return self._usable(capability, st, version) and not st["versions"][version].get("stopped")

    @staticmethod
    def _in_tested(capability: Capability, version: str | None) -> bool:
        parsed = parse_version(version)
        try:
            return parsed is not None and version_in_range(parsed, capability.tested_versions)
        except ValueError:
            return False

    def _pinned(self, harness: str, st: Mapping[str, Any], action: str, message: str = "") -> Pinned:
        v = st["current"]
        e = st["versions"][v]
        return Pinned(
            harness=harness,
            action=action,
            exe=e["exe"],
            version=v,
            how=e.get("how"),
            mode=e.get("mode"),
            message_ko=message,
        )

    # ---------------------------------------------------------- install

    @contextlib.contextmanager
    def _checked(
        self,
        capability: Capability,
        src: str,
        *,
        extra: Sequence[Sequence[str]],
        exe_name: str,
        allowed: Iterable[str] = (),
    ) -> Iterator[_Checked]:
        """Probe the very bytes ``_install`` would pin; the staging dir goes away on exit.

        ``src`` (the resolved PATH file) is copied into a private staging dir and only
        that copy runs ``--version`` and help; ``_install`` moves that same file. When
        the copy cannot be made or does not run cleanly (a launcher next to its
        payload, say), ``src`` itself runs (mode "path"), hashed before and after: a
        change in between is a transient problem in ``_Checked.problems``.
        """
        hdir = self.harness_dir(capability.harness)
        _private_dir(self.root)
        _private_dir(hdir)
        stage = Path(tempfile.mkdtemp(prefix=STAGE_PREFIX, dir=hdir))
        try:
            yield self._check_bytes(capability, src, stage / exe_name, extra=extra, allowed=tuple(allowed))
        finally:
            shutil.rmtree(stage, ignore_errors=True)

    def _check_bytes(
        self,
        capability: Capability,
        src: str,
        staged: Path,
        *,
        extra: Sequence[Sequence[str]],
        allowed: Sequence[str],
    ) -> _Checked:
        def run_probe(path: str) -> detect.Probe:
            return detect.probe(
                capability,
                path,
                run=self._run,
                timeout_s=self.timeout_s,
                extra_help=extra,
                env_path=self.env_path,
                allowed_versions=allowed,
            )

        try:
            sha = _copy_exe(src, staged)
        except OSError as e:
            if e.errno in _COPY_RETRY_ERRNOS:
                # The copy may work later (a full disk): judged again then, never pinned as the
                # person's own file, which the vendor's next update would replace (mode "path").
                problem = _cannot_pin(e)
                det = Detection(
                    harness=capability.harness,
                    exe=src,
                    version=None,
                    flags=frozenset(),
                    missing_flags=(),
                    in_tested_range=False,
                )
                return _Checked(
                    probe=detect.Probe(detection=det),
                    mode=MODE_COPY,
                    source=src,
                    sha256=None,
                    problems=(problem,),
                )
        else:
            probe = run_probe(str(staged))
            if _copy_judged_as_is(probe):
                return _Checked(probe=probe, mode=MODE_COPY, source=src, sha256=sha, staged=staged)
            with contextlib.suppress(OSError):
                os.unlink(staged)
        before = _sha_or_none(src)
        probe = run_probe(src)
        problems: tuple[Problem, ...] = ()
        if before is not None and _sha_or_none(src) != before:
            # An installer replaced the file while it ran: what ran is not what would be pinned.
            problems = (_cannot_pin(BytesChanged(f"{src} changed while it was checked")),)
        return _Checked(probe=probe, mode=MODE_PATH, source=src, sha256=before, problems=problems)

    def _install(self, capability: Capability, chk: _Checked, *, how: str) -> dict[str, Any]:
        """Pin the checked bytes: move the staged copy into ``<version>/`` (mode "copy") or
        keep the original file (mode "path").

        Raises OSError (``BytesChanged`` among them) when the file is not the bytes that
        were checked or cannot be read; the caller reports ``pc.EXE_LAUNCH_FAILED`` and
        nothing switches.
        """
        det = chk.probe.detection
        version = det.version
        assert version is not None and _VERSION_DIR_RE.match(version)
        if chk.mode == MODE_COPY:
            assert chk.staged is not None
            # The copy ran during the checks; a CLI that rewrote itself is checked again.
            if _hash_file(chk.staged)[0] != chk.sha256:
                raise BytesChanged(f"{chk.source}: the checked copy changed")
            vdir = self.harness_dir(capability.harness) / version
            _private_dir(vdir)
            dest = vdir / chk.staged.name
            os.replace(chk.staged, dest)
            _fsync_dir(vdir)
            exe = str(dest)
        else:
            if _hash_file(chk.source)[0] != chk.sha256:
                raise BytesChanged(f"{chk.source} changed after it was checked")
            self._remove_copy(capability.harness, version)
            exe = chk.source
        fst = os.stat(exe)
        return {
            "exe": exe,
            "mode": chk.mode,
            "source_path": chk.source,
            "sha256": chk.sha256,
            "size": fst.st_size,
            "mtime_ns": fst.st_mtime_ns,
            "help_sha256": detect.help_snapshot(chk.probe),
            "flags": sorted(det.flags),
            "commands": sorted(_commands(chk.probe)),
            "promoted_at": _iso(self._now()),
            "how": how,
            "rejected": None,
            "attempts": 0,
        }

    def _remove_copy(self, harness: str, version: str) -> None:
        """Delete our own ``<version>/`` dir; never the person's file (mode "path")."""
        if _VERSION_DIR_RE.match(version):
            shutil.rmtree(self.harness_dir(harness) / version, ignore_errors=True)

    def _prune(self, harness: str, st: dict[str, Any]) -> None:
        """Keep copies of current and previous only; keep rejected entries (without files)."""
        keep = {st["current"], st["previous"]} - {None}
        for v in list(st["versions"]):
            if v in keep:
                continue
            self._remove_copy(harness, v)
            entry = st["versions"][v]
            if entry.get("rejected"):
                entry["exe"] = None
            else:
                del st["versions"][v]
        hdir = self.harness_dir(harness)
        with contextlib.suppress(OSError):
            for d in hdir.iterdir():
                if d.is_symlink():
                    continue
                if _VERSION_DIR_RE.match(d.name) and d.name not in keep:
                    shutil.rmtree(d, ignore_errors=True)
                elif d.name.startswith(STAGE_PREFIX) and _older_than(d, STALE_STAGE_S):
                    # Left by a process killed while checking; a live check is far younger.
                    shutil.rmtree(d, ignore_errors=True)

    @staticmethod
    def _exe_name(exe: str | None, harness: str) -> str:
        name = os.path.basename(exe or harness)
        return name if _NAME_RE.match(name) else harness

    # ---------------------------------------------------------- ensure_pinned

    def ensure_pinned(
        self,
        capability: Capability,
        *,
        exe: str | None = None,
        extra_help: Iterable[Sequence[str]] | None = None,
        exe_name: str | None = None,
        fallbacks: bool = True,
    ) -> Pinned:
        """The pinned binary to launch now (§4.7).

        Keeps the current copy while it is unchanged and its version is still allowed
        (``tested_versions``, auto-promoted or accepted). Otherwise, in this order:

        1. the CLI found on PATH (``exe``, default the harness name) when detection accepts it;
        2. the ``previous`` copy;
        3. a tested build the vendor's updater left on this Mac (``discover_builds``),
           pinned as code_range so the PATH version is then followed against it
           (``follow_up``);
        4. the PATH version itself on probation (how=auto_free_check): compared by the free
           checks with the flags orch recorded for an older version when it has one (its file
           gone or changed), else, with nothing recorded (a first install that the vendor
           already updated past the tested range), checked for the adapter's required flags
           only (P1a-DEFAULT, owner decision 2026-12-08).

        ``exe_name``: file name of the copy (default: the base name of ``exe``), e.g. the
        harness name for a tested version's binary that an updater left under another name.
        ``fallbacks`` False stops after step 2 (a baseline file the person named).
        """
        harness = capability.harness
        st = self._load(harness)
        if self._usable(capability, st, st["current"]):
            return self._pinned(harness, st, "kept")
        with self._locked(harness):
            st = self._load(harness)
            if self._usable(capability, st, st["current"]):
                return self._pinned(harness, st, "kept")
            extra = EXTRA_HELP.get(harness, ()) if extra_help is None else tuple(map(tuple, extra_help))
            st["fp"] = fp = _capability_fingerprint(capability, extra)
            first = self._pin_from_path(capability, st, exe=exe, extra=extra, exe_name=exe_name, fp=fp)
            if first.installed is not None:
                assert first.version is not None
                mode = first.installed["mode"]
                msg = f"{harness} {first.version} 고정"
                if first.installed.get("how") == HOW_AUTO:
                    msg += " (자동으로 따라간 버전)"
                if first.installed.get("baseline") == first.version:
                    msg += (
                        f". 받아들인 것과 다른 파일이라 기록한 플래그와 비교했고 처음 시도 "
                        f"{PROBATION_ATTEMPTS}개를 지켜봄"
                    )
                if first.lifted:
                    msg += ". 전에 거부한 버전이지만 orch 업데이트가 시험한 범위에 넣어 거부를 풀었음"
                if mode == MODE_PATH:
                    msg += ". 복사본이 실행되지 않아 원래 파일을 씀"
                return self._commit_pin(capability, st, first.version, first.installed, msg)
            if self._keepable(capability, st, st["previous"]):
                old = st["current"]
                st["current"], st["previous"] = st["previous"], None
                self._prune(harness, st)
                self._save(harness, st)
                msg = f"{harness} {old or '?'}: 고정한 파일을 쓸 수 없어 {st['current']}로 돌아감"
                return self._pinned(harness, st, "kept", msg)
            if not fallbacks:
                found = None
            else:
                found = self._pin_discovered(capability, st, exe=exe, extra=extra, fp=fp, skip=frozenset())
            if found is not None:
                version, entry, path = found
                msg = f"{harness} {version} 고정: 이 맥에 남아 있던 시험한 버전({path})"
                if first.version and first.version != version:
                    msg += f". PATH의 {first.version}는 이 버전과 비교해 따라감"
                if entry["mode"] == MODE_PATH:
                    msg += ". 복사본이 실행되지 않아 원래 파일을 씀"
                return self._commit_pin(capability, st, version, entry, msg)
            if first.above_range and fallbacks:
                untested = self._pin_from_path(
                    capability, st, exe=exe, extra=extra, exe_name=exe_name, fp=fp, untested=True
                )
                if untested.installed is not None:
                    assert untested.version is not None
                    base = untested.installed.get("baseline")
                    tested = capability.tested_versions
                    if base:
                        msg = (
                            f"{harness} {untested.version}: 고정한 {base}를 쓸 수 없어 무료 점검으로 "
                            f"{base}와 비교해 고정함"
                        )
                    else:
                        msg = (
                            f"{harness} {untested.version}: 시험한 범위({tested}) 밖이고 비교할 버전이 없어 "
                            "필요한 플래그만 보고 고정함"
                        )
                    msg += f". 처음 시도 {PROBATION_ATTEMPTS}개를 지켜봄"
                    if untested.installed["mode"] == MODE_PATH:
                        msg += ". 복사본이 실행되지 않아 원래 파일을 씀"
                    return self._commit_pin(capability, st, untested.version, untested.installed, msg)
                if untested.problems:
                    first = untested
            codes = ", ".join(p.code for p in first.problems)
            return Pinned(
                harness=harness,
                action="refused",
                version=first.version,
                problems=tuple(first.problems),
                message_ko=f"{harness}: 쓸 수 있는 고정 버전이 없음 ({codes})",
            )

    def _commit_pin(
        self, capability: Capability, st: dict[str, Any], version: str, entry: dict[str, Any], msg: str
    ) -> Pinned:
        """Under the store lock: ``entry`` becomes current; a usable old current stays as previous."""
        harness = capability.harness
        old = st["current"]
        st["versions"][version] = entry
        if old != version and self._keepable(capability, st, old):
            st["previous"] = old
        elif st["previous"] == version:
            st["previous"] = None
        st["current"] = version
        st["refused"].pop(version, None)
        self._prune(harness, st)
        self._save(harness, st)
        return self._pinned(harness, st, "pinned", msg)

    def _pin_from_path(
        self,
        capability: Capability,
        st: Mapping[str, Any],
        *,
        exe: str | None,
        extra: Sequence[Sequence[str]],
        fp: str,
        exe_name: str | None = None,
        untested: bool = False,
        tested_only: bool = False,
        skip: frozenset[str] = frozenset(),
    ) -> _PathTry:
        """Check one CLI file (default: the PATH one) and install it when it may be pinned.

        Pinned without ``untested``: a version detection accepts (tested_versions or
        allowed). With ``untested``: also a version above the tested range whose only
        problem is that, compared with the newest older version orch recorded flags for
        (no flag of it may be gone), or with nothing recorded, on its required flags only.
        A version in ``skip`` is never pinned (the one being replaced); with ``tested_only``
        only a version inside tested_versions is.
        """
        harness = capability.harness
        resolved, problem = detect.resolve_exe(exe or harness, env_path=self.env_path)
        if resolved is None:
            return _PathTry(None, (problem or Problem(code=pc.EXE_MISSING, detail=exe or harness),))
        name, allowed = self._exe_name(exe_name or exe, harness), self._allowed(st)
        with self._checked(capability, resolved, extra=extra, exe_name=name, allowed=allowed) as chk:
            det = chk.probe.detection
            problems = [*chk.problems, *det.problems]
            if det.version is not None and det.version in skip:
                why = Problem(
                    code=pc.VERSION_OUT_OF_RANGE, detail=f"{det.version} is the version being replaced"
                )
                return _PathTry(det.version, (why,))
            if tested_only and not det.in_tested_range:
                why = Problem(code=pc.VERSION_OUT_OF_RANGE, detail=f"{det.version}: not a tested version")
                return _PathTry(det.version, (*problems, why))
            entry = st["versions"].get(det.version or "")
            # A rejection only stops auto-following: an orch update whose tested_versions
            # covers the version (paid conformance passed) lifts it (_rejection_holds).
            held = bool(entry) and self._rejection_holds(entry, det.in_tested_range, fp)
            if held and not problems:
                problems.append(
                    Problem(
                        code=pc.VERSION_OUT_OF_RANGE, detail=f"{det.version} rejected: {entry['rejected']}"
                    )
                )
            above = (
                not held
                and [p.code for p in problems] == [pc.VERSION_OUT_OF_RANGE]
                and _above_range(det.version, capability.tested_versions)
            )
            base: str | None = None
            if problems and not (untested and above):
                return _PathTry(det.version, tuple(problems), above_range=above)
            set_base = bool(problems)
            kept: dict[str, Any] = {}
            if problems:
                assert det.version is not None
                base = self._recorded_baseline(st, det.version)
            elif entry and not det.in_tested_range and entry.get("how") in (HOW_AUTO, HOW_OWNER):
                # Allowed only by orch's record of this version, which holds for the bytes it
                # was made on (review safety-6): the same bytes keep it (an acceptance with its
                # evidence, the probation count); other bytes saying the same version are
                # compared with the flags recorded for it and go on probation.
                if entry.get("sha256") == chk.sha256:
                    kept = {k: entry[k] for k in ("how", "accepted", "baseline", "attempts") if k in entry}
                else:
                    set_base, base = True, det.version
            if base is not None:
                removed = self._removed_flags(st, base, det.flags, extra)
                if removed:
                    gone = Problem(
                        code=pc.MISSING_FLAGS, detail=f"removed since {base}: {', '.join(removed)}"
                    )
                    return _PathTry(det.version, (gone,))
            how = HOW_CODE_RANGE if det.in_tested_range else HOW_AUTO
            try:
                installed = self._install(capability, chk, how=how)
            except OSError as e:
                return _PathTry(det.version, (_cannot_pin(e),))
            if set_base:
                installed["baseline"] = base
            installed.update(kept)
            lifted = bool(entry) and bool(entry.get("rejected"))
            return _PathTry(det.version, (), installed, lifted=lifted)

    def _pin_discovered(
        self,
        capability: Capability,
        st: Mapping[str, Any],
        *,
        extra: Sequence[Sequence[str]],
        fp: str,
        skip: frozenset[str],
        exe: str | None = None,
    ) -> tuple[str, dict[str, Any], str] | None:
        """Install the newest tested build the vendor left on this Mac (``discover_builds``):
        (version, entry, its path), or None. Builds named by version are filtered without
        running them; each one tried is checked like the PATH file (a staged copy runs)."""
        for path in self._discovered(capability, exe=exe, skip=skip):
            tried = self._pin_from_path(
                capability,
                st,
                exe=path,
                extra=extra,
                exe_name=capability.harness,
                fp=fp,
                tested_only=True,
                skip=skip,
            )
            if tried.installed is not None:
                assert tried.version is not None
                return tried.version, tried.installed, path
        return None

    def _discovered(
        self, capability: Capability, *, skip: frozenset[str], exe: str | None = None
    ) -> list[str]:
        """Paths of builds of the harness's CLI on this Mac (around ``exe``, default the one
        on PATH) that may be tested versions, newest first, at most MAX_DISCOVERED
        (``discover_builds``)."""
        found = exe if exe is not None and os.path.isabs(exe) else self._which(exe or capability.harness)
        if not found or not os.path.lexists(found):
            return []
        out: list[str] = []
        for hint, path in discover_builds(found):
            if hint is not None:
                try:
                    if hint in skip or not version_in_range(parse_version(hint), capability.tested_versions):
                        continue
                except ValueError:
                    continue
            out.append(path)
        return out[:MAX_DISCOVERED]

    def _which(self, name: str) -> str | None:
        """``name`` on the PATH orch uses (as ``detect.resolve_exe`` looks it up), unresolved."""
        found = shutil.which(
            name, path=self.env_path if self.env_path is not None else os.environ.get("PATH", "")
        )
        return found if found and os.path.isabs(found) else None

    @staticmethod
    def _recorded_baseline(st: Mapping[str, Any], version: str) -> str | None:
        """The newest version older than ``version`` whose flags orch recorded (not rejected)."""
        older = [
            v
            for v, e in st["versions"].items()
            if not e.get("rejected") and isinstance(e.get("flags"), list) and _vkey(v) < _vkey(version)
        ]
        return max(older, key=_vkey) if older else None

    @staticmethod
    def _removed_flags(
        st: Mapping[str, Any], base: str, flags: Iterable[str], extra: Sequence[Sequence[str]]
    ) -> tuple[str, ...]:
        """Flags ``base`` had that ``flags`` lacks, among the helps this probe read: a help
        command orch no longer runs (an orch update changed EXTRA_HELP) is not counted."""
        scopes = {""} | {_help_prefix(a) for a in extra}
        old = frozenset(f for f in st["versions"].get(base, {}).get("flags") or () if _scope(f) in scopes)
        return tuple(sorted(old - frozenset(flags)))

    @staticmethod
    def _rejection_holds(entry: Mapping[str, Any], in_range: bool, fp: str | None) -> bool:
        """A rejected version stays refused. Only an orch update lifts it, once the version
        is inside the adapter's tested_versions: one whose capability fingerprint differs
        from the one the rejection was made under (a rejection recorded without one: any).
        A version rejected while it was already inside tested_versions is not lifted that
        way (review safety-5: widening the range fixes nothing for it); the owner's
        ``accept`` does."""
        if not entry.get("rejected"):
            return False
        if not in_range or entry.get("rejected_in_range"):
            return True
        rfp = entry.get("rejected_fp")
        return rfp is not None and rfp == fp

    def pin_if_needed(
        self,
        capability: Capability,
        *,
        exe: str | None = None,
        extra_help: Iterable[Sequence[str]] | None = None,
    ) -> FollowUp | None:
        """``ensure_pinned`` when the current copy cannot be used, as a ``FollowUp``:
        "promoted" (``judge_again``) when it pinned another copy, else None (the current
        copy is fine, or nothing could be pinned: ``follow_up`` then judges the PATH file
        itself and says why)."""
        harness = capability.harness
        old = self._load(harness)
        if self._usable(capability, old, old["current"]):
            return None
        before = old["current"]
        p = self.ensure_pinned(capability, exe=exe, extra_help=extra_help)
        if not p.ok or (p.action == "kept" and p.version == before):
            return None
        entry = self._load(harness)["versions"].get(p.version or "", {})
        # The baseline's entry may be pruned by now: read it as it was.
        base = old["versions"].get(entry.get("baseline") or "", {})
        new_flags, old_flags = frozenset(entry.get("flags") or ()), frozenset(base.get("flags") or ())
        new_cmds, old_cmds = frozenset(entry.get("commands") or ()), frozenset(base.get("commands") or ())
        diff = bool(base) and isinstance(base.get("flags"), list)
        return FollowUp(
            harness=harness,
            action="promoted",
            from_version=before,
            to_version=p.version,
            added_flags=tuple(sorted(new_flags - old_flags)) if diff else (),
            removed_flags=tuple(sorted(old_flags - new_flags)) if diff else (),
            added_commands=tuple(sorted(new_cmds - old_cmds)) if diff else (),
            removed_commands=tuple(sorted(old_cmds - new_cmds)) if diff else (),
            how=p.how,
            mode=p.mode,
            exe=p.exe,
            message_ko=p.message_ko or f"{harness} {p.version} 고정",
            judge_again=True,
        )

    # ---------------------------------------------------------- follow_up

    def follow_up(
        self,
        capability: Capability,
        *,
        exe: str | None = None,
        extra_help: Iterable[Sequence[str]] | None = None,
    ) -> FollowUp:
        """``_follow_up`` with the store's current version afterwards (``FollowUp.current``)."""
        r = self._follow_up(capability, exe=exe, extra_help=extra_help)
        st = self._load(capability.harness)
        cur = st["current"]
        at = st["versions"].get(cur or "", {}).get("promoted_at")
        return dataclasses.replace(r, current=cur, current_at=at if isinstance(at, str) else None)

    def _follow_up(
        self,
        capability: Capability,
        *,
        exe: str | None = None,
        extra_help: Iterable[Sequence[str]] | None = None,
    ) -> FollowUp:
        """Judge the CLI on PATH against the pinned one and follow it when the free checks pass.

        Cheap when nothing changed: the resolved PATH file and orch's own expectations
        are compared with the last judged ones before anything runs. A refusal is
        returned once per PATH file. When the file could not be checked now (timeout,
        launch failure, its bytes changed between the checks and pinning) the action is
        "none" with the problems, and the next call tries again.
        """
        harness = capability.harness
        extra = EXTRA_HELP.get(harness, ()) if extra_help is None else tuple(map(tuple, extra_help))
        # The current copy cannot be used (gone, changed, or no longer allowed): pin another
        # one first; the PATH file is judged against it on the next call (judge_again).
        switched = self.pin_if_needed(capability, exe=exe, extra_help=extra)
        if switched is not None:
            return switched
        fp = _capability_fingerprint(capability, extra)
        resolved, problem = detect.resolve_exe(exe or harness, env_path=self.env_path)
        st = self._load(harness)
        if resolved is None:
            assert problem is not None
            return FollowUp(
                harness=harness,
                action="none",
                from_version=st["current"],
                problems=(problem,),
                message_ko=f"{harness}: PATH에서 실행 파일을 찾지 못함",
            )
        seen = self._seen_key(capability, resolved, extra)
        if self._seen_still(st, seen):
            return FollowUp(harness=harness, action="none", from_version=st["current"])
        # Checked outside the store lock: a hung CLI takes up to (2 + sub-commands) x
        # timeout_s (twice when the copy does not run) and must not hold up
        # ensure_pinned, note_attempt or rollback. The staged copy waits for the lock.
        with (
            self._checked(capability, resolved, extra=extra, exe_name=self._exe_name(exe, harness)) as chk,
            self._locked(harness),
        ):
            st = self._load(harness)
            if self._seen_still(st, seen):
                return FollowUp(harness=harness, action="none", from_version=st["current"])
            st["fp"] = fp
            result, definitive = self._judge(capability, st, chk, extra=extra, fp=fp)
            if result.action == "refused" and result.to_version and definitive:
                st["refused"][result.to_version] = {
                    "at": _iso(self._now()),
                    "problems": _problems_plain(result.problems),
                    "source_path": resolved,
                }
                for v in sorted(st["refused"], key=_vkey)[:-KEEP_REFUSED]:
                    del st["refused"][v]
            if definitive:
                st["seen"] = None if seen is None else {**seen, "pinned": st["current"] is not None}
            if result.action == "promoted":
                st["refused"].pop(result.to_version or "", None)
            if definitive or result.action == "promoted":
                self._save(harness, st)
            return result

    @staticmethod
    def _seen_still(st: Mapping[str, Any], seen: Mapping[str, Any] | None) -> bool:
        """The PATH file was judged already and that judgment still holds.

        ``seen`` also records whether a version was pinned then. A file refused because
        nothing was pinned to compare its flags with is judged again once something is
        pinned (e.g. a tested version given as ``orch-p0 detect --follow --baseline``).
        """
        old = st["seen"]
        if seen is None or not isinstance(old, dict):
            return False
        if {k: v for k, v in old.items() if k != "pinned"} != dict(seen):
            return False
        return bool(old.get("pinned", True)) or st["current"] is None

    def _seen_key(
        self, capability: Capability, resolved: str, extra: Sequence[Sequence[str]]
    ) -> dict[str, Any] | None:
        try:
            fst = os.stat(resolved)
        except OSError:
            return None
        return {
            "path": resolved,
            "dev": fst.st_dev,
            "ino": fst.st_ino,
            "size": fst.st_size,
            "mtime_ns": fst.st_mtime_ns,
            "capability": _capability_fingerprint(capability, extra),
        }

    def _judge(
        self,
        capability: Capability,
        st: dict[str, Any],
        chk: _Checked,
        *,
        extra: Sequence[Sequence[str]],
        fp: str | None = None,
    ) -> tuple[FollowUp, bool]:
        """(result, definitive). Mutates ``st`` on promotion; the caller saves.

        Not definitive: the file could not be checked now (``_TRANSIENT`` problems, its
        bytes changed while it ran, or pinning failed); the action is then "none" so
        nobody is asked about it, and the next ``follow_up`` judges the same file again.
        """
        harness = capability.harness
        probe = chk.probe
        det = probe.detection
        cur, new = st["current"], det.version
        base = {"harness": harness, "from_version": cur, "to_version": new}
        transient = (*chk.problems, *(p for p in det.problems if p.code in _TRANSIENT))

        if new is not None and new == cur:
            return FollowUp(**base, action="none"), not transient
        if transient:
            return (
                FollowUp(
                    **base,
                    action="none",
                    problems=(*chk.problems, *det.problems),
                    message_ko=f"{harness}: PATH의 새 실행 파일을 지금 점검하지 못함. 다음에 다시 봄",
                ),
                False,
            )
        if new is None:
            return (
                FollowUp(
                    **base,
                    action="refused",
                    problems=det.problems,
                    message_ko=f"{harness}: 새 실행 파일의 버전을 읽지 못함. 지금 버전 그대로 씀",
                ),
                True,
            )
        if cur is not None and _vkey(new) < _vkey(cur):
            # P1a-DEFAULT: a downgrade on PATH is not followed automatically.
            return (
                FollowUp(
                    **base, action="none", message_ko=f"{harness} {new}: 지금보다 낮은 버전이라 따라가지 않음"
                ),
                True,
            )

        entry = st["versions"].get(new)
        # A rejection only stops auto-following (see _rejection_holds): an orch update whose
        # tested_versions covers the version follows it again (how=code_range).
        if entry and self._rejection_holds(entry, det.in_tested_range, fp):
            problem = Problem(code=pc.VERSION_OUT_OF_RANGE, detail=f"{new} rejected: {entry['rejected']}")
            return (
                FollowUp(
                    **base,
                    action="refused",
                    problems=(problem,),
                    message_ko=f"{harness} {new}: 전에 거부한 버전({entry['rejected']}). 지금 버전 그대로 씀",
                ),
                True,
            )

        # Compare only what this probe read: a help command orch no longer runs (an orch
        # update changed EXTRA_HELP) must not look like flags the CLI dropped.
        scopes = {""} | {_help_prefix(a) for a in extra}
        cur_entry = st["versions"].get(cur or "", {})
        old_flags = frozenset(f for f in cur_entry.get("flags") or () if _scope(f) in scopes)
        old_cmds = frozenset(c for c in cur_entry.get("commands") or () if _scope(c) in scopes)
        new_cmds = _commands(probe)
        diff = {
            "added_flags": tuple(sorted(det.flags - old_flags)) if cur else (),
            "removed_flags": tuple(sorted(old_flags - det.flags)) if cur else (),
            "added_commands": tuple(sorted(new_cmds - old_cmds)) if cur else (),
            "removed_commands": tuple(sorted(old_cmds - new_cmds)) if cur else (),
        }
        # Inside the range, removed flags are only listed, since the paid conformance run
        # already covered that version. With nothing pinned, a version above the range is
        # followed on its required flags alone (P1a-DEFAULT, owner decision 2026-12-08); one
        # below it is refused.
        problems = list(det.problems)
        no_baseline = cur is None and _above_range(new, capability.tested_versions)
        if not det.in_tested_range and (cur is not None or no_baseline):
            # Outside the tested range is expected here: the free checks decide.
            problems = [p for p in problems if p.code != pc.VERSION_OUT_OF_RANGE]
            if diff["removed_flags"]:
                removed = ", ".join(diff["removed_flags"])
                problems.append(Problem(code=pc.MISSING_FLAGS, detail=f"removed since {cur}: {removed}"))
        if problems:
            detail = "; ".join(f"{p.code}: {p.detail}" if p.detail else p.code for p in problems)
            if cur is None and not det.in_tested_range and not no_baseline:
                msg = f"{harness} {new}: 시험한 범위보다 낮은 버전. 확인 필요: {detail[:300]}"
            elif cur is None and not det.in_tested_range:
                msg = (
                    f"{harness} {new}: 시험한 범위 밖이고 비교할 고정 버전이 없음. 확인 필요: {detail[:300]}"
                )
            elif cur is None:
                msg = f"{harness} {new}: 무료 점검 실패. 확인 필요: {detail[:300]}"
            else:
                msg = (
                    f"{harness} 새 버전 {new}: 무료 점검 실패. 지금 버전({cur}) 그대로 씀. "
                    f"확인 필요: {detail[:300]}"
                )
            return (
                FollowUp(**base, **diff, action="refused", problems=tuple(problems), message_ko=msg),
                True,
            )

        how = HOW_CODE_RANGE if det.in_tested_range else HOW_AUTO
        try:
            installed = self._install(capability, chk, how=how)
        except OSError as e:
            problem = _cannot_pin(e)
            return (
                FollowUp(
                    **base,
                    **diff,
                    action="none",
                    problems=(problem,),
                    message_ko=f"{harness} 새 버전 {new}: 고정하지 못함. 다음에 다시 봄",
                ),
                False,
            )
        if how == HOW_AUTO:
            installed["baseline"] = cur
        lifted = bool(entry and entry.get("rejected"))
        st["versions"][new] = installed
        if cur is not None and self._keepable(capability, st, cur):
            st["previous"] = cur
        elif st["previous"] == new or not self._keepable(capability, st, st["previous"]):
            # The current copy is gone: keep an older usable one for a rollback.
            st["previous"] = None
        st["current"] = new
        self._prune(harness, st)
        e = st["versions"][new]
        if how == HOW_AUTO and cur is None:
            msg = (
                f"{harness} 없음 → {new}: 시험한 범위 밖이고 비교할 버전이 없어 필요한 플래그만 보고 따라감. "
                f"처음 시도 {PROBATION_ATTEMPTS}개를 지켜봄"
            )
        elif how == HOW_AUTO:
            msg = f"{harness} {cur} → {new}: 무료 점검 통과, 자동으로 따라감"
            if diff["added_flags"] or diff["added_commands"]:
                msg += f" (새 플래그 {len(diff['added_flags'])}개, 새 명령 {len(diff['added_commands'])}개)"
        else:
            msg = f"{harness} {cur or '없음'} → {new}: 시험한 범위 안이라 따라감"
        if lifted:
            msg += ". 전에 거부한 버전이지만 orch 업데이트가 시험한 범위에 넣어 거부를 풀고 따라감"
        if e["mode"] == MODE_PATH:
            msg += ". 복사본이 실행되지 않아 원래 파일을 씀"
        return (
            FollowUp(
                **base, **diff, action="promoted", how=how, mode=e["mode"], exe=e["exe"], message_ko=msg
            ),
            True,
        )

    # ---------------------------------------------------------- rollback

    def rollback(self, harness: str, reason: str, *, version: str | None = None) -> Rollback:
        """Mark ``version`` (default: current) rejected; when it is current, ``previous`` takes over.

        The rejected version's copy is deleted and it is never pinned or followed again
        unless the adapter's tested_versions come to cover it. With no previous copy,
        nothing is current afterwards (``ensure_pinned`` refuses).
        """
        with self._locked(harness):
            st = self._load(harness)
            out = self._rollback_locked(harness, st, reason, version, capability=CAPABILITIES.get(harness))
            self._save(harness, st)
            return out

    def _mark_rejected(
        self, st: dict[str, Any], version: str, reason: str, *, capability: Capability | None
    ) -> None:
        """Under the store lock: ``version`` is rejected under the capability in hand (its
        fingerprint, and whether tested_versions covered it then: ``_rejection_holds``)."""
        entry = st["versions"].setdefault(version, {"exe": None, "how": None, "promoted_at": None})
        entry["rejected"] = reason or "rejected"
        if capability is not None:
            st["fp"] = _capability_fingerprint(capability, EXTRA_HELP.get(capability.harness, ()))
        entry["rejected_fp"] = st.get("fp")
        entry["rejected_in_range"] = capability is not None and self._in_tested(capability, version)
        entry["rejected_at"] = _iso(self._now())
        entry.pop("stopped", None)
        # The PATH file is judged again: still that version, it is refused and the person
        # is told (the '지금 할 일' item names ``orch-p0 cli accept``).
        st["seen"] = None

    def _rollback_locked(
        self,
        harness: str,
        st: dict[str, Any],
        reason: str,
        version: str | None,
        *,
        capability: Capability | None = None,
    ) -> Rollback:
        cur = st["current"]
        bad = version or cur
        if bad is None:
            return Rollback(
                harness=harness,
                rolled_back=False,
                from_version=None,
                to_version=None,
                exe=None,
                reason=reason,
                message_ko=f"{harness}: 고정된 버전이 없어 되돌릴 것이 없음",
            )
        self._mark_rejected(st, bad, reason, capability=capability)
        if bad != cur:
            cur_exe = st["versions"].get(cur or "", {}).get("exe")
            if st["previous"] == bad:
                st["previous"] = None
            self._prune(harness, st)
            return Rollback(
                harness=harness,
                rolled_back=False,
                from_version=bad,
                to_version=cur,
                exe=cur_exe,
                reason=reason,
                message_ko=f"{harness} {bad}: 거부로 표시함. 지금 버전({cur or '없음'}) 그대로",
            )
        prev = st["previous"]
        st["current"], st["previous"] = prev, None
        self._prune(harness, st)
        if prev is None:
            return Rollback(
                harness=harness,
                rolled_back=True,
                from_version=bad,
                to_version=None,
                exe=None,
                reason=reason,
                message_ko=f"{harness} {bad}: 거부함({reason}). 되돌릴 이전 버전이 없음",
            )
        return Rollback(
            harness=harness,
            rolled_back=True,
            from_version=bad,
            to_version=prev,
            exe=st["versions"][prev].get("exe"),
            reason=reason,
            message_ko=f"{harness} {bad}: 거부함({reason}). {prev}로 되돌림",
        )

    # ---------------------------------------------------------- probation

    def note_attempt(
        self,
        harness: str,
        version: str | None,
        *,
        drift: bool,
        reason: str = "harness_drift",
        capability: Capability | None = None,
        codes: Iterable[str] = (),
        card: str | None = None,
        upgrade: bool = False,
    ) -> Rollback | None:
        """One finished run that launched ``version`` (from ``Pinned.version``).

        A run without drift counts toward the probation of an auto-promoted version (its
        first ``PROBATION_ATTEMPTS`` runs) and clears a stopped mark (it ran). ``upgrade``:
        the vendor refused this version (§4.7): it is marked stopped and the result names
        it with when it was pinned; nothing switches.

        A drift says what showed it (``codes``: ``Classification.drift_codes``) and on which
        card. Only a signal in ``VERSION_DRIFT_CODES`` points at the version (owner
        decision 2026-12-08, review safety-1); for the current version:

        - in probation, or shown on ``DRIFT_CARDS_TO_REJECT`` different cards: rejected, and
          orch goes back to the ``previous`` copy, else to a tested build the vendor's
          updater left on this Mac (``discover_builds``); with neither, nothing changes but
          a stopped mark and the result says the harness has nothing to run (``rolled_back``
          False, ``to_version`` None; the version is not rejected, a newer one is followed);
        - else the card is recorded and the result is ``again`` (the run's offerings may
          come back on: another card decides).

        Any other drift rejects nothing; in probation it goes back to the previous copy
        (the version is dropped, the same PATH file is not followed again until it changes).
        A version signal of the previous copy drops it as previous; one of another version
        on probation rejects it. ``capability``: default the adapter's.
        """
        if version is None:
            return None
        cap = capability if capability is not None else CAPABILITIES.get(harness)
        signal = frozenset(codes) & VERSION_DRIFT_CODES
        st = self._load(harness)
        entry = st["versions"].get(version)
        if entry is None:
            return self._again(harness, st, version) if drift and version != st["current"] else None
        if upgrade:
            return self._note_upgrade(harness, version, reason)
        if not drift and not (self._in_probation(st, version) or entry.get("stopped")):
            return None
        if drift and version != st["current"] and entry.get("rejected"):
            return self._again(harness, st, version)
        with self._locked(harness):
            st = self._load(harness)
            entry = st["versions"].get(version)
            if entry is None or entry.get("rejected"):
                return self._again(harness, st, version) if drift and version != st["current"] else None
            probation = self._in_probation(st, version)
            if not drift:
                if probation:
                    entry["attempts"] = int(entry.get("attempts") or 0) + 1
                entry.pop("stopped", None)
                self._save(harness, st)
                return None
            if cap is None:
                return None
            st["fp"] = _capability_fingerprint(cap, EXTRA_HELP.get(harness, ()))
            why = f"probation: {reason}" if probation else reason
            if version != st["current"]:
                return self._drift_not_current(harness, st, version, why, cap, signal=bool(signal))
            if not signal:
                return self._drift_maybe_not_the_cli(harness, st, version, why, cap, probation=probation)
            if not probation and not self._confirmed(entry, signal, card):
                self._record_drift(entry, signal, card)
                self._save(harness, st)
                return Rollback(
                    harness=harness,
                    rolled_back=False,
                    from_version=version,
                    to_version=version,
                    exe=entry.get("exe"),
                    reason=why,
                    again=True,
                    message_ko=(
                        f"{harness} {version}: CLI 버전 이상({reason}). 다른 작업에서도 같은 이상이 "
                        "나오면 되돌림"
                    ),
                )
            return self._drift_reject(harness, st, version, why, cap, reason=reason)

    def _note_upgrade(self, harness: str, version: str, reason: str) -> Rollback | None:
        with self._locked(harness):
            st = self._load(harness)
            entry = st["versions"].get(version)
            if entry is None or entry.get("rejected"):
                return None
            entry["stopped"] = {"why": "upgrade", "at": _iso(self._now()), "reason": reason[:200]}
            self._save(harness, st)
            at = entry.get("promoted_at")
            return Rollback(
                harness=harness,
                rolled_back=False,
                from_version=version,
                to_version=None if version == st["current"] else st["current"],
                exe=None,
                reason="upgrade",
                message_ko=f"{harness} {version}: 제조사가 새 버전을 요구함",
                pinned_at=at if isinstance(at, str) else None,
                upgrade=True,
            )

    @staticmethod
    def _confirmed(entry: Mapping[str, Any], signal: frozenset[str], card: str | None) -> bool:
        """The same version signal on DRIFT_CARDS_TO_REJECT different cards, this one included."""
        seen = entry.get("drift_cards") if isinstance(entry.get("drift_cards"), dict) else {}
        for code in signal:
            cards = {c for c in seen.get(code) or () if isinstance(c, str)}
            if card is not None:
                cards.add(card)
            if len(cards) >= DRIFT_CARDS_TO_REJECT:
                return True
        return False

    @staticmethod
    def _record_drift(entry: dict[str, Any], signal: frozenset[str], card: str | None) -> None:
        seen = entry.get("drift_cards") if isinstance(entry.get("drift_cards"), dict) else {}
        for code in sorted(signal):
            cards = [c for c in seen.get(code) or () if isinstance(c, str)]
            if card is not None and card not in cards:
                cards.append(card)
            seen[code] = cards[-DRIFT_CARDS_KEEP:]
        entry["drift_cards"] = seen

    def _drift_not_current(
        self, harness: str, st: dict[str, Any], version: str, why: str, cap: Capability, *, signal: bool
    ) -> Rollback | None:
        """A drift of a version no longer launched (the run started before another was pinned)."""
        if signal and self._in_probation(st, version):
            self._rollback_locked(harness, st, why, version, capability=cap)
            self._save(harness, st)
            return self._again(harness, st, version)
        if signal and st["previous"] == version:
            # Review behaviour-3: no longer a version to go back to.
            st["previous"] = None
            self._prune(harness, st)
            self._save(harness, st)
            cur = st["current"]
            return Rollback(
                harness=harness,
                rolled_back=False,
                from_version=version,
                to_version=cur,
                exe=st["versions"].get(cur or "", {}).get("exe"),
                reason=why,
                again=True,
                previous_dropped=True,
                message_ko=f"{harness} {version}: 이전 버전에도 이상({why}). 되돌아갈 버전으로 두지 않음",
            )
        self._save(harness, st)
        return self._again(harness, st, version)

    def _drift_maybe_not_the_cli(
        self, harness: str, st: dict[str, Any], version: str, why: str, cap: Capability, *, probation: bool
    ) -> Rollback | None:
        """A drift the Mac or the run may have caused (no version signal): nothing is
        rejected. A version in probation goes back to a usable previous copy and is
        dropped; ``seen`` stays, so the same PATH file is not followed again until it
        changes. Otherwise nothing changes (the offerings stay off as before, §5)."""
        prev = st["previous"]
        if not probation or not self._keepable(cap, st, prev):
            self._save(harness, st)
            return None
        assert prev is not None
        st["current"], st["previous"] = prev, None
        self._prune(harness, st)
        self._save(harness, st)
        return Rollback(
            harness=harness,
            rolled_back=True,
            from_version=version,
            to_version=prev,
            exe=st["versions"][prev].get("exe"),
            reason=why,
            message_ko=(
                f"{harness} {version}: 처음 시도에서 이상({why}). 거부하지 않고 {prev}로 되돌림. "
                "PATH의 파일이 바뀌면 다시 봄"
            ),
        )

    def _drift_reject(
        self, harness: str, st: dict[str, Any], version: str, why: str, cap: Capability, *, reason: str
    ) -> Rollback:
        """The current version drifted for sure: reject it and go back, or stop."""
        if self._keepable(cap, st, st["previous"]):
            out = self._rollback_locked(harness, st, why, version, capability=cap)
            self._save(harness, st)
            return out
        extra = EXTRA_HELP.get(harness, ())
        found = self._pin_discovered(cap, st, extra=extra, fp=st["fp"], skip=frozenset({version}))
        if found is not None:
            to, new_entry, path = found
            # Review safety-4: the build found becomes current before anything is pruned.
            self._mark_rejected(st, version, why, capability=cap)
            st["versions"][to] = new_entry
            st["current"], st["previous"] = to, None
            self._prune(harness, st)
            self._save(harness, st)
            return Rollback(
                harness=harness,
                rolled_back=True,
                from_version=version,
                to_version=to,
                exe=new_entry.get("exe"),
                reason=why,
                message_ko=(
                    f"{harness} {version}: 거부함({why}). 이 맥에 남아 있던 시험한 {to}로 되돌림({path})"
                ),
            )
        entry = st["versions"][version]
        entry["stopped"] = {"why": "drift", "at": _iso(self._now()), "reason": why[:200]}
        self._save(harness, st)
        at = entry.get("promoted_at")
        return Rollback(
            harness=harness,
            rolled_back=False,
            from_version=version,
            to_version=None,
            exe=None,
            reason=why,
            message_ko=f"{harness} {version}: CLI 버전 이상({reason}). 되돌릴 버전이 없어 이 CLI를 멈춤",
            pinned_at=at if isinstance(at, str) else None,
        )

    def _again(self, harness: str, st: Mapping[str, Any], version: str) -> Rollback | None:
        """A drift of ``version`` that is no longer launched: the current copy, if usable
        as far as the store can tell, is what runs next (``Rollback.again``)."""
        cur = st["current"]
        entry = st["versions"].get(cur or "", {})
        if cur is None or entry.get("rejected") or not entry.get("exe"):
            return None
        return Rollback(
            harness=harness,
            rolled_back=False,
            from_version=version,
            to_version=cur,
            exe=entry.get("exe"),
            reason="again",
            again=True,
        )

    @staticmethod
    def _in_probation(st: Mapping[str, Any], version: str) -> bool:
        e = st["versions"].get(version)
        return bool(
            e
            and e.get("how") == HOW_AUTO
            and not e.get("rejected")
            and int(e.get("attempts") or 0) < PROBATION_ATTEMPTS
        )

    # ---------------------------------------------------------- owner acceptance

    def find_build(self, capability: Capability, version: str, *, exe: str | None = None) -> str | None:
        """A file of ``version`` to accept: orch's own copy when it is intact, the CLI on
        PATH (``exe``), or a build the vendor left on this Mac. ``--version`` only runs on
        the PATH file and on unnamed builds (free)."""
        harness = capability.harness
        st = self._load(harness)
        entry = st["versions"].get(version)
        if entry and isinstance(entry.get("exe"), str) and self._file_ok(entry):
            return str(entry["exe"])
        resolved, _ = detect.resolve_exe(exe or harness, env_path=self.env_path)
        if resolved is not None:
            got, _ = detect.read_version(
                capability, resolved, run=self._run, timeout_s=self.timeout_s, env_path=self.env_path
            )
            if got == version:
                return resolved
        found = self._which(harness)
        for hint, path in discover_builds(found) if found else ():
            if hint == version:
                return path
            if hint is None:
                got, _ = detect.read_version(
                    capability, path, run=self._run, timeout_s=self.timeout_s, env_path=self.env_path
                )
                if got == version:
                    return path
        return None

    @contextlib.contextmanager
    def candidate(
        self,
        capability: Capability,
        src: str,
        *,
        extra_help: Iterable[Sequence[str]] | None = None,
    ) -> Iterator[Candidate]:
        """A private copy of ``src`` with the free checks done, for the paid checks to run
        on before ``accept``; the copy goes away on exit unless ``accept`` pinned it. A
        version outside tested_versions is expected here and not a problem; a missing
        required flag or an unreadable version is."""
        harness = capability.harness
        extra = EXTRA_HELP.get(harness, ()) if extra_help is None else tuple(map(tuple, extra_help))
        resolved, problem = detect.resolve_exe(src, env_path=self.env_path)
        if resolved is None:
            yield Candidate(
                harness=harness,
                exe=src,
                version=None,
                sha256=None,
                mode=MODE_COPY,
                source=src,
                problems=(problem or Problem(code=pc.EXE_MISSING, detail=src),),
            )
            return
        with self._checked(capability, resolved, extra=extra, exe_name=harness) as chk:
            det = chk.probe.detection
            problems = tuple(p for p in (*chk.problems, *det.problems) if p.code != pc.VERSION_OUT_OF_RANGE)
            if det.version is None and not problems:
                problems = (Problem(code=pc.VERSION_UNPARSABLE, detail=resolved),)
            exe = str(chk.staged) if chk.mode == MODE_COPY and chk.staged is not None else chk.source
            yield Candidate(
                harness=harness,
                exe=exe,
                version=det.version,
                sha256=chk.sha256,
                mode=chk.mode,
                source=chk.source,
                problems=problems,
                checked=chk,
            )

    def accept(self, capability: Capability, cand: Candidate, *, evidence: Mapping[str, Any]) -> Pinned:
        """Pin ``cand`` (the very bytes the paid checks ran on) as how=paid_conformance:
        allowed without an orch release, not on probation, any rejection cleared. It becomes
        current; a usable old current stays as previous. ``evidence``: what passed (check
        ids and statuses, the run id, the binary's sha256), kept in state.json."""
        harness = capability.harness
        if not cand.ok or not isinstance(cand.checked, _Checked):
            raise ValueError(f"{harness}: this candidate did not pass the free checks")
        assert cand.version is not None
        with self._locked(harness):
            st = self._load(harness)
            installed = self._install(capability, cand.checked, how=HOW_OWNER)
            installed["accepted"] = dict(evidence)
            st["fp"] = _capability_fingerprint(capability, EXTRA_HELP.get(harness, ()))
            st["seen"] = None  # the PATH file is judged again against what is pinned now
            msg = f"{harness} {cand.version}: 유료 점검을 모두 통과해 받아들임"
            return self._commit_pin(capability, st, cand.version, installed, msg)


def allowed_versions(root: Path, harness: str) -> frozenset[str]:
    """Auto-promoted, not rejected versions of ``harness`` in the store at ``root`` (read only)."""
    return CliVersions(root).allowed_versions(harness)


__all__ = [
    "CAPABILITIES",
    "EXTRA_HELP",
    "HOW_AUTO",
    "HOW_CODE_RANGE",
    "HOW_OWNER",
    "MODE_COPY",
    "MODE_PATH",
    "PROBATION_ATTEMPTS",
    "VERSION_DRIFT_CODES",
    "Candidate",
    "CliVersions",
    "FollowUp",
    "Pinned",
    "Rollback",
    "allowed_versions",
    "discover_builds",
]
