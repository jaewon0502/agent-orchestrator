"""orch's own pinned copy of each agent CLI (DESIGN §4.7; owner decision 3, 2026-12-06).

orch never launches the person's CLI in place: the vendor's installer replaces or
deletes old version files, which would swap the binary under running attempts. It
keeps a copy per version under ``<state_root>/cli/<harness>/`` (dirs 0700)::

    <version>/<exe>   the copied binary (its mode kept)
    .stage-*/<exe>    a private copy while it is checked (removed afterwards)
    state.json        {"v": 1, "harness", "current", "previous", "versions", "refused", "seen"}

``versions[<version>]``: ``exe`` (the path to launch), ``mode`` ("copy", or "path"
when the copy could not be made or could not run and the original file is used),
``source_path``, ``sha256``/``size``/``mtime_ns`` of the launched file,
``help_sha256`` (``detect.help_snapshot``), ``flags``, ``commands``, ``promoted_at``,
``how`` ("code_range": inside the adapter's ``tested_versions``; "auto_free_check":
followed after the free checks below), ``rejected`` (reason or null) and
``attempts`` (finished attempts counted during probation). ``refused`` keeps the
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
An auto-promoted version is on probation for its first attempts (``note_attempt``):
harness drift there rolls back to ``previous`` and marks the version rejected. A
rejection stops auto-following only: once an orch update puts the version in the
adapter's tested_versions (paid conformance passed), it is pinned and followed again.
Paid conformance stays manual (``orch-p0 checks run --kind paid``).

One writer at a time: a thread lock plus ``flock`` on ``<harness>/.lock``. Every
write is atomic (temp file, fsync, ``os.replace``). Readers need no lock.
"""

from __future__ import annotations

import contextlib
import copy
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
from orch.adapters.base import Capability, commands_from_help, parse_version, version_allowed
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
MODE_COPY = "copy"
MODE_PATH = "path"

#: Finished attempts an auto-promoted version stays on probation for (P1a-DEFAULT).
PROBATION_ATTEMPTS = 3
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
        }


