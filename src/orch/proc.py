"""Worker process control: spawn, supervise, stop (DESIGN §1.5, §2.1, §7.2, §7.3).

Every worker runs in its own session and process group, so the manager can
stop the CLI and everything it started with one ``killpg``. Stopping follows
§7.3: SIGINT to the leader (lets the CLI end its turn, §1.5), then SIGTERM to
the group, then SIGKILL to the group, then SIGKILL to any member left behind.

Limits (pgid-based control): a process that calls ``setsid`` leaves the group
and is not reached here; Linux workers also get a cgroup (§7.3, §17). Signals
the manager ignores (SIG_IGN) are inherited by workers across exec.
P0-CONFIRM: whether claude and agy start tool commands inside the worker's
process group or detach them (a detached tool escapes ``killpg``).
"""

from __future__ import annotations

import contextlib
import os
import queue
import secrets
import shutil
import signal
import stat
import subprocess
import threading
import time
import warnings
from collections.abc import Callable, Iterable, Iterator
from dataclasses import dataclass, field
from enum import StrEnum
from pathlib import Path

from orch import homelock, settings_watch
from orch import problem_codes as pc
from orch.adapters.base import Launch, WorkerAdapter
from orch.types import Error, ErrorKind, Event, Init, Problem, ToolUse

#: Default size of the stderr tail kept in memory per worker.
STDERR_TAIL_BYTES = 256 * 1024
#: After the leader exits, how long to wait for stdout EOF before cleaning up
#: the group (a leftover member may hold the pipe open).
POST_EXIT_EOF_WAIT = 1.0
#: After the group is gone, how long to drain stdout lines still queued.
DRAIN_TIMEOUT = 2.0
#: How long to wait after SIGKILL for the leader to die and the group to empty.
KILL_WAIT = 5.0
#: Upper bound on one wait in the supervision loop, so leader exit is noticed.
_POLL = 0.2


class StopReason(StrEnum):
    """Why ``run`` did not let the worker finish on its own."""

    LAUNCH_FILES = "launch_files"  # not spawned
    PRECHECK = "precheck"  # not spawned
    SPAWN_FAILED = "spawn_failed"  # not spawned
    INIT_CHECK = "init_check"  # init event failed the adapter check (§7.2)
    INIT_TIMEOUT = "init_timeout"
    MAX_TOOL_CALLS = "max_tool_calls"  # the manager's own turn cap (§7.2)
    DEADLINE = "deadline"  # wall-clock limit (§1.5, §7.3)
    EXTERNAL = "external"  # the caller asked to stop: orch stop, shedding (§11.2, §17.5)
    WATCHDOG = "watchdog"  # a fixed watchdog rule the caller evaluates (§7.3, §10)
    #: The CLI asked for a login on stderr (agy with a home that is not logged in, §6.3):
    #: stopped at once instead of waiting on its OAuth prompt; classified auth_invalid.
    LOGIN_REQUIRED = "login_required"


class StopRequest:
    """A one-shot stop request with a reason, set from any thread (``run(stop_event=...)``).

    The first request wins; later ones are ignored. ``run`` also accepts a plain
    ``threading.Event``, read as ``StopReason.EXTERNAL``.
    """

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._event = threading.Event()
        self.reason: StopReason | None = None
        self.detail = ""
        #: Skip the SIGINT step: the group gets SIGTERM at once (§6.4 "즉시" for a leak).
        self.immediate = False

    def request(
        self, reason: StopReason = StopReason.EXTERNAL, detail: str = "", *, immediate: bool = False
    ) -> bool:
        """Ask for a stop. False when a stop was already requested."""
        with self._lock:
            if self._event.is_set():
                return False
            self.reason, self.detail, self.immediate = StopReason(reason), detail, immediate
            self._event.set()
            return True

    def is_set(self) -> bool:
        return self._event.is_set()

    def wait(self, timeout: float | None = None) -> bool:
        return self._event.wait(timeout)


class UnsafePathError(Exception):
    """A launch file path is relative, inside the workdir, or crosses a symlink."""


# --------------------------------------------------------------------------
# Launch files


