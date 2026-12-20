"""Manager-side git layer (DESIGN §2.1, §3.1, §7.1, §7.3, §9.1).

Rules every function here follows:

- One runner builds every git command (``Git.run`` / ``Git.stream``): fixed
  safety ``-c`` options (hooks and fsmonitor off, no network protocols, no
  auto gc), ``GIT_CONFIG_GLOBAL`` set to the manager's file, no system config,
  a minimal environment built from scratch, a timeout, and never a shell (§7.1).
- Only plumbing on the manager's bare canonical repository (§2.1): trees are
  built with a temporary ``GIT_INDEX_FILE``, commits with ``commit-tree``, refs
  with ``update-ref``, merges with ``merge-tree --write-tree``. No checked-out
  work tree of the person's repository is touched; the source repository is
  only ever read (fetch).
- Worker output is read from the files of the work tree, never from the
  worker's ``.git`` or commits (§7.1 R1). File contents are read in Python
  without following symlinks and hashed as-is, so no clean filter, textconv or
  hook named by the worker can run.
- Writers (``materialize``, ``archive_snapshot``) only create entries inside
  an empty directory and never follow symlinks.

Callers serialize writes to one canonical repository with ``repo_lock``
(§2.1). Methods here do not take the lock: it is not re-entrant, and a merge
needs several steps (merge-tree, commit-tree, update-ref) under one lock.
"""

from __future__ import annotations

import contextlib
import errno
import fcntl
import functools
import hashlib
import os
import re
import shutil
import signal
import stat
import subprocess
import tarfile
import tempfile
import threading
import time
from collections.abc import Callable, Iterable, Iterator, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import IO, Any

from orch.envbuild import DEFAULT_PATH

#: ``merge-tree --write-tree`` (§2.1). P1a-DEFAULT: §2.1 names 2.38, but
#: ``--merge-base`` is 2.40; 2.38-2.39 work through the fallback in merge_trees.
MIN_GIT_VERSION = (2, 38, 0)
#: ``merge-tree --merge-base=<commit>``. Older git falls back to the computed
#: merge base and refuses when it differs from the one asked for.
MERGE_BASE_OPTION_VERSION = (2, 40, 0)
#: ``patch-id --verbatim`` (stable order, whitespace kept). P1a-DEFAULT (review round 3):
#: whitespace is content (Python indentation), so a re-indented FAILed change must not keep
#: the FAIL's id, nor a PASS cover it. git 2.38-2.39 have only ``--stable``, which strips it.
PATCH_ID_VERBATIM_VERSION = (2, 40, 0)

DEFAULT_TIMEOUT = 120.0
#: P1a-DEFAULT: timeout of whole-repository operations (import, archive, pack copy).
SLOW_TIMEOUT = 900.0
#: P1a-DEFAULT: how long ``repo_lock`` waits by default.
DEFAULT_LOCK_TIMEOUT = 60.0
#: After SIGKILL, how long to wait for the git process to be reaped.
KILL_WAIT = 5.0
STDERR_TAIL_CHARS = 2000

#: P1a-DEFAULT: collection limits, so a worker cannot make the manager read a
#: huge file or walk an unbounded tree.
DEFAULT_MAX_FILE_BYTES = 64 * 1024 * 1024
DEFAULT_MAX_FILES = 200_000
#: P1a-DEFAULT: bytes of new content (blobs not yet stored, each counted once)
#: one collection may write. Sparse or rewritten files cost the worker almost
#: nothing, and every collector pass writes again. What a refused pass wrote
#: stays stored, so the next pass goes on from there.
DEFAULT_MAX_NEW_BYTES = 1024 * 1024 * 1024
#: P1a-DEFAULT: bytes one collection reads and hashes, stored or not, of files
#: that are new or differ from the start tree. Sparse files cost the worker
#: nothing but are read in full on every pass; about 6 s of reading at this
#: size. Unchanged start-tree files are read too but not counted: the start
#: tree bounds them, so a large repository is not refused for its size.
DEFAULT_MAX_READ_BYTES = 8 * 1024 * 1024 * 1024
#: ``fastimport.unpackLimit`` of the collector's fast-import: always loose
#: objects, as ``hash-object -w`` wrote them, so passes do not pile up packs
#: (``reclaim`` packs loose objects; it does not merge packs).
FAST_IMPORT_UNPACK_LIMIT = 1_000_000_000
#: P1a-DEFAULT: bytes of ``ls-files --others`` output (untracked names, held in
#: memory) one collection reads before it gives up.
MAX_LIST_BYTES = 64 * 1024 * 1024
#: P1a-DEFAULT: untracked paths collection never takes, whatever the repo's
#: .gitignore says: the bytecode Python writes when a worker runs the tests in
#: its work tree. It is never source, and §8.1 fails any .pyc, so collecting it
#: struck honest attempts. Passed as ``--exclude``, which outranks every
#: .gitignore (no ``!`` rule there brings it back). Only untracked paths: a
#: .pyc tracked in the start tree, or one outside ``__pycache__``, is still
#: collected and checked.
UNTRACKED_EXCLUDES = ("**/__pycache__/*.py[co]",)
#: P1a-DEFAULT: timeout of listing untracked files. git blocks on a FIFO it
#: opens (a ``.gitignore``, the ``HEAD`` of a nested ``.git``) until then; a
#: 200k-file tree lists in about a second.
LIST_TIMEOUT = 60.0
#: How often a path that changes type while it is read (a race with the
#: worker) is read again before collection gives up.
TYPE_CHANGE_TRIES = 3
#: P1a-DEFAULT (DN-22): ``Canonical.uncollected`` names this many paths and walks at most
#: this many entries in all to add up their bytes.
UNCOLLECTED_MAX_PATHS = 20
UNCOLLECTED_WALK_MAX = 10_000
#: Tool caches a worker's test run leaves (never source): not reported as uncollected.
UNCOLLECTED_SKIP_DIRS = frozenset({"__pycache__", ".pytest_cache", ".mypy_cache", ".ruff_cache"})
#: P1a-DEFAULT (DN-22): ``Canonical.wholly_ignored`` checks nothing (answers "none") in a
#: tree with more .gitignore files than this, so an attempt's start stays quick.
IGNORE_CHECK_MAX_FILES = 1000
#: Default byte limit of ``blob_text``.
DEFAULT_TEXT_LIMIT = 256 * 1024

#: OWNER-OK 2026-12-06: fallback identity of the manager's commits. The identity
#: setup stores (GitHub login or computer name, ``orch.owner_names``) is passed to
#: ``Git(identity=...)``; these constants hold when none is stored (public repo,
#: so no person's name or machine here).
MANAGER_NAME = "agent-orchestrator"
MANAGER_EMAIL = "orch@localhost"
#: Date of commits that only wrap a tree (``commit_for_tree``, the worker's
#: start commit), so the same tree and parent always give the same commit.
FIXED_DATE = "1000000000 +0000"
_IDENTITY_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9 ._-]{0,63}$")
_IDENTITY_EMAIL_RE = re.compile(r"^[A-Za-z0-9._+-]{1,64}@[A-Za-z0-9.-]{1,190}$")


@dataclass(frozen=True, slots=True)
class CommitIdentity:
    """Author and committer of the manager's commits (GIT_AUTHOR_* and GIT_COMMITTER_*)."""

    name: str
    email: str

    def __post_init__(self) -> None:
        # fullmatch: with match, "$" would also accept a trailing newline.
        if not _IDENTITY_NAME_RE.fullmatch(self.name) or not _IDENTITY_EMAIL_RE.fullmatch(self.email):
            raise ValueError(f"unusable commit identity: {self.name!r} <{self.email!r}>")


DEFAULT_IDENTITY = CommitIdentity(MANAGER_NAME, MANAGER_EMAIL)

FILE_MODE = "100644"
EXEC_MODE = "100755"
SYMLINK_MODE = "120000"
GITLINK_MODE = "160000"

SOURCE_PREFIX = "refs/remotes/source/"
WIP_PREFIX = "refs/orch/wip/"
IMPORT_PREFIX = "refs/orch/import/"
BUNDLE_TMP_PREFIX = "refs/orch/bundle/"
#: P1a-DEFAULT: ref namespaces the manager itself writes; a new namespace
#: outside these (refs/replace, refs/notes, ...) is an integrity problem (§7.1).
MANAGED_REF_NAMESPACES = frozenset({"refs/heads", "refs/remotes", "refs/orch"})

#: Passed as ``-c`` to every git command (§7.1). The first two are the
#: design's; P1a-DEFAULT: the rest close other ways config could run something
#: or reach the network.
SAFE_CONFIG: tuple[str, ...] = (
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "core.attributesFile=/dev/null",
    "core.excludesFile=/dev/null",
    "core.splitIndex=false",
    "core.untrackedCache=false",
    "gc.auto=0",
    "maintenance.auto=false",
    "commit.gpgSign=false",
    "submodule.recurse=false",
    # Local paths and bundle files only: no network transport, no ext::.
    "protocol.allow=never",
    "protocol.file.allow=always",
)

_O_DIR = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | getattr(os, "O_CLOEXEC", 0)


# ---------------------------------------------------------------------------
# Errors


class GitError(Exception):
    """A git command failed. Carries the argv and the tail of stderr."""

    def __init__(self, argv: Sequence[str], returncode: int, stderr: bytes | str = b"", note: str = ""):
        self.argv = tuple(argv)
        self.returncode = returncode
        text = stderr.decode("utf-8", "replace") if isinstance(stderr, bytes) else stderr
        self.stderr_tail = text[-STDERR_TAIL_CHARS:].strip()
        self.note = note
        shown = " ".join(_display_args(self.argv))
        msg = f"git failed (exit {returncode}): {shown}"
        if note:
            msg += f" [{note}]"
        if self.stderr_tail:
            msg += f"\n{self.stderr_tail}"
        super().__init__(msg)


class GitTimeout(GitError):
    """A git command ran past its timeout and was killed with its process group."""


class GitVersionError(RuntimeError):
    """git is missing or too old. The message is shown to the person."""


class RepoLockTimeout(TimeoutError):
    """``repo_lock`` could not get the lock in time."""


class CollectError(Exception):
    """The work tree cannot be collected (over a limit, or unreadable root)."""


class WorkTreeRefused(CollectError):
    """The work tree itself cannot be collected as it is: over a limit, a path
    the manager may not read (EACCES), a FIFO ``.gitignore``. Collecting the
    same tree again fails the same way. Other CollectErrors (listing timeout,
    a path that kept changing, an unopenable root) can pass on a retry."""


class SnapshotError(Exception):
    """A tree or archive cannot be written safely, or does not match its tree."""


def _display_args(argv: Sequence[str]) -> list[str]:
    """Drop the binary path and the fixed ``-c`` prefix from an argv for messages."""
    out: list[str] = []
    skip = False
    for i, a in enumerate(argv):
        if i == 0:
            continue
        if skip:
            skip = False
            continue
        if a == "-c":
            skip = True
            continue
        out.append(a)
    return out


# ---------------------------------------------------------------------------
# Records


@dataclass(frozen=True)
class GitResult:
    argv: tuple[str, ...]
    returncode: int
    stdout: bytes
    stderr: bytes


@dataclass(frozen=True)
class TreeEntry:
    mode: str  # "100644" | "100755" | "120000" | "160000"
    type: str  # "blob" | "commit" (gitlink)
    oid: str


@dataclass(frozen=True)
class Change:
    """One path of ``diff-tree --raw --no-renames``."""

    path: str
    status: str  # "A" | "M" | "D" | "T" (type change)
    old_mode: str  # "000000" when added
    new_mode: str  # "000000" when deleted
    old_blob: str | None
    new_blob: str | None
    #: The new side is a symlink (for a deletion: the old side was).
    is_symlink: bool


@dataclass(frozen=True)
class NumStat:
    path: str
    added: int | None  # None for a binary file
    deleted: int | None


@dataclass(frozen=True)
class MergeResult:
    tree: str | None  # None when there are conflicts
    conflicts: tuple[str, ...]


@dataclass(frozen=True)
class WipSnapshot:
    commit: str
    tree: str
    #: The tree differs from the previous snapshot (or from the start tree on
    #: the first one). Stall detection (§7.3) watches this.
    changed: bool