@dataclass(frozen=True, kw_only=True)
class Rollback:
    """``rollback`` / ``note_attempt``: a version marked rejected, maybe a switch back."""

    harness: str
    rolled_back: bool  # current changed
    from_version: str | None  # the rejected version
    to_version: str | None  # current afterwards (None: nothing left to launch)
    exe: str | None
    reason: str
    message_ko: str = ""

    def as_dict(self) -> dict[str, Any]:
        return {
            "harness": self.harness,
            "rolled_back": self.rolled_back,
            "from_version": self.from_version,
            "to_version": self.to_version,
            "reason": self.reason,
            "message_ko": self.message_ko,
        }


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
        """Auto-promoted versions not rejected: detection and adapters accept these too."""
        return self._allowed(self._load(harness))

    @staticmethod
    def _allowed(st: Mapping[str, Any]) -> frozenset[str]:
        return frozenset(
            v
            for v, e in st["versions"].items()
            if e.get("how") == HOW_AUTO and not e.get("rejected") and e.get("promoted_at")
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
            "allowed": sorted(self._allowed(st), key=_vkey),
            "rejected": sorted((v for v, e in st["versions"].items() if e.get("rejected")), key=_vkey),
            "refused": sorted(st["refused"], key=_vkey),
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
        except OSError:
            pass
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
    ) -> Pinned:
        """The pinned binary to launch now (§4.7).

        Keeps the current copy while it is unchanged and its version is still allowed
        (``tested_versions`` or auto-promoted). Otherwise pins the CLI found on PATH
        (``exe``, default the harness name) when detection accepts it, and failing
        that falls back to ``previous``. Does not follow a newer version that needs
        the free checks; ``follow_up`` does. ``exe_name``: file name of the copy
        (default: the base name of ``exe``), e.g. the harness name for a tested
        version's binary that an updater left under another name.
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
            version, problems, installed = self._pin_from_path(
                capability, st, exe=exe, extra=extra, exe_name=exe_name
            )
            if installed is not None:
                assert version is not None
                old = st["current"]
                st["versions"][version] = installed
                if old != version and self._usable(capability, st, old):
                    st["previous"] = old
                elif st["previous"] == version:
                    st["previous"] = None
                st["current"] = version
                self._prune(harness, st)
                self._save(harness, st)
                mode = st["versions"][version]["mode"]
                msg = f"{harness} {version} 고정"
                if mode == MODE_PATH:
                    msg += ". 복사본이 실행되지 않아 원래 파일을 씀"
                return self._pinned(harness, st, "pinned", msg)
            if self._usable(capability, st, st["previous"]):
                old = st["current"]
                st["current"], st["previous"] = st["previous"], None
                self._prune(harness, st)
                self._save(harness, st)
                msg = f"{harness} {old or '?'}: 고정한 파일을 쓸 수 없어 {st['current']}로 돌아감"
                return self._pinned(harness, st, "kept", msg)
            codes = ", ".join(p.code for p in problems)
            return Pinned(
                harness=harness,
                action="refused",
                version=version,
                problems=tuple(problems),
                message_ko=f"{harness}: 쓸 수 있는 고정 버전이 없음 ({codes})",
            )

    def _pin_from_path(
        self,
        capability: Capability,
        st: Mapping[str, Any],
        *,
        exe: str | None,
        extra: Sequence[Sequence[str]],
        exe_name: str | None = None,
    ) -> tuple[str | None, list[Problem], dict[str, Any] | None]:
        """ensure_pinned's check of the PATH file: (version, problems, installed entry or None)."""
        harness = capability.harness
        resolved, problem = detect.resolve_exe(exe or harness, env_path=self.env_path)
        if resolved is None:
            return None, [problem or Problem(code=pc.EXE_MISSING, detail=exe or harness)], None
        name, allowed = self._exe_name(exe_name or exe, harness), self._allowed(st)
        with self._checked(capability, resolved, extra=extra, exe_name=name, allowed=allowed) as chk:
            det = chk.probe.detection
            problems = [*chk.problems, *det.problems]
            entry = st["versions"].get(det.version or "")
            # A rejection only stops auto-following: a version the adapter's tested_versions
            # covers passed paid conformance, and _install stores it with rejected cleared.
            if not problems and entry and entry.get("rejected") and not det.in_tested_range:
                problems.append(
                    Problem(
                        code=pc.VERSION_OUT_OF_RANGE, detail=f"{det.version} rejected: {entry['rejected']}"
                    )
                )
            if problems:
                return det.version, problems, None
            how = HOW_CODE_RANGE if det.in_tested_range else HOW_AUTO
            try:
                return det.version, [], self._install(capability, chk, how=how)
            except OSError as e:
                return det.version, [_cannot_pin(e)], None

    # ---------------------------------------------------------- follow_up

    def follow_up(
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
            result, definitive = self._judge(capability, st, chk, extra=extra)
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
        # A rejection only stops auto-following (see ensure_pinned): an orch update whose
        # tested_versions covers the version follows it again (how=code_range).
        if entry and entry.get("rejected") and not det.in_tested_range:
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
        # P1a-DEFAULT: with nothing pinned, a version outside tested_versions is refused
        # (no flags to compare with); inside the range, removed flags are only listed,
        # since the paid conformance run already covered that version.
        problems = list(det.problems)
        if not det.in_tested_range and cur is not None:
            # Outside the tested range is expected here: the free checks decide.
            problems = [p for p in problems if p.code != pc.VERSION_OUT_OF_RANGE]
            if diff["removed_flags"]:
                removed = ", ".join(diff["removed_flags"])
                problems.append(Problem(code=pc.MISSING_FLAGS, detail=f"removed since {cur}: {removed}"))
        if problems:
            detail = "; ".join(f"{p.code}: {p.detail}" if p.detail else p.code for p in problems)
            if cur is None and not det.in_tested_range:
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
        st["versions"][new] = installed
        if cur is not None and self._usable(capability, st, cur):
            st["previous"] = cur
        elif st["previous"] == new or not self._usable(capability, st, st["previous"]):
            # The current copy is gone: keep an older usable one for a rollback.
            st["previous"] = None
        st["current"] = new
        self._prune(harness, st)
        e = st["versions"][new]
        if how == HOW_AUTO:
            msg = f"{harness} {cur} → {new}: 무료 점검 통과, 자동으로 따라감"
            if diff["added_flags"] or diff["added_commands"]:
                msg += f" (새 플래그 {len(diff['added_flags'])}개, 새 명령 {len(diff['added_commands'])}개)"
        else:
            msg = f"{harness} {cur or '없음'} → {new}: 시험한 범위 안이라 따라감"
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
            out = self._rollback_locked(harness, st, reason, version)
            self._save(harness, st)
            return out

    def _rollback_locked(
        self, harness: str, st: dict[str, Any], reason: str, version: str | None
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
        entry = st["versions"].setdefault(bad, {"exe": None, "how": None, "promoted_at": None})
        entry["rejected"] = reason or "rejected"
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
        self, harness: str, version: str | None, *, drift: bool, reason: str = "harness_drift"
    ) -> Rollback | None:
        """One finished attempt that launched ``version`` (from ``Pinned.version``).

        An auto-promoted version is on probation for its first ``PROBATION_ATTEMPTS``
        attempts: harness drift there rolls it back (``rollback``) and the result says
        so. Anything else returns None; code-range versions are never touched here.
        """
        if version is None:
            return None
        if not self._in_probation(self._load(harness), version):
            return None
        with self._locked(harness):
            st = self._load(harness)
            if not self._in_probation(st, version):
                return None
            if drift:
                out = self._rollback_locked(harness, st, f"probation: {reason}", version)
            else:
                st["versions"][version]["attempts"] = int(st["versions"][version].get("attempts") or 0) + 1
                out = None
            self._save(harness, st)
            return out

    @staticmethod
    def _in_probation(st: Mapping[str, Any], version: str) -> bool:
        e = st["versions"].get(version)
        return bool(
            e
            and e.get("how") == HOW_AUTO
            and not e.get("rejected")
            and int(e.get("attempts") or 0) < PROBATION_ATTEMPTS
        )


def allowed_versions(root: Path, harness: str) -> frozenset[str]:
    """Auto-promoted, not rejected versions of ``harness`` in the store at ``root`` (read only)."""
    return CliVersions(root).allowed_versions(harness)


__all__ = [
    "CAPABILITIES",
    "EXTRA_HELP",
    "HOW_AUTO",
    "HOW_CODE_RANGE",
    "MODE_COPY",
    "MODE_PATH",
    "PROBATION_ATTEMPTS",
    "CliVersions",
    "FollowUp",
    "Pinned",
    "Rollback",
    "allowed_versions",
]