def write_launch_files(launch: Launch) -> list[Path]:
    """Write ``launch.files``: new parent dirs 0700, files 0600 (§7.2).

    Refuses relative paths, paths inside ``launch.cwd`` (the worker could edit
    them), and symlinks anywhere on the path except root-owned system links
    such as macOS ``/tmp`` and ``/var``. Directories are walked with
    ``O_NOFOLLOW`` and the file is created with ``O_EXCL|O_NOFOLLOW`` under a
    temporary name, then renamed into place.
    """
    cwd = os.fspath(launch.cwd)
    bases = {Path(os.path.abspath(cwd)), Path(os.path.realpath(cwd))}
    written: list[Path] = []
    for raw_path, content in launch.files.items():
        path = Path(raw_path)
        if not path.is_absolute() or ".." in path.parts:
            raise UnsafePathError(f"launch file path must be absolute and normalized: {path}")
        for candidate in (Path(os.path.abspath(path)), Path(os.path.realpath(path))):
            if any(candidate == b or candidate.is_relative_to(b) for b in bases):
                raise UnsafePathError(f"launch file inside the worker cwd: {path}")
        _write_private(path, content.encode("utf-8"))
        written.append(path)
    return written


def _open_private_dir(directory: Path) -> int:
    """Open ``directory`` without following user symlinks; create parts 0700."""
    fd = os.open("/", os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC)
    try:
        walked = Path("/")
        for name in directory.parts[1:]:
            walked = walked / name
            created = False
            try:
                st = os.stat(name, dir_fd=fd, follow_symlinks=False)
            except FileNotFoundError:
                os.mkdir(name, 0o700, dir_fd=fd)
                created = True
                st = os.stat(name, dir_fd=fd, follow_symlinks=False)
            if stat.S_ISLNK(st.st_mode):
                if st.st_uid != 0:
                    raise UnsafePathError(f"symlink in launch file path: {walked}")
                flags = os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC  # trusted system link
            elif stat.S_ISDIR(st.st_mode):
                flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
            else:
                raise UnsafePathError(f"not a directory: {walked}")
            nfd = os.open(name, flags, dir_fd=fd)
            os.close(fd)
            fd = nfd
            if created:
                os.fchmod(fd, 0o700)  # umask may have removed bits; never adds
        return fd
    except BaseException:
        os.close(fd)
        raise


def _write_private(path: Path, data: bytes) -> None:
    dir_fd = _open_private_dir(path.parent)
    try:
        try:
            st = os.stat(path.name, dir_fd=dir_fd, follow_symlinks=False)
        except FileNotFoundError:
            st = None
        if st is not None and not stat.S_ISREG(st.st_mode):
            raise UnsafePathError(f"refusing to replace a non-regular file or symlink: {path}")
        tmp = f".{path.name}.{secrets.token_hex(6)}.tmp"
        flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC
        fd = os.open(tmp, flags, 0o600, dir_fd=dir_fd)
        try:
            os.fchmod(fd, 0o600)
            view = memoryview(data)
            while view:
                view = view[os.write(fd, view) :]
        finally:
            os.close(fd)
        try:
            # POSIX rename replaces the target entry atomically and never follows it.
            os.rename(tmp, path.name, src_dir_fd=dir_fd, dst_dir_fd=dir_fd)
        except BaseException:
            os.unlink(tmp, dir_fd=dir_fd)
            raise
    finally:
        os.close(dir_fd)


# --------------------------------------------------------------------------
# Spawn

_EOF = object()
_CLOSE = object()