@dataclass(frozen=True)
class Uncollected:
    """Work-tree paths a snapshot leaves out (DN-22): untracked ignored files and
    directories (``dir/``) and nested repositories (``dir/`` holding a ``.git``)."""

    paths: tuple[str, ...]  # the first ``max_paths`` of them, sorted
    more: int  # how many more were found
    bytes: int  # regular files among all of them (directories walked up to a cap)

    @property
    def count(self) -> int:
        return len(self.paths) + self.more


@dataclass(frozen=True)
class BlobText:
    text: str  # UTF-8, undecodable bytes replaced
    truncated: bool
    binary: bool  # a NUL byte in the first 8000 bytes, as git decides
    size: int


@dataclass(frozen=True)
class SnapshotResult:
    files: tuple[str, ...]  # regular files written
    skipped: tuple[str, ...]  # symlinks, hardlinks, devices, fifos (§7.1 R0)


# ---------------------------------------------------------------------------
# Globs (shared with other modules: protected paths, owns_paths, acceptance)


def path_matches(path: str, glob: str) -> bool:
    """Match a repo-relative path against a repo-relative glob.

    ``*`` and ``?`` stay within one path segment, ``**`` as a whole segment
    matches across directories (``a/**`` everything under ``a``, ``**/x`` an
    ``x`` at any depth, ``a/**/b`` zero or more directories between). A glob is
    anchored at the repository root: ``pytest.ini`` matches only the root file;
    write ``**/pytest.ini`` for any depth. A trailing ``/`` means everything
    below (``src/`` equals ``src/**``). Dotfiles are matched like other names.
    """
    return _glob_regex(glob).fullmatch(path) is not None


def matches_any(path: str, globs: Iterable[str]) -> bool:
    return any(path_matches(path, g) for g in globs)


@functools.lru_cache(maxsize=2048)
def _glob_regex(glob: str) -> re.Pattern[str]:
    if not glob or glob.startswith("/"):
        raise ValueError(f"glob must be repo-relative: {glob!r}")
    if glob.endswith("/"):
        glob += "**"
    parts = glob.split("/")
    out: list[str] = []
    for i, part in enumerate(parts):
        last = i == len(parts) - 1
        if part == "**":
            out.append(".+" if last else "(?:[^/]+/)*")
            continue
        if part in ("", ".", ".."):
            raise ValueError(f"bad glob segment in {glob!r}")
        out.append(_segment_regex(part) + ("" if last else "/"))
    return re.compile("".join(out), re.DOTALL)


def _segment_regex(part: str) -> str:
    res: list[str] = []
    i = 0
    while i < len(part):
        c = part[i]
        if c == "*":
            while i < len(part) and part[i] == "*":
                i += 1
            res.append("[^/]*")
            continue
        res.append("[^/]" if c == "?" else re.escape(c))
        i += 1
    return "".join(res)


# ---------------------------------------------------------------------------
# Validation of what is passed to git as positional arguments

_OID_RE = re.compile(r"(?:[0-9a-f]{40}|[0-9a-f]{64})")
_REF_BAD = re.compile(r"[\x00-\x20\x7f~^:?*\[\\]")
_ATTEMPT_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,63}")


def _check_oid(oid: str) -> str:
    if not isinstance(oid, str) or not _OID_RE.fullmatch(oid):
        raise ValueError(f"not a full object id: {oid!r}")
    return oid


def _check_rev(rev: str) -> str:
    """A revision for a positional argument: never an option, no whitespace."""
    if not isinstance(rev, str) or not rev or rev.startswith("-") or any(c.isspace() for c in rev):
        raise ValueError(f"bad revision: {rev!r}")
    if any(ord(c) < 0x20 or ord(c) == 0x7F for c in rev):
        raise ValueError(f"bad revision: {rev!r}")
    return rev


def _check_ref(ref: str) -> str:
    """Full ref name under refs/, following git's check-ref-format rules."""
    if (
        not isinstance(ref, str)
        or not ref.startswith("refs/")
        or ref.endswith(("/", "."))
        or "//" in ref
        or ".." in ref
        or "@{" in ref
        or _REF_BAD.search(ref)
    ):
        raise ValueError(f"bad ref name: {ref!r}")
    for comp in ref.split("/"):
        if not comp or comp.startswith(".") or comp.endswith(".lock"):
            raise ValueError(f"bad ref name: {ref!r}")
    return ref


def _check_attempt_id(attempt_id: str) -> str:
    if not isinstance(attempt_id, str) or not _ATTEMPT_RE.fullmatch(attempt_id):
        raise ValueError(f"bad attempt id: {attempt_id!r}")
    return attempt_id


def _is_git_component(comp: str) -> bool:
    return comp.casefold() == ".git"


def _tree_path_parts(path: str) -> list[str]:
    """Components of a tree path; refuses anything a valid tree cannot hold."""
    parts = path.split("/")
    for comp in parts:
        if comp in ("", ".", "..") or "\0" in comp or _is_git_component(comp):
            raise SnapshotError(f"unsafe path in tree: {path!r}")
    return parts


# ---------------------------------------------------------------------------
# Runner

_VERSIONS: dict[str, tuple[int, int, int]] = {}
_VERSIONS_LOCK = threading.Lock()
_VERSION_RE = re.compile(rb"git version (\d+)\.(\d+)(?:\.(\d+))?")


def parse_git_version(text: bytes | str) -> tuple[int, int, int] | None:
    raw = text.encode() if isinstance(text, str) else text
    m = _VERSION_RE.search(raw)
    if not m:
        return None
    return int(m.group(1)), int(m.group(2)), int(m.group(3) or 0)


#: Scheme tag of :func:`content_id`: a later change of the normalization gets a new tag,
#: so its ids never equal ids made the old way.
CONTENT_ID_SCHEME = "c1"


def content_id(diff: bytes | str) -> str:
    """Identity of the change a ``Canonical.diff_text`` patch makes (§8.5, §9.1 item 3).

    P1a-DEFAULT (review round 4): verdicts are matched on this, not on ``git patch-id``.
    It is computed here, so it does not depend on the git version (``patch-id
    --verbatim`` exists only from git 2.40 and gives other ids than ``--stable``).
    Every byte of the header, changed and context lines counts, whitespace included.
    Left out is only what depends on the base the change was made from: the ``index``
    lines (blob ids) and the hunk headers (line numbers, function context), so the
    same change made on a main that moved elsewhere, also elsewhere in the same file,
    keeps its id. A binary file counts by its new blob id (its patch data may be a
    delta against the old blob). Empty diff: "".
    """
    data = diff.encode("utf-8", "surrogateescape") if isinstance(diff, str) else diff
    if not data:
        return ""
    h = hashlib.sha256()
    state = ""  # "head": a file's header lines, "hunk": its hunks, "bin": binary patch data
    new_blob = b""
    lines = data.split(b"\n")  # "\n" only: a "\r" is content
    for i, line in enumerate(lines):
        end = b"\n" if i < len(lines) - 1 else b""
        if line.startswith(b"diff --git "):
            state, new_blob = "head", b""
        elif state == "bin":
            continue
        elif state in ("head", "hunk") and line.startswith(b"@@"):
            # Hunk lines start with " ", "+", "-" or "\": "@@" here is always a header.
            state, line = "hunk", b"@@"
        elif state == "head" and line.startswith(b"index "):
            new_blob = line[6:].split(b"..", 1)[-1].split(b" ", 1)[0]
            continue
        elif state == "head" and line.startswith((b"GIT binary patch", b"Binary files ")):
            state, line = "bin", b"binary " + new_blob
        h.update(line + end)
    return f"{CONTENT_ID_SCHEME}:{h.hexdigest()}"


def _kill_group(proc: subprocess.Popen[bytes]) -> None:
    # Every git runs in its own session (start_new_session), so pgid == pid.
    with contextlib.suppress(ProcessLookupError, PermissionError):
        os.killpg(proc.pid, signal.SIGKILL)


def _reap(proc: subprocess.Popen[bytes]) -> tuple[bytes, bytes]:
    try:
        out, err = proc.communicate(timeout=KILL_WAIT)
        return out or b"", err or b""
    except (subprocess.TimeoutExpired, ValueError, OSError):
        with contextlib.suppress(Exception):
            proc.kill()
            proc.wait(timeout=KILL_WAIT)
        return b"", b""


def _identity_env(date: str | None, identity: CommitIdentity = DEFAULT_IDENTITY) -> dict[str, str]:
    env = {
        "GIT_AUTHOR_NAME": identity.name,
        "GIT_AUTHOR_EMAIL": identity.email,
        "GIT_COMMITTER_NAME": identity.name,
        "GIT_COMMITTER_EMAIL": identity.email,
    }
    if date is not None:
        env["GIT_AUTHOR_DATE"] = date
        env["GIT_COMMITTER_DATE"] = date
    return env


