"""``python -m orch.manager``: the manager daemon with production wiring (DESIGN §2.1, §14 P1a).

launchd starts it (``orch.launchd``); a second copy exits at once with a
non-zero status when the manager lock is held, and a state root whose socket path is
too long exits with ``EXIT_BAD_STATE_ROOT`` before the lock, the DB or any event
(KeepAlive restarts it, so each start must stay free of side effects). SIGTERM / SIGINT end the loop:
running attempts are stopped (not counted) and the manager exits.
"""

from __future__ import annotations

import os
import signal
import subprocess
import sys
import threading
import time
from collections import defaultdict
from collections.abc import Callable, Iterable, Mapping, Sequence
from pathlib import Path

from orch import admission
from orch.adapters import agy as agy_mod
from orch.adapters import claude as claude_mod
from orch.adapters import detect
from orch.adapters.base import home_secret_paths
from orch.admission import MacPoint
from orch.control.schema import HostConfig
from orch.creds import KeychainSource
from orch.human.identity import IdentityGate, TtyWriter, write_to_tty
from orch.human.server import SocketPathTooLong, check_socket_path
from orch.manager.core import Manager, ManagerLocked
from orch.measure import mac as mac_mod
from orch.paths import Paths
from orch.runners.base import R2Backend

EXIT_LOCKED = 3
#: The state root cannot hold the human socket (path too long for sun_path).
EXIT_BAD_STATE_ROOT = 4
#: Fixed environment for ``ps`` (as ``orch.measure.mac`` runs it).
PS_ENV = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "LC_ALL": "C"}
CAPABILITIES = {claude_mod.HARNESS: claude_mod.CAPABILITY, agy_mod.HARNESS: agy_mod.CAPABILITY}
#: Sub-command help read during detection (free, §4.7), as ``orch.dev.checks`` does.
EXTRA_HELP = {agy_mod.HARNESS: (("usage", "--help"), ("models", "--help"), ("acp", "--help"))}
#: §2.1 "작업 중에는 caffeinate로 잠들지 않게 한다".
CAFFEINATE = "/usr/bin/caffeinate"


class DetectionFailed(RuntimeError):
    """CLI detection found problems (§4.7). ``problems`` carries their codes, so the
    manager can tell a passing problem (a slow ``--version``) from a broken CLI without
    reading the message; the message stays ``"<harness>: code; code"``."""

    def __init__(self, harness: str, problems: Sequence[object]) -> None:
        super().__init__(f"{harness}: " + "; ".join(str(getattr(p, "code", p)) for p in problems))
        self.harness = harness
        self.problems = tuple(problems)


def _file_id(path: str) -> tuple[int, int, int, int] | None:
    """(device, inode, size, mtime) of an executable regular file, else None."""
    try:
        st = os.stat(path)
    except OSError:
        return None
    if not os.path.isfile(path) or not os.access(path, os.X_OK):
        return None
    return st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns


class PinnedExe:
    """harness -> the absolute CLI path detected and pinned for this run (§4.7).

    Detection runs ``--version``/``--help`` only (free). A detection with problems
    raises, so the attempt ends as a setup failure and the router moves on.

    The pin holds while the pinned file is the same file. When an outside update
    removed or replaced it, detection runs again (and checks the new version)
    instead of handing out a dead path that every attempt would end on as
    harness_drift, turning off all offerings of the harness until a restart.
    """

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._exe: dict[str, tuple[str, tuple[int, int, int, int] | None]] = {}

    def __call__(self, harness: str) -> str:
        with self._lock:
            pinned = self._exe.get(harness)
            if pinned is not None and pinned[1] is not None and _file_id(pinned[0]) == pinned[1]:
                return pinned[0]
            d = detect.detect(CAPABILITIES[harness], harness, extra_help=EXTRA_HELP.get(harness, ()))
            if not d.ok:
                raise DetectionFailed(harness, d.problems)
            self._exe[harness] = (d.exe, _file_id(d.exe))
            return d.exe


class AttemptFootprints:
    """pgid -> summed ``phys_footprint`` of the attempt's process tree (§17.2).

    The attempt's group leader (the self-deadline wrapper) is the tree root; MCP
    helpers and test processes are its descendants. ``ps -A`` costs tens of
    milliseconds, so the process tree is re-read at most every ``tree_every_s``
    (or when a new root appears); footprints are read on every call. A process the
    cached tree misses only makes ``current`` smaller, which reserves more (safe side).
    """

    def __init__(
        self,
        *,
        tree_every_s: float = 10.0,  # P1a-DEFAULT
        run: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
        footprint: Callable[[int], int | None] | None = None,
        clock: Callable[[], float] = time.monotonic,
    ) -> None:
        self.tree_every_s = tree_every_s
        self._run = run
        self._footprint = footprint or mac_mod.phys_footprint
        self._clock = clock
        self._children: dict[int, list[int]] | None = None
        self._pids: set[int] = set()
        self._at: float | None = None

    def _refresh(self) -> None:
        cp = self._run(
            [mac_mod.PS, "-A", "-o", "pid=,ppid="],
            capture_output=True,
            text=True,
            timeout=mac_mod.CMD_TIMEOUT_S,
            check=False,
            env=dict(PS_ENV),
        )
        children: dict[int, list[int]] = defaultdict(list)
        pids: set[int] = set()
        for pid, ppid in mac_mod.parse_pid_ppid(cp.stdout or ""):
            pids.add(pid)
            if pid != ppid:
                children[ppid].append(pid)
        self._children, self._pids, self._at = children, pids, self._clock()

    def __call__(self, roots: Sequence[int]) -> Mapping[int, int]:
        t = self._clock()
        if self._children is None or self._at is None or t - self._at >= self.tree_every_s:
            self._refresh()
        elif any(r not in self._pids for r in roots):
            self._refresh()
        assert self._children is not None
        out: dict[int, int] = {}
        for root in roots:
            total, measured, seen, stack = 0, False, set(), [root]
            while stack:
                pid = stack.pop()
                if pid in seen:
                    continue
                seen.add(pid)
                stack.extend(self._children.get(pid, ()))
                fp = self._footprint(pid)
                if fp is not None:
                    total, measured = total + fp, True
            if measured:
                out[root] = total
        return out