class Running:
    """A spawned worker: leader process, its group, and pipe reader threads."""

    def __init__(self, popen: subprocess.Popen[bytes], stderr_tail_bytes: int) -> None:
        self.popen = popen
        self.pid: int = popen.pid
        #: start_new_session=True runs setsid() before exec, so pgid == pid.
        self.pgid: int = popen.pid
        self.started_at = time.monotonic()
        self._lines: queue.Queue[object] = queue.Queue()
        self._eof = False
        self._tail_limit = max(0, stderr_tail_bytes)
        self._tail = bytearray()
        self._tail_lock = threading.Lock()
        self.stderr_bytes_total = 0
        #: First error from writing stdin (e.g. BrokenPipeError), if any.
        self.stdin_error: OSError | None = None
        self._stdin_q: queue.Queue[object] | None = None
        self._threads = [
            threading.Thread(target=self._read_stdout, name=f"proc-{self.pid}-out", daemon=True),
            threading.Thread(target=self._read_stderr, name=f"proc-{self.pid}-err", daemon=True),
        ]
        if popen.stdin is not None:
            self._stdin_q = queue.Queue()
            self._threads.append(
                threading.Thread(target=self._write_stdin, name=f"proc-{self.pid}-in", daemon=True)
            )
        for t in self._threads:
            t.start()

    # reader / writer threads --------------------------------------------

    def _read_stdout(self) -> None:
        stream = self.popen.stdout
        assert stream is not None
        try:
            for raw in iter(stream.readline, b""):
                self._lines.put(raw.decode("utf-8", "replace").rstrip("\r\n"))
        except (OSError, ValueError):
            pass
        finally:
            self._lines.put(_EOF)
            stream.close()

    def _read_stderr(self) -> None:
        stream = self.popen.stderr
        assert stream is not None
        try:
            while chunk := stream.read1(1 << 16):
                with self._tail_lock:
                    self.stderr_bytes_total += len(chunk)
                    self._tail += chunk
                    excess = len(self._tail) - self._tail_limit
                    if excess > 0:
                        del self._tail[:excess]
        except (OSError, ValueError):
            pass
        finally:
            stream.close()

    def _write_stdin(self) -> None:
        stream = self.popen.stdin
        assert stream is not None and self._stdin_q is not None
        try:
            while (item := self._stdin_q.get()) is not _CLOSE:
                assert isinstance(item, bytes)
                stream.write(item)
                stream.flush()
        except OSError as e:
            self.stdin_error = e
        finally:
            try:
                stream.close()
            except OSError:
                pass

    # public API ----------------------------------------------------------

    def send_line(self, text: str) -> None:
        """Queue one line for the worker's stdin and add its newline. Never blocks.

        ``text`` is what ``WorkerAdapter.encode_user_message`` returns: one line
        without a trailing newline.
        """
        if self._stdin_q is None:
            raise ValueError("stdin is not a pipe for this launch")
        if "\n" in text or "\r" in text:
            raise ValueError("a stdin message must be a single line")
        self._stdin_q.put((text + "\n").encode("utf-8"))

    def close_stdin(self) -> None:
        if self._stdin_q is not None:
            self._stdin_q.put(_CLOSE)

    def next_line(self, timeout: float | None = None) -> str | None:
        """Next stdout line, ``None`` on timeout. Raises EOFError after EOF."""
        if self._eof:
            raise EOFError
        try:
            item = self._lines.get(timeout=None if timeout is None else max(0.0, timeout))
        except queue.Empty:
            return None
        if item is _EOF:
            self._eof = True
            raise EOFError
        assert isinstance(item, str)
        return item

    def lines(self, timeout: float | None = None) -> Iterator[str]:
        """Yield stdout lines until EOF. Raises TimeoutError if one takes longer than ``timeout``."""
        while True:
            try:
                line = self.next_line(timeout)
            except EOFError:
                return
            if line is None:
                raise TimeoutError(f"no stdout line within {timeout}s")
            yield line

    @property
    def stdout_eof(self) -> bool:
        return self._eof

    @property
    def stderr_tail(self) -> str:
        with self._tail_lock:
            return self._tail.decode("utf-8", "replace")

    @property
    def returncode(self) -> int | None:
        return self.popen.returncode

    def poll(self) -> int | None:
        """Leader exit status or ``None``. Reaps the leader when it has exited."""
        return self.popen.poll()

    def wait(self, timeout: float | None = None) -> int:
        """Wait for the leader. Raises subprocess.TimeoutExpired."""
        return self.popen.wait(timeout)

    def close(self, timeout: float = 1.0) -> bool:
        """Close stdin and join the pipe threads. False if a pipe is still open.

        A pipe stays open when a process outside the group still holds it.
        Its reader thread is left running (daemon) rather than closing the
        fd under a blocked read.
        """
        self.close_stdin()
        end = time.monotonic() + timeout
        for t in self._threads:
            t.join(max(0.0, end - time.monotonic()))
        return not any(t.is_alive() for t in self._threads)


def spawn(
    launch: Launch,
    *,
    stderr_tail_bytes: int = STDERR_TAIL_BYTES,
    pass_fds: tuple[int, ...] = (),
) -> Running:
    """Start ``launch`` in a new session and process group (§2.1).

    ``pass_fds``: extra fds the child inherits, e.g. the commander's lease pipe
    (§16.9). Every other fd stays closed in the child (``close_fds``). Never stdio.
    """
    if launch.stdin not in ("devnull", "pipe"):
        raise ValueError(f"unknown stdin mode: {launch.stdin!r}")
    fds = tuple(pass_fds)
    if any(not isinstance(fd, int) or isinstance(fd, bool) or fd <= 2 for fd in fds):
        raise ValueError(f"pass_fds must be fds above 2: {fds!r}")
    for sig in (signal.SIGINT, signal.SIGTERM):
        if signal.getsignal(sig) is signal.SIG_IGN:
            warnings.warn(
                f"{signal.Signals(sig).name} is ignored in the manager; workers inherit it (§7.3)",
                RuntimeWarning,
                stacklevel=2,
            )
    popen = subprocess.Popen(
        list(launch.argv),
        env=dict(launch.env),
        cwd=os.fspath(launch.cwd),
        stdin=subprocess.PIPE if launch.stdin == "pipe" else subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        start_new_session=True,
        close_fds=True,
        pass_fds=fds,
    )
    return Running(popen, stderr_tail_bytes)