class Git:
    """The only way the manager runs git (§7.1).

    ``config_global`` is the manager's git config file (``Paths.git_config``,
    written from ``envbuild.MANAGER_GITCONFIG``); it becomes
    ``GIT_CONFIG_GLOBAL`` so the person's ``~/.gitconfig`` (credential
    helpers, LFS filters, signing) never applies. The environment is built
    from scratch: PATH, ``LC_ALL=C`` and git's own switches. No HOME, no
    SSH_AUTH_SOCK, no GIT_DIR / GIT_INDEX_FILE / GIT_CONFIG_* from the caller.

    ``identity`` is the author and committer of the commits that land on branches
    (``commit_tree``); default :data:`DEFAULT_IDENTITY`. The manager passes the one
    setup stored (``owner_names.load_commit_identity``). P1a-DEFAULT: commits that
    only wrap a tree (``commit_for_tree``, the worker's start commit) keep
    :data:`DEFAULT_IDENTITY`, so the same tree and parent give the same commit even
    after the person's names change (an acceptance pin is compared by commit id).
    """

    def __init__(
        self,
        config_global: Path | str,
        *,
        binary: str | None = None,
        timeout: float = DEFAULT_TIMEOUT,
        path: str | None = None,
        identity: CommitIdentity | None = None,
    ) -> None:
        self.identity = DEFAULT_IDENTITY if identity is None else identity
        self.config_global = Path(config_global).absolute()
        self.path = path or os.environ.get("PATH") or DEFAULT_PATH
        found = binary or shutil.which("git", path=self.path)
        if not found or not os.path.isfile(found):
            raise GitVersionError(
                f"git을 찾을 수 없습니다. git {_fmt_version(MIN_GIT_VERSION)} 이상을 설치하세요."
            )
        self.binary = os.path.abspath(found)
        self.timeout = timeout
        self.version = self._checked_version()

    # -- command building

    def env(
        self, *, index_file: Path | None = None, extra: Mapping[str, str] | None = None
    ) -> dict[str, str]:
        env = {
            "PATH": self.path,
            "LC_ALL": "C",
            "LANG": "C",
            "GIT_CONFIG_GLOBAL": str(self.config_global),
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_ATTR_NOSYSTEM": "1",
            "GIT_TERMINAL_PROMPT": "0",
            "GIT_NO_REPLACE_OBJECTS": "1",
            "GIT_PAGER": "cat",
            # Overrides protocol.<name>.allow in a repository's own config, unlike SAFE_CONFIG,
            # and no read fetches lazily (that runs a file promisor's uploadpack; git >= 2.44).
            "GIT_ALLOW_PROTOCOL": "file",
            "GIT_NO_LAZY_FETCH": "1",
        }
        if index_file is not None:
            env["GIT_INDEX_FILE"] = str(Path(index_file).absolute())
        if extra:
            env.update(extra)
        return env

    def argv(
        self,
        args: Sequence[str],
        *,
        git_dir: Path | None = None,
        work_tree: Path | None = None,
        config: Sequence[str] = (),
    ) -> list[str]:
        argv = [self.binary]
        for kv in (*SAFE_CONFIG, *config):
            argv += ["-c", kv]
        if git_dir is not None:
            argv.append(f"--git-dir={Path(git_dir).absolute()}")
        if work_tree is not None:
            argv.append(f"--work-tree={Path(work_tree).absolute()}")
        argv.extend(args)
        return argv

    def _spawn(
        self, argv: list[str], env: dict[str, str], *, stdin: Any, stderr: Any
    ) -> subprocess.Popen[bytes]:
        try:
            # cwd "/" so a command without --git-dir never discovers a repo
            # from the manager's working directory.
            return subprocess.Popen(
                argv,
                stdin=stdin,
                stdout=subprocess.PIPE,
                stderr=stderr,
                env=env,
                cwd="/",
                start_new_session=True,
                close_fds=True,
            )
        except OSError as e:
            raise GitError(argv, -1, str(e), "spawn failed") from e

    # -- running

    def run(
        self,
        args: Sequence[str],
        *,
        git_dir: Path | None = None,
        work_tree: Path | None = None,
        index_file: Path | None = None,
        input: bytes | None = None,
        ok: Sequence[int] = (0,),
        timeout: float | None = None,
        config: Sequence[str] = (),
        env: Mapping[str, str] | None = None,
    ) -> GitResult:
        argv = self.argv(args, git_dir=git_dir, work_tree=work_tree, config=config)
        full_env = self.env(index_file=index_file, extra=env)
        limit = self.timeout if timeout is None else timeout
        stdin = subprocess.PIPE if input is not None else subprocess.DEVNULL
        proc = self._spawn(argv, full_env, stdin=stdin, stderr=subprocess.PIPE)
        try:
            out, err = proc.communicate(input, timeout=limit)
        except subprocess.TimeoutExpired:
            _kill_group(proc)
            _, err = _reap(proc)
            raise GitTimeout(argv, -9, err, f"timed out after {limit:g}s") from None
        except BaseException:
            _kill_group(proc)
            _reap(proc)
            raise
        if proc.returncode not in ok:
            raise GitError(argv, proc.returncode, err)
        return GitResult(tuple(argv), proc.returncode, out, err)

    @contextlib.contextmanager
    def stream(
        self,
        args: Sequence[str],
        *,
        git_dir: Path | None = None,
        work_tree: Path | None = None,
        index_file: Path | None = None,
        stdin: bool = False,
        timeout: float | None = None,
        partial: bool = False,
        stderr_sink: bytearray | None = None,
        config: Sequence[str] = (),
    ) -> Iterator[subprocess.Popen[bytes]]:
        """Run git with stdout as a stream (archive, cat-file --batch).

        A timer kills the process group at the timeout. ``partial=True``
        means the caller may stop reading early: the process is then killed
        and its exit status ignored. ``stderr_sink`` receives the start of
        stderr after a successful run (warnings).
        """
        argv = self.argv(args, git_dir=git_dir, work_tree=work_tree, config=config)
        limit = self.timeout if timeout is None else timeout
        # P1a-DEFAULT: stderr (it can name an attempt's files) is kept next to the
        # repository (state_root/repos, read-denied to workers, §19.1), not in TMPDIR.
        err_dir = Path(git_dir).absolute().parent if git_dir is not None else None
        err_file = tempfile.TemporaryFile(dir=err_dir)
        try:
            proc = self._spawn(
                argv,
                self.env(index_file=index_file),
                stdin=subprocess.PIPE if stdin else subprocess.DEVNULL,
                stderr=err_file,
            )
            fired = threading.Event()

            def on_timeout() -> None:
                fired.set()
                _kill_group(proc)

            timer = threading.Timer(limit, on_timeout)
            timer.daemon = True
            timer.start()
            clean = False
            try:
                try:
                    yield proc
                    clean = True
                except BaseException as e:
                    if fired.is_set():
                        raise GitTimeout(argv, -9, b"", f"timed out after {limit:g}s") from e
                    raise
                finally:
                    if proc.stdin is not None:
                        with contextlib.suppress(OSError):
                            proc.stdin.close()
                    if not clean or partial:
                        _kill_group(proc)
                    elif proc.stdout is not None:
                        # Let git finish writing (e.g. tar padding) before waiting.
                        with contextlib.suppress(OSError, ValueError):
                            while proc.stdout.read(65536):
                                pass
                    proc.wait()
            finally:
                timer.cancel()
                if proc.stdout is not None:
                    proc.stdout.close()
            if fired.is_set():
                raise GitTimeout(argv, -9, b"", f"timed out after {limit:g}s")
            if not partial and proc.returncode != 0:
                err_file.seek(0)
                raise GitError(argv, proc.returncode, err_file.read())
            if stderr_sink is not None:
                err_file.seek(0)
                stderr_sink.extend(err_file.read(1 << 20))
        finally:
            err_file.close()

    # -- version

    def _checked_version(self) -> tuple[int, int, int]:
        with _VERSIONS_LOCK:
            cached = _VERSIONS.get(self.binary)
        if cached is None:
            res = self.run(["version"], timeout=30, ok=(0,))
            cached = parse_git_version(res.stdout)
            if cached is None:
                raise GitVersionError(
                    f"git 버전을 알 수 없습니다: {res.stdout.decode('utf-8', 'replace').strip()}"
                )
            with _VERSIONS_LOCK:
                _VERSIONS[self.binary] = cached
        if cached < MIN_GIT_VERSION:
            raise GitVersionError(
                f"git {_fmt_version(MIN_GIT_VERSION)} 이상이 필요합니다 (지금 {_fmt_version(cached)}). "
                "새 git을 설치하고 다시 실행하세요."
            )
        return cached

    @property
    def has_merge_base_option(self) -> bool:
        return self.version >= MERGE_BASE_OPTION_VERSION

    # -- repository-independent helpers

    def patch_id(self, diff: bytes | str) -> str:
        """``git patch-id --verbatim`` of a diff (§9.1 item 3): file order and line numbers
        do not count, whitespace does. git before 2.40: ``--stable`` (whitespace ignored).
        Empty diff: "". Verdicts are matched on :func:`content_id`; this id is kept for
        verdict rows made before it (DB schema 1), which have no content id."""
        data = diff.encode("utf-8", "surrogateescape") if isinstance(diff, str) else diff
        mode = "--verbatim" if self.version >= PATCH_ID_VERBATIM_VERSION else "--stable"
        # P1a-DEFAULT: an empty diff has no patch id; "" (falsy) is returned.
        out = self.run(["patch-id", mode], input=data).stdout.split()
        return out[0].decode("ascii") if out else ""

    def ensure_canonical(
        self, source_path: Path | str, canonical_path: Path | str, branch: str = "main"
    ) -> Canonical:
        """Create the manager's bare canonical repository once (§2.1).

        Not ``clone --mirror``: a mirror's fetch rule ``+refs/*:refs/*`` would
        overwrite the local branch with the source's, and push would act like
        ``--mirror``. The repository starts empty (``--template=``: no sample
        hooks), the source's branches are fetched into ``refs/remotes/source/*``
        only, and ``refs/heads/<branch>`` is created from the source branch once.
        Later calls leave an existing ``refs/heads/<branch>`` alone. The source
        repository is only read.
        """
        source = _existing_dir(source_path)
        canon = Path(canonical_path).absolute()
        _check_ref(f"refs/heads/{branch}")
        if _is_within(canon, source) or _is_within(source, canon):
            raise ValueError("canonical repository must be outside the source repository")
        if not canon.exists():
            if not canon.parent.is_dir():
                raise ValueError(f"parent directory missing: {canon.parent}")
            self.run(["init", "-q", "--bare", "--template=", f"--initial-branch={branch}", str(canon)])
            os.chmod(canon, 0o700)
            # P1a-DEFAULT: reflog for refs/heads and refs/remotes, to recover main (§2.1).
            self.run(["config", "core.logAllRefUpdates", "true"], git_dir=canon)
        else:
            bare = self.run(["rev-parse", "--is-bare-repository"], git_dir=canon).stdout.strip()
            if bare != b"true":
                raise GitError(["git", "rev-parse"], 0, b"", f"not a bare repository: {canon}")
        repo = Canonical(self, canon)
        head = f"refs/heads/{branch}"
        if repo.ref_value(head) is None:
            repo.sync_source(source)
            src = repo.ref_value(f"{SOURCE_PREFIX}{branch}")
            if src is None:
                raise GitError(["git", "fetch"], 0, b"", f"source has no branch {branch!r}")
            repo.update_ref_cas(head, src, None)
        return repo


def _fmt_version(v: tuple[int, ...]) -> str:
    return ".".join(str(x) for x in v)


def _existing_dir(path: Path | str) -> Path:
    p = Path(path).absolute()
    if not p.is_dir():
        raise ValueError(f"not a directory: {p}")
    return p


def _is_within(child: Path, parent: Path) -> bool:
    try:
        Path(os.path.realpath(child)).relative_to(os.path.realpath(parent))
        return True
    except ValueError:
        return False


# ---------------------------------------------------------------------------
# Repository lock (§2.1)


def lock_path_for(canonical_path: Path | str) -> Path:
    p = Path(canonical_path).absolute()
    return p.with_name(p.name + ".lock")


@contextlib.contextmanager
def repo_lock(
    canonical_path: Path | str,
    *,
    timeout: float = DEFAULT_LOCK_TIMEOUT,
    poll: float = 0.05,
    clock: Callable[[], float] = time.monotonic,
    sleep: Callable[[float], None] = time.sleep,
) -> Iterator[None]:
    """Hold the per-repository lock: ``flock`` on ``<canonical>.lock`` (§2.1).

    Serializes collector snapshots, bundle fetches, R0 archives and merge
    commits on one canonical repository, across threads and processes (each
    call opens its own file description). Not re-entrant: a nested call in the
    same thread waits for itself and times out.
    """
    path = lock_path_for(canonical_path)
    fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | getattr(os, "O_CLOEXEC", 0), 0o600)
    try:
        start = clock()
        while True:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                if clock() - start >= timeout:
                    raise RepoLockTimeout(f"repository lock busy: {path}") from None
                sleep(poll)
        try:
            yield
        finally:
            fcntl.flock(fd, fcntl.LOCK_UN)
    finally:
        os.close(fd)


# ---------------------------------------------------------------------------
# Safe writing into an empty directory


def _prepare_empty_dir(dest: Path, mode: int = 0o755) -> Path:
    dest = Path(dest).absolute()
    try:
        st = os.lstat(dest)
    except FileNotFoundError:
        os.mkdir(dest, mode)
        os.chmod(dest, mode)
        return dest
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
        raise SnapshotError(f"destination is not a directory: {dest}")
    with os.scandir(dest) as it:
        if any(True for _ in it):
            raise SnapshotError(f"destination is not empty: {dest}")
    return dest


class _DirWriter:
    """Create files, dirs and symlinks under a root without following symlinks.

    Directories are entered with ``O_NOFOLLOW|O_DIRECTORY`` relative to the
    parent's fd, files are created with ``O_EXCL|O_NOFOLLOW``. Only the chain
    of fds for the current directory stays open.
    """

    def __init__(self, root: Path, dir_mode: int = 0o755):
        self.root_fd = os.open(root, _O_DIR)
        self.dir_mode = dir_mode
        self.stack: list[tuple[str, int]] = []

    def close(self) -> None:
        for _, fd in self.stack:
            os.close(fd)
        self.stack.clear()
        os.close(self.root_fd)

    def __enter__(self) -> _DirWriter:
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def _enter(self, parts: Sequence[str]) -> int:
        keep = 0
        while keep < len(self.stack) and keep < len(parts) and self.stack[keep][0] == parts[keep]:
            keep += 1
        for _, fd in self.stack[keep:]:
            os.close(fd)
        del self.stack[keep:]
        fd = self.stack[-1][1] if self.stack else self.root_fd
        for comp in parts[keep:]:
            created = False
            try:
                os.mkdir(comp, 0o700, dir_fd=fd)
                created = True
            except FileExistsError:
                pass
            nfd = os.open(comp, _O_DIR, dir_fd=fd)
            if created:
                os.fchmod(nfd, self.dir_mode)
            self.stack.append((comp, nfd))
            fd = nfd
        return fd

    def mkdir(self, parts: Sequence[str]) -> None:
        self._enter(parts)

    def create(self, parts: Sequence[str], mode: int) -> int:
        parent = self._enter(parts[:-1])
        flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | getattr(os, "O_CLOEXEC", 0)
        fd = os.open(parts[-1], flags, 0o600, dir_fd=parent)
        os.fchmod(fd, mode)
        return fd

    def symlink(self, parts: Sequence[str], target: bytes) -> None:
        parent = self._enter(parts[:-1])
        os.symlink(target, os.fsencode(parts[-1]), dir_fd=parent)