def r2_factory(paths: Paths) -> Callable[[HostConfig], R2Backend]:
    def make(host: HostConfig) -> R2Backend:
        if host.kind == "docker_remote" and host.ssh_target:
            from orch.runners.remote import RemoteDockerBackend

            return RemoteDockerBackend(host.ssh_target, control_dir=paths.ensure_ssh_control_dir())
        from orch.runners.docker import DockerLocalBackend

        return DockerLocalBackend()

    return make


def mac_measure() -> Callable[[], MacPoint | None]:
    sampler = mac_mod.MacSampler()
    prev: list = []

    def measure() -> MacPoint | None:
        try:
            s = sampler()
        except Exception:
            return None
        point = admission.mac_point(s, prev[0] if prev else None)
        prev[:] = [s]
        return point

    return measure


def worker_secret_paths(*, skip: Iterable[str] = (), home: Path | None = None) -> tuple[Path, ...]:
    """The person's credential files and dirs that worker file tools and the R1 sandbox
    must not read (§6.4, §7.2): ``home_secret_paths`` limited to the ones that exist now.

    P1a-DEFAULT: a path that does not exist when the manager starts is not passed, so a
    missing ``denyRead`` path cannot stop the sandbox (P0-CONFIRM: how the CLI's sandbox
    treats one); a credential created later is covered from the next manager start.
    """
    return tuple(p for p in home_secret_paths(home, skip=skip) if os.path.lexists(p))


def build(paths: Paths, *, tty_writer: TtyWriter = write_to_tty) -> Manager:
    protected = (paths.config_root, paths.state_root)
    return Manager(
        paths,
        adapters={
            claude_mod.HARNESS: claude_mod.ClaudeAdapter(
                protected_dirs=protected, secret_paths=worker_secret_paths()
            ),
            # agy keeps its own OS login under ~/.gemini.
            agy_mod.HARNESS: agy_mod.AgyAdapter(
                protected_dirs=protected, secret_paths=worker_secret_paths(skip=(".gemini",))
            ),
        },
        exe_for=PinnedExe(),
        credential_source=KeychainSource(),
        r2_factory=r2_factory(paths),
        measure=mac_measure(),
        footprint=AttemptFootprints(),
        # Interpretation H (§0 H, §14 P1a): policy apply, unhold and resume after a
        # full stop need the terminal check plus the short code shown on that terminal.
        identity=IdentityGate(time.time, tty_writer),
    )


def main(argv: list[str] | None = None) -> int:
    paths = Paths.default()
    try:
        # Before the lock, the DB, recovery or any event: under launchd KeepAlive a manager
        # that cannot open its socket would otherwise repeat them on every restart.
        check_socket_path(paths.human_socket)
    except SocketPathTooLong as e:
        print(e.message_ko, file=sys.stderr)
        return EXIT_BAD_STATE_ROOT
    manager = build(paths)
    try:
        manager.start()
    except ManagerLocked as e:
        print(str(e), file=sys.stderr)
        return EXIT_LOCKED
    # start() loaded the applied policy; adapters that keep their own copy follow it.
    manager.apply_policy_to_adapters()

    def on_signal(signum: int, frame: object) -> None:
        manager.request_shutdown()

    signal.signal(signal.SIGTERM, on_signal)
    signal.signal(signal.SIGINT, on_signal)
    keep_awake()
    manager.run_forever()
    return 0


def keep_awake(
    *,
    platform: str = sys.platform,
    exe: str = CAFFEINATE,
    popen: Callable[..., object] = subprocess.Popen,
) -> object | None:
    """§2.1: the Mac does not sleep while the manager runs. ``caffeinate -i -w <pid>``
    holds an idle-sleep assertion and exits by itself when the manager exits.

    P1a-DEFAULT: for the manager's whole life, not only while workers run (the sleep
    a worker needs to avoid can start between two attempts). A missing caffeinate
    (another platform) or a failed start is not an error: the watchdog and the
    self-deadline are sleep-safe on their own.
    """
    if platform != "darwin" or not os.access(exe, os.X_OK):
        return None
    try:
        return popen(
            [exe, "-i", "-w", str(os.getpid())],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            close_fds=True,
        )
    except OSError:
        return None


if __name__ == "__main__":
    sys.exit(main())