# --------------------------------------------------------------------------
# Terminate


@dataclass(frozen=True, kw_only=True)
class TermStep:
    #: "sigint_leader", "sigterm_group", "sigkill_group", "leader_exited",
    #: "leader_already_exited", "leader_unkillable", "sigkill_leftovers",
    #: "group_empty", "group_not_empty"
    action: str
    at: float  # time.monotonic()
    delivered: bool = True  # False when the signal call failed (detail says why)
    detail: str = ""


@dataclass(frozen=True, kw_only=True)
class Termination:
    started_at: float
    finished_at: float
    steps: tuple[TermStep, ...]
    #: Stage after which the leader was seen dead: "sigint", "sigterm",
    #: "sigkill", or "already_exited". None: still alive after SIGKILL.
    ended_by: str | None
    returncode: int | None
    #: Members other than the leader were still in the group and got SIGKILL.
    leftovers_killed: bool
    #: Final check: no process is left in the group.
    group_empty: bool

    @property
    def duration_s(self) -> float:
        return self.finished_at - self.started_at

    @property
    def actions(self) -> tuple[str, ...]:
        return tuple(s.action for s in self.steps)


def _check_pgid(pgid: int) -> None:
    # killpg(0) would hit the manager's own group, killpg(1) launchd/init's.
    if pgid <= 1 or pgid == os.getpgrp():
        raise ValueError(f"refusing to signal process group {pgid}")


def _signal(fn: Callable[[int, int], None], target: int, sig: int) -> tuple[bool, str]:
    try:
        fn(target, sig)
    except ProcessLookupError:
        return False, "ESRCH"
    except PermissionError:
        # macOS also returns EPERM for a group whose only members are zombies.
        return False, "EPERM"
    return True, ""


def _group_exists(pgid: int) -> bool:
    ok, why = _signal(os.killpg, pgid, 0)
    return ok or why == "EPERM"


def _wait_group_empty(pgid: int, timeout: float) -> bool:
    # Killed orphans stay zombies until init/launchd reaps them: poll briefly.
    end = time.monotonic() + timeout
    while _group_exists(pgid):
        if time.monotonic() >= end:
            return False
        time.sleep(0.01)
    return True


def _wait_leader(running: Running, timeout: float) -> bool:
    try:
        running.wait(max(0.0, timeout))
    except subprocess.TimeoutExpired:
        return False
    return True