class _BlobHasher:
    """Git object id of a blob, computed while streaming its content."""

    def __init__(self, object_format: str, size: int):
        self.h = hashlib.new(object_format)
        self.h.update(b"blob %d\0" % size)

    def update(self, data: bytes) -> None:
        self.h.update(data)

    def hexdigest(self) -> str:
        return self.h.hexdigest()


def _tar_parts(name: str) -> list[str]:
    if name.startswith("/"):
        raise SnapshotError(f"absolute name in archive: {name!r}")
    parts = [c for c in name.split("/") if c not in ("", ".")]
    if ".." in parts:
        raise SnapshotError(f"'..' in archive name: {name!r}")
    for comp in parts:
        if "\0" in comp or _is_git_component(comp):
            raise SnapshotError(f"unsafe name in archive: {name!r}")
    return parts


def safe_extract_tar(
    fileobj: IO[bytes],
    dest: Path | str,
    *,
    expected: Mapping[str, str] | None = None,
    object_format: str = "sha1",
) -> SnapshotResult:
    """Extract a tar stream into an empty ``dest`` for an R0 snapshot (§7.1).

    Regular files become 0644, directories 0755. Symlinks, hardlinks, devices
    and fifos are skipped. Absolute names and ``..`` raise ``SnapshotError``
    before anything is written for that member. With ``expected`` (path ->
    blob id), every file written must have exactly that content.
    """
    root = _prepare_empty_dir(Path(dest))
    written: list[str] = []
    skipped: list[str] = []
    with _DirWriter(root) as writer, tarfile.open(fileobj=fileobj, mode="r|") as tf:
        for member in tf:
            parts = _tar_parts(member.name)
            if not parts:
                continue
            path = "/".join(parts)
            if member.isdir():
                writer.mkdir(parts)
                continue
            if not member.isreg():
                skipped.append(path)
                continue
            try:
                fd = writer.create(parts, 0o644)
            except FileExistsError as e:
                raise SnapshotError(f"duplicate name in archive: {path!r}") from e
            except OSError as e:
                raise SnapshotError(f"cannot write {path!r}: {e}") from e
            hasher = _BlobHasher(object_format, member.size)
            src = tf.extractfile(member)
            try:
                with os.fdopen(fd, "wb") as out:
                    while src is not None and (chunk := src.read(65536)):
                        hasher.update(chunk)
                        out.write(chunk)
            finally:
                if src is not None:
                    src.close()
            if expected is not None and expected.get(path) != hasher.hexdigest():
                raise SnapshotError(f"archive does not match the tree at {path!r}")
            written.append(path)
    return SnapshotResult(tuple(written), tuple(skipped))


# ---------------------------------------------------------------------------
# cat-file helpers