def terminate(
    running: Running,
    *,
    sigint_grace: float = 30.0,
    term_grace: float = 10.0,
    kill_wait: float = KILL_WAIT,
) -> Termination:
    """Stop a worker and everything in its process group (§7.3).

    SIGINT to the leader only, wait ``sigint_grace``; SIGTERM to the group,
    wait ``term_grace``; SIGKILL to the group. Then SIGKILL any member still in
    the group and check it is empty. ``sigint_grace <= 0`` skips the SIGINT
    step (immediate stop, §7.2). Safe to call on a leader that already exited:
    only the leftover cleanup runs.

    The leader is reaped before the group checks. Its pgid cannot be reused
    while any member is alive, so signalling the group stays safe.

    P0-CONFIRM: how claude 2.1.336 and agy 1.5.24 react to SIGINT in -p
    stream-json mode (turn ended and process exits? exit code? a final result
    line?) and whether the 30 s grace of §7.3 is enough.
    """
    pid, pgid = running.pid, running.pgid
    _check_pgid(pgid)
    started = time.monotonic()
    steps: list[TermStep] = []

    def step(action: str, delivered: bool = True, detail: str = "") -> None:
        steps.append(TermStep(action=action, at=time.monotonic(), delivered=delivered, detail=detail))

    ended_by: str | None = None
    if running.poll() is not None:
        ended_by = "already_exited"
        step("leader_already_exited", detail=f"returncode={running.returncode}")
    else:
        if sigint_grace > 0:
            # The leader is not reaped yet, so its pid cannot have been reused.
            step("sigint_leader", *_signal(os.kill, pid, signal.SIGINT))
            # With stream-json input a CLI may end the interrupted turn and wait
            # for the next message; EOF on stdin lets it exit (the Agent SDK also
            # ends input on close, ccdocs headless.md). P0-CONFIRM for claude/agy.
            running.close_stdin()
            if _wait_leader(running, sigint_grace):
                ended_by = "sigint"
        if ended_by is None:
            step("sigterm_group", *_signal(os.killpg, pgid, signal.SIGTERM))
            if _wait_leader(running, term_grace):
                ended_by = "sigterm"
        if ended_by is None:
            step("sigkill_group", *_signal(os.killpg, pgid, signal.SIGKILL))
            if _wait_leader(running, kill_wait):
                ended_by = "sigkill"
        if ended_by is None:
            step("leader_unkillable", delivered=False)
        else:
            step("leader_exited", detail=f"returncode={running.returncode}")

    leftovers_killed = False
    if _group_exists(pgid):
        delivered, why = _signal(os.killpg, pgid, signal.SIGKILL)
        step("sigkill_leftovers", delivered, why)
        leftovers_killed = delivered
    group_empty = _wait_group_empty(pgid, kill_wait)
    step("group_empty" if group_empty else "group_not_empty")
    return Termination(
        started_at=started,
        finished_at=time.monotonic(),
        steps=tuple(steps),
        ended_by=ended_by,
        returncode=running.returncode,
        leftovers_killed=leftovers_killed,
        group_empty=group_empty,
    )


def live_pgids(pgids: Iterable[int]) -> list[int]:
    """Process groups that still have members (orphan cleanup, §7.3).

    Existence only: EPERM counts as alive (the group exists but cannot be
    signalled, or on macOS holds only zombies). A pgid can be reused after its
    group ends, so confirm identity before killing a group found here.
    """
    pgids = list(pgids)
    for pgid in pgids:
        _check_pgid(pgid)
    return [pgid for pgid in pgids if _group_exists(pgid)]


# --------------------------------------------------------------------------
# Run


@dataclass(kw_only=True)
class RunResult:
    exit_code: int | None = None  # leader exit code; None if killed by a signal or not run
    term_signal: int | None = None  # signal that killed the leader
    timed_out: bool = False  # the wall-clock deadline was hit
    killed_by_manager: bool = False  # the manager signalled the leader to stop
    stop_reason: StopReason | None = None
    events: list[Event] = field(default_factory=list)
    problems: list[Problem] = field(default_factory=list)
    stderr_tail: str = ""
    duration_s: float = 0.0
    tool_calls: int = 0
    #: Set when the manager stopped the worker or had to clean up its group.
    termination: Termination | None = None
    changed_files: list[str] = field(default_factory=list)
    pid: int | None = None
    pgid: int | None = None
    #: stdout stayed open after the group was gone: a process left the group
    #: and still holds the pipe (a resource_leak candidate, §5).
    pipe_leak: bool = False

    @property
    def spawned(self) -> bool:
        return self.pid is not None


class _Supervisor:
    """Turns stdout lines into events and decides when to stop (§7.2)."""

    def __init__(
        self,
        launch: Launch,
        adapter: WorkerAdapter,
        result: RunResult,
        max_tool_calls: int | None,
        on_event: Callable[[Event], None] | None,
    ) -> None:
        self.launch = launch
        self.adapter = adapter
        self.result = result
        self.max_tool_calls = max_tool_calls
        self.on_event = on_event
        self.seen_init = False
        self.lines_seen = 0
        self.stop: StopReason | None = None
        #: The caller's stop asked to skip the SIGINT step (``StopRequest.immediate``).
        self.stop_immediate = False
        #: ``adapter.login_prompt(stderr_text)`` when the adapter has one (agy).
        self.login_prompt: Callable[[str], bool] | None = getattr(adapter, "login_prompt", None)
        self.stderr_seen = 0

    def check_login(self, running: Running) -> None:
        """Stop when the CLI asked for a login on stderr (``StopReason.LOGIN_REQUIRED``)."""
        if self.login_prompt is None or self.stop is not None:
            return
        total = running.stderr_bytes_total
        if total == self.stderr_seen:
            return
        self.stderr_seen = total
        if self.login_prompt(running.stderr_tail):
            self.stop = StopReason.LOGIN_REQUIRED

    def emit(self, events: list[Event], *, enforce: bool) -> None:
        r = self.result
        for ev in events:
            r.events.append(ev)
            # Manager checks run before the caller's callback (stop decisions first).
            if isinstance(ev, Init):
                self.seen_init = True
                problems = self.adapter.check_init(ev, self.launch)
                if problems:
                    r.problems.extend(problems)
                    if enforce and self.stop is None:
                        self.stop = StopReason.INIT_CHECK
            elif isinstance(ev, ToolUse):
                r.tool_calls += 1
                cap = self.max_tool_calls
                if enforce and self.stop is None and cap is not None and r.tool_calls > cap:
                    self.stop = StopReason.MAX_TOOL_CALLS
            if self.on_event is not None:
                self.on_event(ev)

    def line(self, text: str, *, enforce: bool) -> None:
        self.lines_seen += 1
        self.emit(self.adapter.parse_stdout_line(text), enforce=enforce)


def run(
    launch: Launch,
    adapter: WorkerAdapter,
    *,
    deadline_s: float,
    sigint_grace: float = 30.0,
    term_grace: float = 10.0,
    max_tool_calls: int | None = None,
    init_timeout_s: float | None = None,
    on_event: Callable[[Event], None] | None = None,
    on_spawn: Callable[[Running], None] | None = None,
    stderr_tail_bytes: int = STDERR_TAIL_BYTES,
    stop_event: threading.Event | StopRequest | None = None,
) -> RunResult:
    """Run one worker launch to the end and report what happened.

    Order: take the login home's lock (``launch.home_lock``; held elsewhere:
    ``login_home_busy``, never spawn), clear what earlier runs left there
    (``launch.home_scrub``), write launch files, snapshot watched files,
    ``adapter.precheck`` and the home-file check (problems: never spawn), spawn,
    supervise stdout, stop on the first failed init check (immediately, no SIGINT,
    §7.2), on more than ``max_tool_calls`` tool calls, on ``init_timeout_s``
    without an init event, at ``deadline_s`` (§7.3), or when ``stop_event`` is set
    while the leader runs. Then clean up the group, parse stderr, report watched
    files that changed as ``settings_changed``, check the home files again, clear
    the home's leftovers and free the lock.

    ``stop_event`` is polled about every 0.2 s from the supervising thread. A
    ``StopRequest`` gives its reason (e.g. ``WATCHDOG``); a plain Event means
    ``EXTERNAL``. The stop uses the deadline's sequence (SIGINT, ``sigint_grace``,
    SIGTERM, ``term_grace``, SIGKILL; a ``StopRequest`` with ``immediate`` skips the
    SIGINT step) and sets ``killed_by_manager``.

    ``on_spawn`` runs right after spawn: record the pgid for orphan cleanup
    (§7.3) or send stream-json input with ``send_line``. If a callback or the
    adapter raises, the worker group is killed before the error propagates.
    """
    if deadline_s <= 0:
        raise ValueError("deadline_s must be positive")
    t0 = time.monotonic()
    result = RunResult()

    def finish() -> RunResult:
        result.duration_s = time.monotonic() - t0
        return result

    held = contextlib.ExitStack()
    try:
        # One process per login home across orch's processes (DN-20): the manager, a
        # paid P0 check and orch-p0's login commands never share a home.
        held.enter_context(homelock.hold(launch.home_lock))
    except homelock.HomeBusy as e:
        result.problems.append(Problem(code=pc.LOGIN_HOME_BUSY, detail=str(e)[:300]))
        result.stop_reason = StopReason.PRECHECK
        return finish()
    except OSError as e:
        result.problems.append(Problem(code=pc.HOME_FILE_UNSAFE, detail=f"home lock: {type(e).__name__}"))
        result.stop_reason = StopReason.PRECHECK
        return finish()
    with held:
        return _run_held(
            launch,
            adapter,
            result,
            finish,
            deadline_s=deadline_s,
            sigint_grace=sigint_grace,
            term_grace=term_grace,
            max_tool_calls=max_tool_calls,
            init_timeout_s=init_timeout_s,
            on_event=on_event,
            on_spawn=on_spawn,
            stderr_tail_bytes=stderr_tail_bytes,
            stop_event=stop_event,
        )