class _CatFile:
    """Interactive ``cat-file --batch`` / ``--batch-check`` (one process)."""

    def __init__(self, proc: subprocess.Popen[bytes], argv: Sequence[str]):
        self.proc = proc
        self.argv = argv

    def _ask(self, oid: str) -> tuple[str, int] | None:
        _check_oid(oid)
        assert self.proc.stdin is not None and self.proc.stdout is not None
        self.proc.stdin.write(oid.encode("ascii") + b"\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        if not line.endswith(b"\n"):
            raise GitError(self.argv, -1, b"", "cat-file ended early")
        parts = line.split()
        if len(parts) == 2 and parts[1] == b"missing":
            return None
        if len(parts) != 3:
            raise GitError(self.argv, -1, line, "unexpected cat-file output")
        return parts[1].decode("ascii"), int(parts[2])

    def exists(self, oid: str) -> bool:
        return self._ask(oid) is not None

    def chunks(self, oid: str) -> Iterator[bytes]:
        got = self._ask(oid)
        if got is None:
            raise GitError(self.argv, -1, b"", f"object missing: {oid}")
        assert self.proc.stdout is not None
        left = got[1]
        while left:
            chunk = self.proc.stdout.read(min(left, 1 << 20))
            if not chunk:
                raise GitError(self.argv, -1, b"", "cat-file ended early")
            left -= len(chunk)
            yield chunk
        if self.proc.stdout.read(1) != b"\n":
            raise GitError(self.argv, -1, b"", "cat-file framing error")

    def read(self, oid: str) -> bytes:
        return b"".join(self.chunks(oid))


# ---------------------------------------------------------------------------
# Work tree reading (collector, §7.1 R1)


_O_FILE = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | getattr(os, "O_CLOEXEC", 0)
#: A directory on the way that is gone or no longer a directory (a file, or a
#: symlink: ``O_NOFOLLOW`` gives ELOOP or ENOTDIR): the path is not in the tree.
_GONE_ERRNOS = frozenset({errno.ENOENT, errno.ENOTDIR, errno.ELOOP})


class _TypeChanged(Exception):
    """The entry changed type between ``lstat`` and ``open`` (a race with the worker)."""


def _unreadable(path: str, e: OSError) -> CollectError:
    cls = WorkTreeRefused if e.errno == errno.EACCES else CollectError
    return cls(f"cannot read {path} in the work tree: {e.strerror or e}")


@contextlib.contextmanager
def _parent_dir(root_fd: int, path: str) -> Iterator[int | None]:
    """fd of the directory holding ``path``; None when a directory on the way
    is gone. Each is opened with ``O_NOFOLLOW``, so a symlinked directory is
    never entered. Any other error (EACCES, ...) raises CollectError."""
    opened: list[int] = []
    fd = root_fd
    try:
        for comp in path.split("/")[:-1]:
            try:
                fd = os.open(comp, _O_DIR, dir_fd=fd)
            except OSError as e:
                if e.errno in _GONE_ERRNOS:
                    fd = -1
                    break
                raise _unreadable(path, e) from e
            opened.append(fd)
        yield None if fd < 0 else fd
    finally:
        for o in opened:
            os.close(o)


def _read_worktree_entry(root_fd: int, path: str, max_bytes: int) -> tuple[str, bytes] | None:
    """(mode, content) of one path, or None when it is not a file or symlink.

    Every directory on the way is opened with ``O_NOFOLLOW``, so a symlinked
    directory is never entered; a symlink is stored as its target bytes.
    Only a path that is gone reads as None (a deletion). A path that cannot
    be read (EACCES, ...) raises CollectError: collecting it as deleted would
    lose the work when the worktree is removed.
    """
    with _parent_dir(root_fd, path) as fd:
        if fd is None:
            return None
        name = path.rsplit("/", 1)[-1]
        for _ in range(TYPE_CHANGE_TRIES):
            try:
                return _read_leaf(fd, name, path, max_bytes)
            except _TypeChanged:
                continue
    raise CollectError(f"{path} kept changing type while it was read")


def _read_leaf(dir_fd: int, name: str, path: str, max_bytes: int) -> tuple[str, bytes] | None:
    try:
        st = os.stat(name, dir_fd=dir_fd, follow_symlinks=False)
    except FileNotFoundError:
        return None
    except OSError as e:
        raise _unreadable(path, e) from e
    if stat.S_ISLNK(st.st_mode):
        try:
            return SYMLINK_MODE, os.readlink(os.fsencode(name), dir_fd=dir_fd)
        except FileNotFoundError:
            return None
        except OSError as e:
            if e.errno == errno.EINVAL:  # no longer a symlink
                raise _TypeChanged from e
            raise _unreadable(path, e) from e
    if not stat.S_ISREG(st.st_mode):
        return None
    try:
        ffd = os.open(name, _O_FILE, dir_fd=dir_fd)
    except FileNotFoundError:
        return None
    except OSError as e:
        if e.errno == errno.ELOOP:  # replaced by a symlink meanwhile
            raise _TypeChanged from e
        raise _unreadable(path, e) from e
    try:
        fst = os.fstat(ffd)
        if not stat.S_ISREG(fst.st_mode):
            raise _TypeChanged
        if fst.st_size > max_bytes:
            raise WorkTreeRefused(f"file too large to collect: {path} ({fst.st_size} bytes)")
        chunks: list[bytes] = []
        total = 0
        while chunk := os.read(ffd, 1 << 20):
            total += len(chunk)
            if total > max_bytes:
                raise WorkTreeRefused(f"file too large to collect: {path}")
            chunks.append(chunk)
    except OSError as e:
        raise _unreadable(path, e) from e
    finally:
        os.close(ffd)
    mode = EXEC_MODE if fst.st_mode & stat.S_IXUSR else FILE_MODE
    return mode, b"".join(chunks)


def _blocking_ignore_file(root_fd: int, tracked: Iterable[str]) -> str | None:
    """A ``.gitignore`` in a directory of the start tree that is a FIFO,
    socket or device: git opens it to list untracked files, and a FIFO blocks
    until a writer appears. New directories are not looked at (no walk of
    the whole tree); ``LIST_TIMEOUT`` bounds what is missed here."""
    dirs: set[str] = {""}
    for p in tracked:
        d = p.rpartition("/")[0]
        while d not in dirs:
            dirs.add(d)
            d = d.rpartition("/")[0]
    for d in sorted(dirs):
        path = f"{d}/.gitignore" if d else ".gitignore"
        try:
            with _parent_dir(root_fd, path) as fd:
                if fd is None:
                    continue
                st = os.stat(".gitignore", dir_fd=fd, follow_symlinks=False)
        except (OSError, CollectError):
            continue  # gone or unreadable: listing reports an unreadable directory
        if not (stat.S_ISREG(st.st_mode) or stat.S_ISDIR(st.st_mode) or stat.S_ISLNK(st.st_mode)):
            return path
    return None


def _under_any(path: str, dirs: Iterable[str]) -> bool:
    return any(path.startswith(d + "/") for d in dirs)


def _link_into(root: Path, path: str, target: bytes, dirs: Sequence[Path]) -> bool:
    """The symlink ``path`` of the work tree ``root`` (target ``target``) points into one of
    ``dirs`` and not into ``root``: as written (lexically) or as the file system resolves
    it now. Both sides are compared as given and resolved (/var and /private/var)."""
    if not dirs:
        return False
    joined = os.path.join(root, os.path.dirname(path), os.fsdecode(target))
    roots = {os.path.abspath(root), os.path.realpath(root)}
    guarded = {d for g in dirs for d in (os.path.abspath(g), os.path.realpath(g))}

    def inside(p: str, base: str) -> bool:
        return p == base or p.startswith(base.rstrip(os.sep) + os.sep)

    for where in {os.path.normpath(joined), os.path.realpath(joined)}:
        if any(inside(where, r) for r in roots):
            continue
        if any(inside(where, g) for g in guarded):
            return True
    return False


def _kept_without_collisions(
    kept: Mapping[str, TreeEntry], entries: Mapping[str, TreeEntry]
) -> dict[str, TreeEntry]:
    """The hidden entries ``collect_tree`` keeps, less those the collected ``entries``
    collide with: a path that is a folder of a collected path (the worker made a folder
    there) or lies under a collected file, symlink or gitlink (one where its folder was).
    Git cannot write a tree with both; the worker's own files win."""
    if not kept:
        return {}
    folders = {p[:i] for p in entries for i, c in enumerate(p) if c == "/"}
    out: dict[str, TreeEntry] = {}
    for path, e in kept.items():
        above = [path[:i] for i, c in enumerate(path) if c == "/"]
        if path in entries or path in folders or any(a in entries for a in above):
            continue
        out[path] = e
    return out


def _open_dir(root_fd: int, path: str) -> int | None:
    """A new fd of directory ``path`` under ``root_fd`` ("" is the root itself), each
    component opened with ``O_NOFOLLOW``; None when it cannot be opened."""
    fd = os.dup(root_fd)
    for comp in path.split("/") if path else ():
        try:
            nxt = os.open(comp, _O_DIR, dir_fd=fd)
        except OSError:
            os.close(fd)
            return None
        os.close(fd)
        fd = nxt
    return fd


def _path_bytes(root_fd: int, path: str, budget: list[int]) -> int:
    """Bytes of the regular files at ``path`` (a file, or everything under a directory;
    no link is followed) while ``budget[0]`` entries are left. What cannot be read
    counts 0: the number is a fact for the handoff, not a limit (DN-22)."""
    total = 0
    todo = [path.rstrip("/")]
    while todo and budget[0] > 0:
        rel = todo.pop()
        parent, _, leaf = rel.rpartition("/")
        pfd = _open_dir(root_fd, parent)
        if pfd is None:
            continue
        try:
            st = os.stat(leaf, dir_fd=pfd, follow_symlinks=False)
            budget[0] -= 1
            if stat.S_ISREG(st.st_mode):
                total += st.st_size
            elif stat.S_ISDIR(st.st_mode):
                dfd = os.open(leaf, _O_DIR, dir_fd=pfd)
                try:
                    names = os.listdir(dfd)
                finally:
                    os.close(dfd)
                todo += [f"{rel}/{n}" for n in names[: max(0, budget[0])]]
        except OSError:
            continue
        finally:
            os.close(pfd)
    return total


def _glob_root(glob: str) -> str | None:
    """The literal start of a repo-relative glob for ``check-ignore``: ``src/gen/`` (a
    directory) for ``src/gen/**`` or ``src/gen/*.py``, the path itself for a literal
    glob (one file), None when the first segment has a wildcard (``**/*.py``)."""
    if glob.endswith("/"):
        glob += "**"
    parts = glob.split("/")
    lit: list[str] = []
    for part in parts:
        if any(ch in part for ch in "*?["):
            break
        lit.append(part)
    if not lit:
        return None
    return "/".join(lit) if len(lit) == len(parts) else "/".join(lit) + "/"


#: Prefix of ``Canonical._temp_index`` dirs; the full prefix adds the pid and
#: ``_PROCESS_TOKEN`` of the process that made the dir. P1a-DEFAULT: a dir whose
#: maker is gone is removed by the next ``_temp_index`` (``_sweep_temp_indexes``).
TEMP_INDEX_PREFIX = "orch-idx-"
#: Tells this process from an earlier one that had the same pid.
_PROCESS_TOKEN = os.urandom(4).hex()
_TEMP_INDEX_RE = re.compile(re.escape(TEMP_INDEX_PREFIX) + r"([1-9][0-9]{0,8})-([0-9a-f]{8})-[^/]*")


def _temp_index_prefix() -> str:
    return f"{TEMP_INDEX_PREFIX}{os.getpid()}-{_PROCESS_TOKEN}-"


def _pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except OSError:
        return True  # EPERM: it exists, under another user
    return True


def _sweep_temp_indexes(parent: Path) -> None:
    """Remove the temporary index dirs a killed process left in ``parent``.

    A SIGKILL (or OOM kill, power loss) inside ``_temp_index`` skips its
    cleanup, and nothing else ever removes the dir. A dir is removed only when
    the process named in it is gone: its pid is not running, or it is this
    process's pid with another token (the pid was reused). A dir of any
    running process, this one included, is kept, so this is safe while other
    threads or processes collect.
    """
    try:
        names = os.listdir(parent)
    except OSError:
        return
    me = os.getpid()
    for name in names:
        m = _TEMP_INDEX_RE.fullmatch(name)
        if m is None:
            continue
        pid, token = int(m[1]), m[2]
        if (pid == me and token == _PROCESS_TOKEN) or (pid != me and _pid_alive(pid)):
            continue
        path = parent / name
        with contextlib.suppress(OSError):
            if stat.S_ISDIR(os.lstat(path).st_mode):
                shutil.rmtree(path)


# ---------------------------------------------------------------------------
# Canonical repository


class Canonical:
    """Plumbing on one manager-owned bare repository (§2.1)."""

    def __init__(self, git: Git, path: Path | str):
        self.git = git
        self.path = Path(path).absolute()

    def __repr__(self) -> str:
        return f"Canonical({str(self.path)!r})"

    def run(self, args: Sequence[str], **kw: Any) -> GitResult:
        return self.git.run(args, git_dir=self.path, **kw)

    def lock(self, timeout: float = DEFAULT_LOCK_TIMEOUT) -> contextlib.AbstractContextManager[None]:
        return repo_lock(self.path, timeout=timeout)

    @functools.cached_property
    def object_format(self) -> str:
        out = self.run(["rev-parse", "--show-object-format"]).stdout.strip().decode("ascii")
        if out not in ("sha1", "sha256"):
            raise GitError(["git", "rev-parse"], 0, b"", f"unknown object format {out!r}")
        return out

    @property
    def zero_oid(self) -> str:
        return "0" * (40 if self.object_format == "sha1" else 64)

    def blob_id(self, data: bytes) -> str:
        h = _BlobHasher(self.object_format, len(data))
        h.update(data)
        return h.hexdigest()

    @contextlib.contextmanager
    def _cat_file(self, *, check: bool = False, timeout: float = SLOW_TIMEOUT) -> Iterator[_CatFile]:
        args = ["cat-file", "--batch-check" if check else "--batch"]
        with self.git.stream(args, git_dir=self.path, stdin=True, timeout=timeout) as proc:
            yield _CatFile(proc, args)

    @contextlib.contextmanager
    def _temp_index(self) -> Iterator[Path]:
        # P1a-DEFAULT: temporary indexes (paths and blob ids of an attempt's work)
        # live in a private mkdtemp dir next to the canonical repository
        # (state_root/repos, 0700 and read-denied to workers, §19.1), never inside
        # it and never in the shared TMPDIR another attempt's worker can read.
        # The name carries this process (pid and token), so the dir a killed
        # process left is swept by the next one (T18).
        _sweep_temp_indexes(self.path.parent)
        with tempfile.TemporaryDirectory(prefix=_temp_index_prefix(), dir=self.path.parent) as d:
            yield Path(d) / "index"

    @contextlib.contextmanager
    def _blob_writer(self) -> Iterator[Callable[[bytes], None]]:
        """Store blobs through one ``git fast-import``.

        Content goes straight into this repository's object store (under the
        state root, §19.1), compressed: no plain copy in a temporary
        directory, which a worker could read or which sparse files could make
        huge. ``write_tree`` later checks that every blob it names exists.

        A CollectError from the body (the work tree is refused after some
        blobs went in) still ends the import with ``done``, so those blobs
        are stored and the next pass reuses them. Killing fast-import would
        leave an ``objects/pack/tmp_pack_*`` with them on every failed pass.
        Any other error (git failed, timeout, broken pipe) kills it.
        """
        args = ["fast-import", "--quiet", "--done"]
        refused: CollectError | None = None
        with self.git.stream(
            args,
            git_dir=self.path,
            stdin=True,
            timeout=SLOW_TIMEOUT,
            config=(f"fastimport.unpackLimit={FAST_IMPORT_UNPACK_LIMIT}",),
        ) as proc:
            pipe = proc.stdin
            assert pipe is not None

            def write(data: bytes) -> None:
                pipe.write(b"blob\ndata %d\n" % len(data))
                pipe.write(data)
                pipe.write(b"\n")

            try:
                yield write
            except CollectError as e:
                # Raised between blobs (never inside write), so the stream is whole.
                refused = e
            pipe.write(b"done\n")
        if refused is not None:
            raise refused

    # -- objects and refs

    def rev_parse(self, rev: str) -> str:
        res = self.run(["rev-parse", "--verify", "--quiet", _check_rev(rev)], ok=(0, 1, 128))
        if res.returncode != 0:
            raise GitError(res.argv, res.returncode, res.stderr, f"unknown revision {rev!r}")
        return res.stdout.strip().decode("ascii")

    def ref_value(self, ref: str) -> str | None:
        res = self.run(["rev-parse", "--verify", "--quiet", _check_ref(ref)], ok=(0, 1, 128))
        return res.stdout.strip().decode("ascii") if res.returncode == 0 else None

    def tree_of(self, rev: str) -> str:
        """Tree id of a commit (or the tree itself)."""
        return self.rev_parse(f"{_check_rev(rev)}^{{tree}}")

    def has_object(self, oid: str) -> bool:
        return self.run(["cat-file", "-e", _check_oid(oid)], ok=(0, 1, 128)).returncode == 0

    def commit_tree(
        self,
        tree: str,
        parents: Sequence[str] = (),
        message: str = "orch commit",
        *,
        date: str | None = None,
        identity: CommitIdentity | None = None,
    ) -> str:
        """``commit-tree`` as ``identity`` (default: the Git's identity); ``date`` like
        "1700000000 +0000"."""
        args = ["commit-tree", "--no-gpg-sign", _check_rev(tree)]
        for p in parents:
            args += ["-p", _check_rev(p)]
        msg = message if message.endswith("\n") else message + "\n"
        who = self.git.identity if identity is None else identity
        out = self.run(args, input=msg.encode("utf-8"), env=_identity_env(date, who)).stdout
        return out.strip().decode("ascii")

    def commit_for_tree(self, tree: str, parent: str | None) -> str:
        """Deterministic commit wrapping a tree, so trees can go to merge-tree.

        Fixed date and :data:`DEFAULT_IDENTITY` (see ``Git``)."""
        tree = self.tree_of(tree)
        parents = [self.rev_parse(f"{_check_rev(parent)}^{{commit}}")] if parent else []
        msg = f"orch: tree {tree}"
        return self.commit_tree(tree, parents, msg, date=FIXED_DATE, identity=DEFAULT_IDENTITY)

    def set_ref(self, ref: str, new: str) -> None:
        self.run(["update-ref", "--no-deref", "-m", "orch", _check_ref(ref), _check_oid(new)])

    def update_ref_cas(self, ref: str, new: str, expected_old: str | None) -> bool:
        """Compare-and-swap a ref (§2.1, §9.1 item 4).

        ``expected_old=None`` means the ref must not exist yet. Returns False
        when the ref's current value is not ``expected_old``; raises
        ``GitError`` for any other failure (e.g. ``new`` is not an object).
        """
        _check_ref(ref)
        _check_oid(new)
        old_arg = _check_oid(expected_old) if expected_old is not None else ""
        res = self.run(["update-ref", "--no-deref", "-m", "orch", ref, new, old_arg], ok=(0, 1, 128))
        if res.returncode == 0:
            return True
        if self.ref_value(ref) != expected_old:
            return False
        raise GitError(res.argv, res.returncode, res.stderr, "update-ref failed")

    def delete_ref(self, ref: str, expected_old: str | None = None) -> bool:
        """Delete a ref; with ``expected_old``, only if it still has that value."""
        args = ["update-ref", "--no-deref", "-d", _check_ref(ref)]
        if expected_old is not None:
            args.append(_check_oid(expected_old))
        res = self.run(args, ok=(0, 1, 128))
        if res.returncode == 0:
            return True
        current = self.ref_value(ref)
        if expected_old is not None and current != expected_old:
            return False
        raise GitError(res.argv, res.returncode, res.stderr, "delete ref failed")

    def drop_wip_refs(self, attempt_ids: Iterable[str]) -> int:
        """Delete ``refs/orch/wip/<attempt>`` of finished work (§17.3 "스냅샷 ref를 정리한다").

        For attempts whose card merged: their snapshots are no longer read. One
        ``update-ref --stdin`` transaction; absent refs are skipped. Caller holds the
        lock. Returns how many refs were deleted.
        """
        refs = [WIP_PREFIX + _check_attempt_id(a) for a in attempt_ids]
        present = self.list_refs(WIP_PREFIX.rstrip("/")) if refs else {}
        gone = [r for r in refs if r in present]
        if not gone:
            return 0
        data = "".join(f"delete {r} {present[r]}\n" for r in gone).encode("ascii")
        self.run(["update-ref", "--no-deref", "--stdin"], input=data)
        return len(gone)

    def reclaim(self, keep: Iterable[str] = (), *, expire: str = "1.hour.ago") -> None:
        """Pack loose objects and delete unreachable ones older than ``expire`` (§17.3 disk floor).

        ``git repack -d`` then ``git prune --expire <expire> <keep>...``. Objects reachable
        from a ref or from one of ``keep`` (commits or trees the manager's DB still names:
        attempt start/result trees of unfinished cards, judge targets, queued candidates)
        are kept; ``expire`` spares objects a worker thread wrote but has not recorded yet.
        Caller holds the lock. P1a-DEFAULT: never run by itself; the disk-floor action calls it.
        """
        heads = [_check_oid(k) for k in dict.fromkeys(keep)]
        if not re.fullmatch(r"[0-9A-Za-z.:_-]+", expire):
            raise ValueError(f"bad expire value: {expire!r}")
        self.run(["repack", "-d", "-q"], timeout=SLOW_TIMEOUT)
        self.run(["prune", f"--expire={expire}", "--", *heads], timeout=SLOW_TIMEOUT)

    def list_refs(self, prefix: str = "refs/") -> dict[str, str]:
        """{refname: object id} for refs equal to or under ``prefix``."""
        prefix = prefix.rstrip("/")
        if prefix != "refs":
            _check_ref(prefix)
        out = self.run(["for-each-ref", "--format=%(objectname) %(refname)", prefix]).stdout
        refs: dict[str, str] = {}
        for line in out.decode("utf-8", "surrogateescape").splitlines():
            oid, _, name = line.partition(" ")
            if name == prefix or name.startswith(prefix + "/"):
                refs[name] = oid
        return refs

    # -- trees

    def ls_tree(self, tree: str) -> dict[str, TreeEntry]:
        """Every leaf (blob, symlink, gitlink) of a tree, recursively, in tree order."""
        out = self.run(["ls-tree", "-r", "-z", "--full-tree", _check_rev(tree)]).stdout
        entries: dict[str, TreeEntry] = {}
        for rec in out.split(b"\0"):
            if not rec:
                continue
            meta, _, raw_path = rec.partition(b"\t")
            mode, typ, oid = meta.decode("ascii").split(" ")
            entries[os.fsdecode(raw_path)] = TreeEntry(mode, typ, oid)
        return entries

    def write_tree(self, entries: Mapping[str, TreeEntry]) -> str:
        """Write a tree from leaf entries with a temporary index (§2.1)."""
        with self._temp_index() as index:
            if entries:
                data = b"".join(
                    f"{e.mode} {e.type} {e.oid}\t".encode("ascii") + os.fsencode(p) + b"\0"
                    for p, e in entries.items()
                )
                res = self.run(["update-index", "-z", "--index-info"], index_file=index, input=data)
                if b"Ignoring path" in res.stderr:
                    raise GitError(res.argv, 0, res.stderr, "git refused a path")
                listed = self.run(["ls-files", "-z"], index_file=index).stdout.count(b"\0")
                if listed != len(entries):
                    raise GitError(res.argv, 0, res.stderr, f"index has {listed} of {len(entries)} entries")
            return self.run(["write-tree"], index_file=index).stdout.strip().decode("ascii")

    def overlay(self, base_tree: str, source_tree: str, globs: Iterable[str]) -> str:
        """``base_tree`` with every path matching ``globs`` taken from ``source_tree``.

        Matching paths absent from ``source_tree`` are removed. Used for the
        build start tree (base + acceptance tests, §3.1) and to drop excluded
        paths from diffs. A base entry that would collide with a taken path
        (file vs directory) gives way to it.
        """
        globs = tuple(globs)
        if not globs:
            return self.tree_of(base_tree)
        base = self.ls_tree(base_tree)
        src = self.ls_tree(source_tree)
        taken = {p: e for p, e in src.items() if matches_any(p, globs)}
        taken_dirs = {p.rsplit("/", i)[0] for p in taken for i in range(1, p.count("/") + 1)}
        result: dict[str, TreeEntry] = {}
        for p, e in base.items():
            if matches_any(p, globs) or p in taken_dirs:
                continue
            parts = p.split("/")
            if any("/".join(parts[:i]) in taken for i in range(1, len(parts))):
                continue
            result[p] = e
        result.update(taken)
        return self.write_tree(result)

    # -- R1 work directory (§7.1)

    def materialize(
        self,
        tree: str,
        dest: Path | str,
        *,
        branch: str = "main",
        hide: Callable[[str], bool] | None = None,
    ) -> str:
        """Write the files of ``tree`` into an empty ``dest`` and give it its own ``.git``.

        Files are written byte for byte from the blobs (no smudge or eol
        conversion, so collection sees unchanged files as unchanged).
        Symlinks are created as symlinks; gitlinks become empty directories.
        The new ``.git`` gets a copy of the tree's objects through a pack
        (no alternates, no hardlinks) and one commit of exactly that tree by
        the manager identity, checked out on ``branch``. Nothing in it is ever
        read back (§7.1). Returns that commit id.

        ``hide``: tree paths left out, of the files and of that commit (so ``git
        status`` shows nothing missing): the workspace rule files a CLI would put into
        the model (``base.workspace_rule_hider``, §7.2, §9.3). Collect with the same
        predicate as ``keep_hidden`` so they are not read as deleted.
        """
        # P1a-DEFAULT: the worker's branch is "main"; gitlinks become empty dirs.
        tree = self.tree_of(tree)
        _check_ref(f"refs/heads/{branch}")
        root = _prepare_empty_dir(Path(dest))
        entries = self.ls_tree(tree)
        if hide is not None:
            shown = {p: e for p, e in entries.items() if not hide(p)}
            if len(shown) != len(entries):
                entries, tree = shown, self.write_tree(shown)
        with _DirWriter(root) as writer, self._cat_file() as cat:
            for path, e in entries.items():
                parts = _tree_path_parts(path)
                if e.mode == GITLINK_MODE:
                    writer.mkdir(parts)
                elif e.mode == SYMLINK_MODE:
                    writer.symlink(parts, cat.read(e.oid))
                else:
                    fd = writer.create(parts, 0o755 if e.mode == EXEC_MODE else 0o644)
                    with os.fdopen(fd, "wb") as out:
                        for chunk in cat.chunks(e.oid):
                            out.write(chunk)
        g = self.git
        g.run(["init", "-q", "--template=", f"--initial-branch={branch}", str(root)])
        worker_git = root / ".git"
        objects = self.run(["rev-list", "--objects", tree], timeout=SLOW_TIMEOUT).stdout
        pack = self.run(["pack-objects", "--stdout", "-q"], input=objects, timeout=SLOW_TIMEOUT).stdout
        g.run(["index-pack", "--stdin"], git_dir=worker_git, input=pack, timeout=SLOW_TIMEOUT)
        commit = (
            g.run(
                ["commit-tree", "--no-gpg-sign", tree],
                git_dir=worker_git,
                input=b"orch: start tree\n",
                env=_identity_env(FIXED_DATE),
            )
            .stdout.strip()
            .decode("ascii")
        )
        g.run(["update-ref", f"refs/heads/{branch}", commit, ""], git_dir=worker_git)
        g.run(["read-tree", commit], git_dir=worker_git, work_tree=root)
        g.run(["update-index", "-q", "--refresh"], git_dir=worker_git, work_tree=root, ok=(0, 1))
        return commit

    # -- collection (§7.1 R1, §7.3)

    def _untracked(self, workdir: Path, base_tree: str | None, limit: int) -> set[str]:
        """Untracked, not ignored paths, as ``git add -A`` would see them,
        less ``UNTRACKED_EXCLUDES`` (Python bytecode in ``__pycache__``).

        ``ls-files --others`` only lists names (it reads directories and
        .gitignore files, runs no filter or hook). It never enters a ``.git``
        directory, and the workdir's ``.git`` is not used as a git dir.
        The list is read as it comes and refused past ``limit`` names or
        ``MAX_LIST_BYTES``, so a huge tree cannot fill the manager's memory.
        A directory git cannot open is refused, not skipped: its files would
        silently be missing from the snapshot.
        """
        names: set[str] = set()
        warnings = bytearray()
        with self._temp_index() as index:
            if base_tree:
                self.run(["read-tree", base_tree], index_file=index)
            try:
                with self.git.stream(
                    [
                        "ls-files",
                        "-z",
                        "--others",
                        "--exclude-standard",
                        *(f"--exclude={p}" for p in UNTRACKED_EXCLUDES),
                    ],
                    git_dir=self.path,
                    work_tree=workdir,
                    index_file=index,
                    timeout=LIST_TIMEOUT,
                    stderr_sink=warnings,
                ) as proc:
                    assert proc.stdout is not None
                    size, rest = 0, b""
                    while chunk := proc.stdout.read(1 << 16):
                        size += len(chunk)
                        if size > MAX_LIST_BYTES:
                            raise WorkTreeRefused(f"untracked file list longer than {MAX_LIST_BYTES} bytes")
                        *done, rest = (rest + chunk).split(b"\0")
                        names.update(os.fsdecode(p) for p in done if p)
                        if len(names) > limit:
                            raise WorkTreeRefused(f"too many files to collect: over {limit} untracked")
                    if rest:
                        names.add(os.fsdecode(rest))
            except GitTimeout as e:
                raise CollectError(
                    f"listing untracked files took over {LIST_TIMEOUT:g}s"
                    " (a FIFO named .gitignore, or HEAD in a nested .git, blocks git)"
                ) from e
        for line in bytes(warnings).splitlines():
            if b"could not open directory" in line:
                # Permission denied is the tree itself; anything else may be a race.
                cls = WorkTreeRefused if line.endswith(b"Permission denied") else CollectError
                raise cls(f"cannot list the work tree: {line.decode('utf-8', 'replace')}")
        return names

    def collect_tree(
        self,
        workdir: Path | str,
        *,
        base_tree: str | None = None,
        max_file_bytes: int = DEFAULT_MAX_FILE_BYTES,
        max_files: int = DEFAULT_MAX_FILES,
        max_new_bytes: int = DEFAULT_MAX_NEW_BYTES,
        max_read_bytes: int = DEFAULT_MAX_READ_BYTES,
        keep_hidden: Callable[[str], bool] | None = None,
        hidden_tree: str | None = None,
        refuse_links_into: Sequence[Path] = (),
    ) -> str:
        """Tree of the files in ``workdir``, read by the manager (§7.1 R1).

        Never uses the workdir's ``.git`` or its commits: paths are the
        tracked paths of ``base_tree`` (the attempt's start tree) plus
        untracked, non-ignored files; content is read in Python without
        following symlinks and stored raw (no clean filter, no eol
        conversion). Symlinks are stored as symlinks (mode 120000).
        Any ``.git`` path component (any case) is skipped; gitlinks of the
        base tree are kept as they are and nothing under them is read.
        Ignored files that are not tracked are left out, as with ``git add -A``,
        and so is untracked ``__pycache__`` bytecode (``UNTRACKED_EXCLUDES``).
        Nested repositories (``sub/`` with its own .git) are not collected.
        New blobs are written once each, straight into the object store
        (``_blob_writer``), at most ``max_new_bytes`` per collection; blobs
        written before a refusal stay stored. At most ``max_read_bytes`` of
        new or changed content (a path whose blob differs from the start
        tree's) are read in all. A file or directory that cannot be read raises
        CollectError (never collected as a deletion); WorkTreeRefused when
        the tree itself is the cause.

        ``keep_hidden``: the ``hide`` of ``materialize``. A path it matches in
        ``hidden_tree`` (the tree ``workdir`` was materialized from: a resumed attempt's
        seed, the stopped attempt's snapshot; default ``base_tree``) that is missing from
        ``workdir`` keeps that tree's entry: it was never there for the worker, so it is
        neither a deletion nor a revert of the seed. One the worker wrote is read as
        usual (a change to a protected path, §9.3). A kept entry the worker's own files
        collide with (a file or symlink where its folder was, a folder in its place) is
        dropped, so the tree can be written.

        ``refuse_links_into``: dirs the worker's file tools may not read (``Launch.link_guard``).
        A new or changed symlink whose target lies in one of them, and not in ``workdir``
        itself, refuses the tree (WorkTreeRefused): merged, it would hand the login or a
        secret to whoever later reads that path through the link.
        """
        # P1a-DEFAULT: untracked ignored files and nested repositories are not
        # collected; gitlinks are carried over from the base, so a worker cannot
        # move a submodule pointer.
        root = Path(workdir).absolute()
        try:
            # The root itself must be a real directory, not a symlink.
            root_fd = os.open(root, _O_DIR)
        except OSError as e:
            raise CollectError(f"cannot open work tree: {e}") from e
        try:
            base = self.tree_of(base_tree) if base_tree else None
            tracked = self.ls_tree(base) if base else {}
            hidden: dict[str, TreeEntry] = {}
            if keep_hidden is not None:
                src = self.ls_tree(self.tree_of(hidden_tree)) if hidden_tree else tracked
                hidden = {p: e for p, e in src.items() if e.mode != GITLINK_MODE and keep_hidden(p)}
            gitlinks = {p: e for p, e in tracked.items() if e.mode == GITLINK_MODE}
            candidates = {p for p, e in tracked.items() if e.mode != GITLINK_MODE} | set(hidden)
            if len(candidates) > max_files:
                raise WorkTreeRefused(f"too many files to collect: {len(candidates)} > {max_files}")
            fifo = _blocking_ignore_file(root_fd, candidates)
            if fifo is not None:
                raise WorkTreeRefused(f"{fifo} is not a regular file (git would block reading it)")
            candidates |= self._untracked(root, base, max_files - len(candidates))
            entries: dict[str, TreeEntry] = dict(gitlinks)
            kept: dict[str, TreeEntry] = {}
            queued: set[str] = set()
            new_bytes = read_bytes = 0
            with contextlib.ExitStack() as stack:
                check = stack.enter_context(self._cat_file(check=True))
                write_blob: Callable[[bytes], None] | None = None
                for path in sorted(candidates):
                    parts = path.split("/")
                    if path.endswith("/") or any(c in ("", ".", "..") or _is_git_component(c) for c in parts):
                        continue
                    if _under_any(path, gitlinks):
                        continue
                    got = _read_worktree_entry(root_fd, path, max_file_bytes)
                    if got is None:
                        if path in hidden:
                            kept[path] = hidden[path]
                        continue
                    mode, data = got
                    oid = self.blob_id(data)
                    start_entry = tracked.get(path)
                    if start_entry is None or start_entry.oid != oid:
                        # Only what the worker wrote counts: unchanged start-tree
                        # files are bounded by the start tree (T13).
                        if mode == SYMLINK_MODE and _link_into(root, path, data, refuse_links_into):
                            raise WorkTreeRefused(f"symlink {path} points into a dir workers may not read")
                        read_bytes += len(data)
                        if read_bytes > max_read_bytes:
                            raise WorkTreeRefused(
                                f"new or changed files to collect are over {max_read_bytes} bytes"
                            )
                    # The running fast-import is not visible to `check`: `queued` keeps
                    # identical content (copies, hard links) from being written twice.
                    if oid not in queued and not check.exists(oid):
                        new_bytes += len(data)
                        if new_bytes > max_new_bytes:
                            raise WorkTreeRefused(f"new content to collect is over {max_new_bytes} bytes")
                        if write_blob is None:
                            write_blob = stack.enter_context(self._blob_writer())
                        write_blob(data)
                        queued.add(oid)
                    entries[path] = TreeEntry(mode, "blob", oid)
        finally:
            os.close(root_fd)
        entries.update(_kept_without_collisions(kept, entries))
        return self.write_tree(entries)

    def uncollected(
        self,
        workdir: Path | str,
        *,
        base_tree: str,
        keep: Callable[[str], bool] | None = None,
        max_paths: int = UNCOLLECTED_MAX_PATHS,
    ) -> Uncollected:
        """What ``collect_tree`` leaves out of ``workdir`` (DN-22): untracked ignored files
        and directories (``dir/``, not entered) and nested repositories (``dir/``), as
        listed with ``base_tree`` as the tracked set. Tool caches
        (``UNCOLLECTED_SKIP_DIRS``) are left out; ``keep`` (a path, ``dir/`` for a
        directory) narrows the rest, e.g. to the card's ``owns_paths``. Reads names and
        sizes only, never contents."""
        root = Path(workdir).absolute()
        found: set[str] = set()
        with self._temp_index() as index:
            self.run(["read-tree", _check_rev(base_tree)], index_file=index)
            # Ignored paths (a whole ignored directory as one "dir/"), then the untracked
            # listing, where a nested repository is the one "dir/" entry git gives.
            for extra, dirs_only in ((("--ignored", "--directory"), False), ((), True)):
                out = self.run(
                    ["ls-files", "-z", "--others", "--exclude-standard", *extra],
                    work_tree=root,
                    index_file=index,
                    timeout=LIST_TIMEOUT,
                ).stdout
                for raw in out.split(b"\0"):
                    path = os.fsdecode(raw)
                    if not path or (dirs_only and not path.endswith("/")):
                        continue
                    comps = path.rstrip("/").split("/")
                    if any(c in UNCOLLECTED_SKIP_DIRS or _is_git_component(c) for c in comps):
                        continue
                    if keep is None or keep(path):
                        found.add(path)
        paths = sorted(found)
        size = 0
        try:
            root_fd = os.open(root, _O_DIR)
        except OSError:
            root_fd = -1
        if root_fd >= 0:
            budget = [UNCOLLECTED_WALK_MAX]
            try:
                for p in paths:
                    if budget[0] <= 0:
                        break
                    size += _path_bytes(root_fd, p, budget)
            finally:
                os.close(root_fd)
        return Uncollected(paths=tuple(paths[:max_paths]), more=max(0, len(paths) - max_paths), bytes=size)

    def wholly_ignored(self, tree: str, globs: Sequence[str]) -> list[str]:
        """The ``globs`` (a card's ``owns_paths``) under which a snapshot can never collect
        a file (DN-22): the glob's literal root (``src/gen/`` of ``src/gen/**``) is ignored
        by ``tree``'s .gitignore files or this repository's ``info/exclude`` (what
        collection reads) and ``tree`` tracks nothing there. A glob without a literal
        root (``**/*.py``) never is. P1a-DEFAULT: a tree with more than
        IGNORE_CHECK_MAX_FILES .gitignore files is not checked (empty list)."""
        roots = {g: r for g in globs if (r := _glob_root(g)) is not None}
        if not roots:
            return []
        entries = self.ls_tree(tree)

        def tracked(root: str) -> bool:
            return any(p.startswith(root) for p in entries) if root.endswith("/") else root in entries

        roots = {g: r for g, r in roots.items() if not tracked(r)}
        # A symlinked .gitignore is not read by git (nor written here).
        ignores = [
            p
            for p, e in entries.items()
            if p.rsplit("/", 1)[-1] == ".gitignore" and e.mode in (FILE_MODE, EXEC_MODE)
        ]
        if not roots or len(ignores) > IGNORE_CHECK_MAX_FILES:
            return []
        with self._temp_index() as index:
            # check-ignore reads .gitignore files from a work tree: only they are written.
            wt = index.parent / "wt"
            wt.mkdir(mode=0o700)
            with self._cat_file() as cat:
                for p in ignores:
                    parts = _tree_path_parts(p)
                    d = wt.joinpath(*parts[:-1])
                    d.mkdir(parents=True, exist_ok=True)
                    (d / parts[-1]).write_bytes(cat.read(entries[p].oid))
            res = self.run(
                ["check-ignore", "--no-index", "--stdin", "-z"],
                work_tree=wt,
                input=b"".join(os.fsencode(r) + b"\0" for r in dict.fromkeys(roots.values())),
                ok=(0, 1),
            )
        hit = {os.fsdecode(x) for x in res.stdout.split(b"\0") if x}
        return [g for g, r in roots.items() if r in hit]

    def snapshot_wip(
        self,
        workdir: Path | str,
        attempt_id: str,
        base_commit: str,
        *,
        start_tree: str | None = None,
        tree: str | None = None,
    ) -> WipSnapshot:
        """Collector snapshot to ``refs/orch/wip/<attempt>`` (§7.3).

        Each snapshot is one commit whose parent is ``base_commit`` (not a
        chain). ``start_tree`` (default: the base commit's tree) is the tree
        the worker started from, used as the tracked set. When the tree has
        not changed since the last snapshot the ref is left as it is.

        ``tree``: the work tree already collected (``collect_tree`` with the
        same start tree), so a caller can read a large work tree *before* it
        takes the repository lock and hold the lock only for the commit and
        the ref (object writes need no lock; gc.auto is off and ``reclaim``
        keeps recent objects).
        """
        # P1a-DEFAULT: snapshots are not chained; every one has base_commit as parent.
        ref = WIP_PREFIX + _check_attempt_id(attempt_id)
        base = self.rev_parse(f"{_check_rev(base_commit)}^{{commit}}")
        start = self.tree_of(start_tree) if start_tree else self.tree_of(base)
        if tree is None:
            tree = self.collect_tree(workdir, base_tree=start)
        else:
            tree = self.tree_of(tree)
        prev = self.ref_value(ref)
        prev_tree = self.tree_of(prev) if prev else None
        if prev is not None and prev_tree == tree:
            return WipSnapshot(prev, tree, False)
        changed = tree != (prev_tree if prev is not None else start)
        commit = self.commit_tree(tree, [base], f"orch: wip {attempt_id}")
        if not self.update_ref_cas(ref, commit, prev):
            raise GitError(
                ["git", "update-ref", ref], 0, b"", "wip ref moved during snapshot (lock not held?)"
            )
        return WipSnapshot(commit, tree, changed)

    # -- diffs (§3.1, §8.1, §9.1)

    def _diff_pair(self, tree_a: str, tree_b: str, exclude_globs: Iterable[str]) -> tuple[str, str]:
        a = self.tree_of(tree_a)
        b = self.tree_of(tree_b)
        exclude = tuple(exclude_globs)
        if exclude:
            # Excluded paths are made identical on both sides.
            b = self.overlay(b, a, exclude)
        return a, b

    def changes(self, tree_a: str, tree_b: str, exclude_globs: Iterable[str] = ()) -> list[Change]:
        a, b = self._diff_pair(tree_a, tree_b, exclude_globs)
        out = self.run(["diff-tree", "-r", "-z", "--raw", "--no-renames", "--no-abbrev", a, b]).stdout
        toks = out.split(b"\0")
        zero = self.zero_oid
        result: list[Change] = []
        i = 0
        while i + 1 < len(toks):
            meta = toks[i]
            if not meta.startswith(b":"):
                i += 1
                continue
            old_mode, new_mode, old_oid, new_oid, status = meta[1:].decode("ascii").split(" ")
            path = os.fsdecode(toks[i + 1])
            i += 2
            status = status[:1]
            link = new_mode == SYMLINK_MODE if status != "D" else old_mode == SYMLINK_MODE
            result.append(
                Change(
                    path=path,
                    status=status,
                    old_mode=old_mode,
                    new_mode=new_mode,
                    old_blob=None if old_oid == zero else old_oid,
                    new_blob=None if new_oid == zero else new_oid,
                    is_symlink=link,
                )
            )
        return result

    def diff_text(self, tree_a: str, tree_b: str, exclude_globs: Iterable[str] = ()) -> bytes:
        """Full patch from ``tree_a`` to ``tree_b`` as bytes (binary-safe).

        ``--binary --full-index``, no external diff driver, no textconv, no
        renames, fixed prefixes and context, so the same change always gives
        the same text and ``patch_id``.
        """
        a, b = self._diff_pair(tree_a, tree_b, exclude_globs)
        args = [
            "diff-tree", "-r", "-p", "--binary", "--full-index", "--no-ext-diff", "--no-textconv",
            "--no-renames", "--no-color", "--src-prefix=a/", "--dst-prefix=b/", "-U3", a, b,
        ]  # fmt: skip
        return self.run(args, timeout=SLOW_TIMEOUT).stdout

    def patch_id(self, diff: bytes | str) -> str:
        return self.git.patch_id(diff)

    def numstat(self, tree_a: str, tree_b: str, exclude_globs: Iterable[str] = ()) -> list[NumStat]:
        a, b = self._diff_pair(tree_a, tree_b, exclude_globs)
        out = self.run(["diff-tree", "-r", "-z", "--numstat", "--no-renames", "--no-ext-diff", a, b]).stdout
        result: list[NumStat] = []
        for rec in out.split(b"\0"):
            if not rec:
                continue
            added, deleted, path = rec.split(b"\t", 2)
            result.append(
                NumStat(
                    path=os.fsdecode(path),
                    added=None if added == b"-" else int(added),
                    deleted=None if deleted == b"-" else int(deleted),
                )
            )
        return result

    def blob_text(self, blob: str, limit: int = DEFAULT_TEXT_LIMIT) -> BlobText:
        _check_oid(blob)
        size = int(self.run(["cat-file", "-s", blob]).stdout.strip())
        with self.git.stream(["cat-file", "blob", blob], git_dir=self.path, partial=True) as proc:
            assert proc.stdout is not None
            data = proc.stdout.read(limit)
        return BlobText(
            text=data.decode("utf-8", "replace"),
            truncated=size > limit,
            binary=b"\0" in data[:8000],
            size=size,
        )

    def file_hashes(self, tree: str, globs: Iterable[str]) -> dict[str, str]:
        """{path: sha256 of content} for blobs matching ``globs`` (§3.1 acceptance pin).

        A symlink's content is its target; gitlinks are left out.
        """
        # P1a-DEFAULT: the file mode is not part of the hash.
        globs = tuple(globs)
        wanted = {p: e for p, e in self.ls_tree(tree).items() if e.type == "blob" and matches_any(p, globs)}
        hashes: dict[str, str] = {}
        with self._cat_file() as cat:
            for p, e in wanted.items():
                h = hashlib.sha256()
                for chunk in cat.chunks(e.oid):
                    h.update(chunk)
                hashes[p] = h.hexdigest()
        return hashes

    # -- merge (§9.1)

    def merge_trees(self, base_commit: str, ours_commit: str, theirs_commit: str) -> MergeResult:
        """Three-way merge without a work tree: ``merge-tree --write-tree``.

        Takes commits; wrap trees with ``commit_for_tree`` first. git >= 2.40
        gets ``--merge-base``; older git uses the computed merge base and
        raises ``GitError`` when it is not ``base_commit``.
        """
        base = self.rev_parse(f"{_check_rev(base_commit)}^{{commit}}")
        ours = self.rev_parse(f"{_check_rev(ours_commit)}^{{commit}}")
        theirs = self.rev_parse(f"{_check_rev(theirs_commit)}^{{commit}}")
        args = ["merge-tree", "--write-tree", "-z", "--name-only", "--no-messages"]
        if self.git.has_merge_base_option:
            args.append(f"--merge-base={base}")
        else:
            found = self.run(["merge-base", "--all", ours, theirs], ok=(0, 1)).stdout.split()
            if [f.decode("ascii") for f in found] != [base]:
                raise GitError(["git", *args], 0, b"", "computed merge base differs; git >= 2.40 needed")
        res = self.run([*args, ours, theirs], ok=(0, 1))
        toks = res.stdout.split(b"\0")
        tree = toks[0].decode("ascii").strip()
        if res.returncode == 0:
            return MergeResult(tree, ())
        names: list[str] = []
        for t in toks[1:]:
            if not t:
                break
            name = os.fsdecode(t)
            if name not in names:
                names.append(name)
        return MergeResult(None, tuple(names) or ("?",))

    # -- R0 snapshot (§7.1)

    def archive_snapshot(
        self, tree_or_commit: str, dest: Path | str, *, hide: Callable[[str], bool] | None = None
    ) -> SnapshotResult:
        """Read-only snapshot for R0 roles: ``git archive`` extracted safely (§7.1 R0).

        Symlinks (and hardlinks, devices, fifos) are not extracted; files are
        0644 and directories 0755. ``git archive`` honours ``export-ignore``
        and ``export-subst`` from in-tree ``.gitattributes``, which would let a
        worker hide a file from the judge; so the tree is archived without its
        ``.gitattributes`` files, those are written from their blobs, and every
        file is checked against its blob id. Any mismatch raises.

        ``hide``: tree paths left out, as in ``materialize`` (workspace rule files the
        judge's CLI would put into the model, §7.2, §9.3).
        """
        tree = self.tree_of(tree_or_commit)
        entries = self.ls_tree(tree)
        if hide is not None:
            shown = {p: e for p, e in entries.items() if not hide(p)}
            if len(shown) != len(entries):
                entries, tree = shown, self.write_tree(shown)
        expected = {p: e.oid for p, e in entries.items() if e.type == "blob" and e.mode != SYMLINK_MODE}
        is_attr = {p for p in entries if p.rsplit("/", 1)[-1] == ".gitattributes"}
        archived = tree
        if is_attr:
            archived = self.write_tree({p: e for p, e in entries.items() if p not in is_attr})
        root = Path(dest).absolute()
        with self.git.stream(
            ["archive", "--format=tar", archived], git_dir=self.path, timeout=SLOW_TIMEOUT
        ) as proc:
            assert proc.stdout is not None
            result = safe_extract_tar(
                proc.stdout, root, expected={p: o for p, o in expected.items() if p not in is_attr},
                object_format=self.object_format,
            )  # fmt: skip
        written = list(result.files)
        attr_files = [p for p in is_attr if p in expected]
        if attr_files:
            with _DirWriter(root) as writer, self._cat_file() as cat:
                for p in attr_files:
                    fd = writer.create(_tree_path_parts(p), 0o644)
                    with os.fdopen(fd, "wb") as out:
                        out.write(cat.read(expected[p]))
                    written.append(p)
        missing = set(expected) - set(written)
        if missing:
            raise SnapshotError(f"archive is missing {len(missing)} file(s), e.g. {sorted(missing)[0]!r}")
        skipped = [p for p, e in entries.items() if e.mode == SYMLINK_MODE]
        return SnapshotResult(tuple(written), tuple(sorted(set(skipped) | set(result.skipped))))

    # -- bundles (§7.1 R2)

    def create_bundle(self, revs: Sequence[str], path: Path | str, *, basis: Sequence[str] = ()) -> Path:
        """``git bundle create`` of refs or commits; ``basis`` commits are left out.

        A bundle needs ref names: a commit id is bundled through a temporary
        ``refs/orch/bundle/<id>`` ref (the name the receiver sees), deleted
        afterwards. Call under ``repo_lock``.
        """
        out = Path(path).absolute()
        names: list[str] = []
        temp: list[str] = []
        try:
            for rev in revs:
                if rev.startswith("refs/"):
                    _check_ref(rev)
                    if self.ref_value(rev) is None:
                        raise GitError(["git", "bundle"], 0, b"", f"no such ref {rev}")
                    names.append(rev)
                else:
                    oid = self.rev_parse(f"{_check_oid(rev)}^{{commit}}")
                    ref = BUNDLE_TMP_PREFIX + oid
                    self.set_ref(ref, oid)
                    temp.append(ref)
                    names.append(ref)
            excl = [f"^{self.rev_parse(f'{_check_rev(b)}^{{commit}}')}" for b in basis]
            self.run(["bundle", "create", "-q", str(out), *names, *excl], timeout=SLOW_TIMEOUT)
        finally:
            for ref in temp:
                with contextlib.suppress(GitError):
                    self.delete_ref(ref)
        return out

    def verify_bundle(self, path: Path | str) -> dict[str, str]:
        """Check a bundle against this repository; return its heads {ref: id}."""
        p = _regular_file(path)
        self.run(["bundle", "verify", "-q", str(p)], timeout=SLOW_TIMEOUT)
        out = self.run(["bundle", "list-heads", str(p)]).stdout
        heads: dict[str, str] = {}
        for line in out.decode("utf-8", "surrogateescape").splitlines():
            oid, _, ref = line.partition(" ")
            heads[ref] = oid
        return heads

    def fetch_bundle(self, path: Path | str, refspec_map: Mapping[str, str]) -> dict[str, str]:
        """Fetch bundle refs into ``refs/orch/import/*`` only (§7.1 R2).

        ``refspec_map`` maps a ref in the bundle to a local ref, which must be
        under ``refs/orch/import/``. Objects are checked (transfer.fsckObjects).
        Returns {local ref: id}. Call under ``repo_lock``.
        """
        p = _regular_file(path)
        specs: list[str] = []
        for src, dst in refspec_map.items():
            if not _check_ref(dst).startswith(IMPORT_PREFIX):
                raise ValueError(f"bundle refs may only land under {IMPORT_PREFIX}: {dst}")
            if src != "HEAD":
                _check_ref(src)
            specs.append(f"+{src}:{dst}")
        if not specs:
            raise ValueError("no refs to fetch")
        self.run(
            ["fetch", "-q", "--no-tags", "--no-write-fetch-head", "--no-recurse-submodules", str(p), *specs],
            config=("transfer.fsckObjects=true",),
            timeout=SLOW_TIMEOUT,
        )
        got = {dst: self.ref_value(dst) for dst in refspec_map.values()}
        return {k: v for k, v in got.items() if v is not None}

    def sync_source(self, source_path: Path | str) -> dict[str, str]:
        """Fetch the person's branches into ``refs/remotes/source/*`` only (§2.1).

        Never writes to the source repository and never touches
        ``refs/heads/*`` here.
        """
        # P1a-DEFAULT: tags are not imported.
        src = _existing_dir(source_path)
        self.run(
            ["fetch", "-q", "--no-tags", "--no-write-fetch-head", "--prune", "--no-recurse-submodules",
             str(src), f"+refs/heads/*:{SOURCE_PREFIX}*"],
            timeout=SLOW_TIMEOUT,
        )  # fmt: skip
        return self.list_refs(SOURCE_PREFIX)

    # -- integrity (§7.1)

    _INTEGRITY_FILES = (
        "config",
        "config.worktree",
        "HEAD",
        "commondir",
        "info/attributes",
        "info/exclude",
        "info/grafts",
        "objects/info/alternates",
        "objects/info/http-alternates",
    )
    _INTEGRITY_DIRS = ("hooks", "worktrees")

    def integrity_baseline(self) -> dict[str, Any]:
        """JSON-able fingerprint of what could make git run or read foreign things.

        Config, hooks, attributes, alternates, worktrees, commondir and the set
        of ref namespaces. Take it right after ``ensure_canonical`` and store it.
        """
        base: dict[str, Any] = {n: _file_fingerprint(self.path / n) for n in self._INTEGRITY_FILES}
        base.update({n: _dir_fingerprint(self.path / n) for n in self._INTEGRITY_DIRS})
        base["ref_namespaces"] = sorted(self._ref_namespaces())
        return base

    def check_integrity(self, baseline: Mapping[str, Any]) -> list[str]:
        """Problems compared to ``baseline``; empty when intact (§7.1, §6.4).

        P1a-DEFAULT: problems are short English codes ("config: changed",
        "hooks: added pre-commit", "refs: unexpected namespace refs/replace")
        for logs; the caller words the Korean message for the person.
        """
        now = self.integrity_baseline()
        problems: list[str] = []
        for key in (*self._INTEGRITY_FILES, *self._INTEGRITY_DIRS):
            was, cur = baseline.get(key), now[key]
            if was == cur:
                continue
            if was is None:
                problems.append(f"{key}: added")
            elif cur is None:
                problems.append(f"{key}: removed")
            elif isinstance(was, dict) and isinstance(cur, dict):
                for name in sorted(set(was) | set(cur)):
                    if name not in was:
                        problems.append(f"{key}: added {name}")
                    elif name not in cur:
                        problems.append(f"{key}: removed {name}")
                    elif was[name] != cur[name]:
                        problems.append(f"{key}: changed {name}")
            else:
                problems.append(f"{key}: changed")
        allowed = set(baseline.get("ref_namespaces", ())) | MANAGED_REF_NAMESPACES
        for ns in now["ref_namespaces"]:
            if ns not in allowed:
                problems.append(f"refs: unexpected namespace {ns}")
        return problems

    def _ref_namespaces(self) -> set[str]:
        out = self.run(["for-each-ref", "--format=%(refname)"]).stdout
        return {"/".join(r.split("/")[:2]) for r in out.decode("utf-8", "surrogateescape").splitlines() if r}


def _regular_file(path: Path | str) -> Path:
    p = Path(path).absolute()
    try:
        st = os.lstat(p)
    except OSError as e:
        raise ValueError(f"not a file: {p}") from e
    if not stat.S_ISREG(st.st_mode):
        raise ValueError(f"not a regular file: {p}")
    return p


def _file_fingerprint(path: Path) -> str | None:
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        return None
    if stat.S_ISLNK(st.st_mode):
        return "symlink:" + os.readlink(path)
    if stat.S_ISDIR(st.st_mode):
        return "dir"
    if not stat.S_ISREG(st.st_mode):
        return f"type:{stat.S_IFMT(st.st_mode):o}"
    return "sha256:" + hashlib.sha256(path.read_bytes()).hexdigest()


def _dir_fingerprint(path: Path) -> dict[str, str] | None:
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        return None
    if not stat.S_ISDIR(st.st_mode):
        return {".": _file_fingerprint(path) or "missing"}
    out: dict[str, str] = {}
    for dirpath, dirnames, filenames in os.walk(path, followlinks=False):
        for name in [*dirnames, *filenames]:
            full = Path(dirpath) / name
            out[str(full.relative_to(path))] = _file_fingerprint(full) or "missing"
    return out