def _run_held(
    launch: Launch,
    adapter: WorkerAdapter,
    result: RunResult,
    finish: Callable[[], RunResult],
    *,
    deadline_s: float,
    sigint_grace: float,
    term_grace: float,
    max_tool_calls: int | None,
    init_timeout_s: float | None,
    on_event: Callable[[Event], None] | None,
    on_spawn: Callable[[Running], None] | None,
    stderr_tail_bytes: int,
    stop_event: threading.Event | StopRequest | None,
) -> RunResult:
    """``run`` with the launch's login home held (``Launch.home_lock``)."""
    scrubbed = scrub_home(launch)
    if scrubbed:
        # What an earlier run left in the login home could not be cleared: never start
        # a run that would read it (§6.3).
        result.problems.extend(scrubbed)
        result.stop_reason = StopReason.PRECHECK
        return finish()

    try:
        write_launch_files(launch)
    except UnsafePathError as e:
        result.problems.append(Problem(code=pc.LAUNCH_FILES_UNSAFE, detail=str(e)))
        result.stop_reason = StopReason.LAUNCH_FILES
        return finish()
    except OSError as e:
        result.problems.append(Problem(code=pc.LAUNCH_FILES_FAILED, detail=str(e)))
        result.stop_reason = StopReason.LAUNCH_FILES
        return finish()

    before = settings_watch.snapshot(launch.watched_files)
    pre = adapter.precheck(launch) + home_file_problems(launch, adapter)
    if pre:
        result.problems.extend(pre)
        result.stop_reason = StopReason.PRECHECK
        return finish()

    try:
        running = spawn(launch, stderr_tail_bytes=stderr_tail_bytes)
    except OSError as e:
        result.problems.append(Problem(code=pc.SPAWN_FAILED, detail=str(e)))
        result.stop_reason = StopReason.SPAWN_FAILED
        return finish()
    result.pid, result.pgid = running.pid, running.pgid

    sup = _Supervisor(launch, adapter, result, max_tool_calls, on_event)
    finished = False
    try:
        if on_spawn is not None:
            on_spawn(running)
        _supervise(running, sup, deadline_s, init_timeout_s, stop_event)
        result.stop_reason = sup.stop
        if sup.stop is StopReason.INIT_TIMEOUT and sup.lines_seen:
            # Output arrived but none of it parsed as init: likely a format change.
            result.problems.append(
                Problem(
                    code=pc.INIT_TIMEOUT,
                    detail=f"no init event within {init_timeout_s}s; {sup.lines_seen} stdout lines seen",
                )
            )
        immediate = sup.stop in (StopReason.INIT_CHECK, StopReason.LOGIN_REQUIRED) or sup.stop_immediate
        term = terminate(running, sigint_grace=0 if immediate else sigint_grace, term_grace=term_grace)
        if sup.stop is StopReason.LOGIN_REQUIRED:
            # Says why the manager stopped the run, whatever the stderr parser makes of it.
            login = Error(
                harness=adapter.capability.harness,
                raw=None,
                kind=ErrorKind.AUTH,
                source="stop",
                message="the CLI asked for a login: this login home is not logged in",
            )
            sup.emit([login], enforce=False)
        result.killed_by_manager = sup.stop is not None and term.ended_by != "already_exited"
        result.timed_out = sup.stop is StopReason.DEADLINE
        if result.killed_by_manager or term.leftovers_killed or not term.group_empty:
            result.termination = term

        # Lines written before the group died (e.g. a result after SIGINT).
        drain_end = time.monotonic() + DRAIN_TIMEOUT
        while True:
            try:
                line = running.next_line(drain_end - time.monotonic())
            except EOFError:
                break
            if line is None:
                result.pipe_leak = True
                break
            sup.line(line, enforce=False)
        finished = True
    finally:
        if not finished:
            # Error path: kill the group now; the original error propagates.
            with contextlib.suppress(Exception):
                terminate(running, sigint_grace=0, term_grace=min(term_grace, 2.0))
        running.close(timeout=0 if result.pipe_leak else 1.0)

    rc = running.returncode
    if rc is not None:
        result.exit_code, result.term_signal = (rc, None) if rc >= 0 else (None, -rc)
    result.stderr_tail = running.stderr_tail
    sup.emit(adapter.parse_stderr(result.stderr_tail), enforce=False)

    after = settings_watch.snapshot(launch.watched_files)
    result.changed_files = settings_watch.diff(before, after)
    result.problems.extend(Problem(code=pc.SETTINGS_CHANGED, detail=path) for path in result.changed_files)
    result.problems.extend(home_file_problems(launch, adapter))
    # Best effort: the next launch clears them again before it starts, and refuses to
    # start when it cannot.
    scrub_home(launch)
    return finish()


def scrub_home(launch: Launch) -> list[Problem]:
    """Remove ``launch.home_scrub`` (what a run leaves in a login home for the next one,
    §6.3): a folder with its contents, a file or a symlink itself, never what a link
    points to. A path that is still there afterwards is a ``HOME_FILE_UNSAFE`` problem."""
    problems: list[Problem] = []
    for path in launch.home_scrub:
        try:
            st = os.lstat(path)
        except FileNotFoundError:
            continue
        except OSError as e:
            problems.append(Problem(code=pc.HOME_FILE_UNSAFE, detail=f"{path}: {type(e).__name__}"))
            continue
        try:
            if stat.S_ISDIR(st.st_mode):
                shutil.rmtree(path)
            else:
                path.unlink()
        except FileNotFoundError:
            continue
        except OSError as e:
            problems.append(
                Problem(code=pc.HOME_FILE_UNSAFE, detail=f"{path}: not cleared ({type(e).__name__})")
            )
    return problems


#: Largest login-home file read for ``home_file_problems``; a bigger one is refused.
HOME_FILE_MAX_BYTES = 1 << 20


def home_file_problems(launch: Launch, adapter: WorkerAdapter) -> list[Problem]:
    """``adapter.check_home_file`` on each of ``launch.home_files`` (a login home's own
    files, checked by content because the CLI rewrites them, §6.3). Read without following
    a symlink or blocking on a FIFO; a file that cannot be read safely is a problem."""
    check = getattr(adapter, "check_home_file", None)
    if check is None or not launch.home_files:
        return []
    problems: list[Problem] = []
    for path in launch.home_files:
        try:
            text = read_home_file(path)
        except OSError as e:
            problems.append(Problem(code=pc.HOME_FILE_UNSAFE, detail=f"{path}: {type(e).__name__}"))
            continue
        problems += check(launch, path, text)
    return problems


def read_home_file(path: Path) -> str | None:
    """A login-home file as ``home_file_problems`` reads it: None when absent; OSError for
    a symlink, a FIFO or anything not a regular file of at most ``HOME_FILE_MAX_BYTES``."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
    except FileNotFoundError:
        return None
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode) or st.st_size > HOME_FILE_MAX_BYTES:
            raise OSError("not a regular file of reasonable size")
        data = b""
        while chunk := os.read(fd, 1 << 16):
            data += chunk
            if len(data) > HOME_FILE_MAX_BYTES:
                raise OSError("file grew past the limit")
        return data.decode("utf-8", "replace")
    finally:
        os.close(fd)


def _supervise(
    running: Running,
    sup: _Supervisor,
    deadline_s: float,
    init_timeout_s: float | None,
    stop_event: threading.Event | StopRequest | None = None,
) -> None:
    """Read stdout until the worker is done or a stop reason is set."""
    deadline_at = running.started_at + deadline_s
    init_at = running.started_at + init_timeout_s if init_timeout_s is not None else None
    exited_at: float | None = None
    while True:
        now = time.monotonic()
        if exited_at is None and running.poll() is not None:
            exited_at = now
        if exited_at is not None and (running.stdout_eof or now - exited_at >= POST_EXIT_EOF_WAIT):
            return
        # The deadline applies only while the leader runs: a leader that already
        # exited is not timed out while we wait for a leftover to release stdout.
        if exited_at is None and now >= deadline_at:
            sup.stop = StopReason.DEADLINE
            return
        # Same for an external stop: a leader that already exited is not stopped.
        if exited_at is None and stop_event is not None and stop_event.is_set():
            sup.stop = getattr(stop_event, "reason", None) or StopReason.EXTERNAL
            sup.stop_immediate = bool(getattr(stop_event, "immediate", False))
            return
        if exited_at is None:
            sup.check_login(running)
            if sup.stop is not None:
                return
        if init_at is not None and not sup.seen_init and now >= init_at:
            sup.stop = StopReason.INIT_TIMEOUT
            return
        limits = [_POLL] if exited_at is not None else [deadline_at - now, _POLL]
        if init_at is not None and not sup.seen_init:
            limits.append(init_at - now)
        if running.stdout_eof:
            # stdout closed but the leader still runs: wait on the leader.
            try:
                running.wait(min(limits))
            except subprocess.TimeoutExpired:
                pass
            continue
        try:
            line = running.next_line(min(limits))
        except EOFError:
            continue
        if line is None:
            continue
        sup.line(line, enforce=True)
        if sup.stop is not None:
            return
