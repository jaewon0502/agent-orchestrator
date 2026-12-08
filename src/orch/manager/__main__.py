"""``python -m orch.manager``: the manager daemon with production wiring (DESIGN §2.1, §14 P1a).

launchd starts it (``orch.launchd``); a second copy exits at once with a
non-zero status when the manager lock is held, and a state root whose socket path is
too long exits with ``EXIT_BAD_STATE_ROOT`` before the lock, the DB or any event
(KeepAlive restarts it, so each start must stay free of side effects). SIGTERM / SIGINT end the loop:
running attempts are stopped (not counted) and the manager exits.

Owner decisions 2026-12-06 wired here: orch's own pinned CLI copies (``orch.cliver``,
decision 3), the free ``agy usage`` login check and ``caffeinate`` only while a card moves
without the person (decision 5). The commit identity (decision 4) is read by the manager.
"""

from __future__ import annotations

import contextlib
import os
import signal
import subprocess
import sys
import threading
import time
from collections import defaultdict
from collections.abc import Callable, Iterable, Mapping, Sequence
from pathlib import Path
from typing import Any

from orch import admission, agyhome, cliver
from orch import problem_codes as pc
from orch.adapters import agy as agy_mod
from orch.adapters import claude as claude_mod
from orch.adapters.base import LaunchSpec, WorkerAdapter, home_secret_paths
from orch.admission import MacPoint
from orch.control.schema import HostConfig
from orch.creds import KeychainSource
from orch.human.identity import IdentityGate, TtyWriter, write_to_tty
from orch.human.server import SocketPathTooLong, check_socket_path
from orch.manager.core import AgyLoginResult, Manager, ManagerLocked
from orch.measure import mac as mac_mod
from orch.paths import Paths, RootNotOwned
from orch.redact import redact
from orch.runners.base import R2Backend
from orch.session import StreamSession, clean_text, launch_with_followed_versions
from orch.types import Problem

EXIT_LOCKED = 3
#: The state root cannot hold the human socket (path too long for sun_path), or a root
#: belongs to another user (DN-37).
EXIT_BAD_STATE_ROOT = 4
#: Fixed environment for ``ps`` (as ``orch.measure.mac`` runs it).
PS_ENV = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "LC_ALL": "C"}
#: One source with ``orch.cliver`` and ``orch-p0`` (§4.7).
CAPABILITIES = cliver.CAPABILITIES
#: Sub-command help read during detection (free, §4.7).
EXTRA_HELP = cliver.EXTRA_HELP
#: §2.1: the Mac does not sleep while a card moves without the person (owner decision 5).
CAFFEINATE = "/usr/bin/caffeinate"
#: P1a-DEFAULT: a caffeinate that could not start (or exited) is started again after this long.
CAFFEINATE_RETRY_S = 60.0
#: P1a-DEFAULT: ``agy usage`` login check time limit (the setup guide's too).
AGY_USAGE_TIMEOUT_S = 30.0


class DetectionFailed(RuntimeError):
    """CLI detection found problems (§4.7). ``problems`` carries their codes, so the
    manager can tell a passing problem (a slow ``--version``) from a broken CLI without
    reading the message; the message stays ``"<harness>: code; code"``."""

    def __init__(self, harness: str, problems: Sequence[object]) -> None:
        super().__init__(f"{harness}: " + "; ".join(str(getattr(p, "code", p)) for p in problems))
        self.harness = harness
        self.problems = tuple(problems)


class PinnedExe:
    """harness -> orch's own pinned copy of its CLI (§4.7; owner decision 3, ``orch.cliver``).

    ``store.ensure_pinned`` keeps the current copy while it is unchanged and allowed,
    else pins the CLI on PATH when detection accepts it (auto-promoted versions too),
    else goes back to the previous copy. Only ``--version``/``--help`` run (free). A
    refusal raises ``DetectionFailed`` with detection's codes, so the attempt ends as a
    setup failure and the router moves on; a store that cannot be written is a passing
    problem (``EXE_LAUNCH_FAILED``), never a reason to turn the harness off.

    It is also the manager's ``cli`` hook (``core.CliPins``): ``follow_up`` judges the CLIs
    on PATH and ``note_attempt`` keeps probation and rolls a drifting version back, both
    on worker threads. The version each handed-out path was pinned as is remembered, so a
    run's probation counts against the version it really launched.
    """

    def __init__(
        self, store: cliver.CliVersions, harnesses: Sequence[str] = tuple(cliver.CAPABILITIES)
    ) -> None:
        self.store = store
        self.harnesses = tuple(harnesses)
        self._lock = threading.Lock()
        self._version_of: dict[str, str | None] = {}

    def __call__(self, harness: str) -> str:
        try:
            p = self.store.ensure_pinned(CAPABILITIES[harness])
        except OSError as e:
            raise DetectionFailed(
                harness, (Problem(code=pc.EXE_LAUNCH_FAILED, detail=f"cannot pin: {e}"[:200]),)
            ) from e
        if not p.ok or p.exe is None:
            raise DetectionFailed(harness, p.problems)
        with self._lock:
            self._version_of[p.exe] = p.version
        return p.exe

    def follow_up(self) -> list[cliver.FollowUp]:
        out: list[cliver.FollowUp] = []
        for h in self.harnesses:
            try:
                out.append(self.store.follow_up(CAPABILITIES[h]))
            except Exception as e:  # one harness's trouble does not hide the other's result
                out.append(
                    cliver.FollowUp(
                        harness=h, action="none", message_ko=f"{h}: 새 버전 점검 실패({type(e).__name__})"
                    )
                )
        return out

    def note_attempt(self, harness: str, exe: str, *, drift: bool, **kw: Any) -> cliver.Rollback | None:
        with self._lock:
            version = self._version_of.get(exe)
        return self.store.note_attempt(harness, version, drift=drift, **kw)


def follow_allowed_versions(
    adapter: WorkerAdapter, allowed: Callable[[str], frozenset[str]]
) -> WorkerAdapter:
    """Every launch of ``adapter`` also accepts the CLI versions orch followed by the free
    checks (owner decision 3): ``allowed(harness)`` goes into the ``LaunchSpec`` and the
    ``Launch``, which ``check_init`` compares the reported version with. Returns the same
    adapter object (its ``build_launch`` wrapped), so policy copies still reach it. The
    commander's launches take the same versions through ``commander_session``."""
    build = adapter.build_launch

    def build_launch(spec: LaunchSpec) -> Any:
        return launch_with_followed_versions(build, adapter.harness, spec, allowed)

    adapter.build_launch = build_launch  # type: ignore[method-assign]
    return adapter


def commander_session(store: cliver.CliVersions, **kw: Any) -> StreamSession:
    """A commander generation (``orch.session.StreamSession``, §16.8) wired like the
    workers: its launches, and those of every successor ``session.replace`` starts, accept
    the CLI versions orch followed (``store.allowed_versions``, owner decision 3). Without
    it, once orch's pinned claude follows an update, every commander init would be
    refused as harness_drift. ``kw``: the other ``StreamSession`` arguments."""
    kw.setdefault("allowed_versions", store.allowed_versions)
    return StreamSession(**kw)


LOGIN_COMMAND = agyhome.LOGIN_COMMAND


class AgyLoginProbe:
    """The manager's free agy login check (owner decision 5): ``agy usage --output-format
    json`` (the adapter's argv, no model turn) with orch's pinned agy, in each of orch's agy
    login homes (owner decision 2026-12-07, ``orch.agyhome``): agy 1.5.25 keeps its login
    per HOME. Runs on a manager worker thread, while no agy run holds a home.

    Per home: logged in, exit 0 with at least one quota bucket; not logged in ("auth"), a
    home that does not exist yet or a run whose output agy's error rules read as an
    authentication error (the runner stops agy at its login prompt instead of waiting
    60 s); anything else (a timeout, a network error, an answer it cannot read) "error".
    The result: "ok" when any home is logged in (the others are ``bad_homes``), "auth"
    when none is and at least one said so, else "error" (nothing is turned off). No usable
    agy (``exe_for`` fails): "error" before any home is looked at.
    """

    def __init__(
        self,
        exe_for: Callable[[str], str],
        *,
        homes: Sequence[Path] | Callable[[], Sequence[Path]] = (),
        run: Callable[..., Any] = agyhome.run_account_query,
        environ: Mapping[str, str] | None = None,
        timeout_s: float = AGY_USAGE_TIMEOUT_S,
    ) -> None:
        self.exe_for = exe_for
        self._homes = homes
        self.run = run
        self.environ = os.environ if environ is None else environ
        self.timeout_s = timeout_s

    @property
    def homes(self) -> tuple[Path, ...]:
        """The login homes to check now (the manager's, which follow the policy)."""
        homes = self._homes() if callable(self._homes) else self._homes
        return tuple(homes)

    def __call__(self) -> AgyLoginResult:
        try:
            # First: without a usable agy no home can be checked, and a missing home's
            # "auth" would send the person to a login that fails the same way; the
            # harness-off path names the CLI problem instead.
            self.exe_for(agy_mod.HARNESS)
        except Exception as e:
            return AgyLoginResult("error", _short(f"agy를 쓸 수 없어 확인하지 못함: {e}"))
        homes = self.homes
        if not homes:
            return AgyLoginResult("auth", LOGIN_COMMAND)
        per_home = [(home, self._home_state(home)) for home in homes]
        ok = [h for h, r in per_home if r.state == "ok"]
        bad = frozenset(h for h, r in per_home if r.state == "auth")
        if ok:
            note = f"로그인 홈 {len(ok)}/{len(homes)}개 로그인됨" if bad else ""
            return AgyLoginResult("ok", note, bad_homes=bad)
        errors = [r for _, r in per_home if r.state != "auth"]
        if bad and not errors:
            # Shown after "agy 로그인 필요: " (AGY_LOGIN_OFF_KO): the to-do names the command.
            first = per_home[0][1].reason_ko
            why = f"{LOGIN_COMMAND} (홈 1: {first})" if first else LOGIN_COMMAND
            return AgyLoginResult("auth", _short(why), bad_homes=bad)
        return AgyLoginResult("error", errors[0].reason_ko if errors else "", bad_homes=bad)

    def _home_state(self, home: Path) -> AgyLoginResult:
        if not agyhome.home_ready(home):
            return AgyLoginResult("auth", "로그인 홈이 아직 없음")
        out = self._usage(home)
        return out if isinstance(out, AgyLoginResult) else classify_agy_usage(*out)

    def quota_left(self, model: str, home: Path | None = None) -> bool | None:
        """DN-12 (§4.4 rule 9): after an agy run ended on a 429, whether ``agy usage`` in
        that run's login home (default: the first) shows quota left for ``model``; None
        when the check fails or does not tell.

        The group descriptions name models by display name. When they do not name this
        model's id (the orchestrator models), ``agy models`` (free, no model turn) is asked
        once for its display name; without one the answer stays None."""
        if home is None:
            homes = self.homes
            if not homes:
                return None
            home = homes[0]
        out = self._usage(home)
        if isinstance(out, AgyLoginResult) or agy_mod.classify_usage_run(*out)[0] != "ok":
            return None
        groups = agy_mod.parse_usage_groups(out[1])
        if agy_mod.group_for_model(groups, model) is not None:
            return agy_mod.quota_left(groups, model)
        models = self._run(agy_mod.AgyAdapter.models_argv, "agy models", home)
        if isinstance(models, AgyLoginResult) or models[0] != 0:
            return None
        return agy_mod.quota_left(groups, model, agy_mod.parse_models(models[1]))

    def _usage(self, home: Path) -> tuple[int, str, str] | AgyLoginResult:
        """One ``agy usage`` run in ``home``: (exit code, stdout, stderr), or why it did not run."""
        return self._run(agy_mod.AgyAdapter.usage_argv, "agy usage", home)

    def _run(
        self, argv_for: Callable[[str], tuple[str, ...]], what: str, home: Path
    ) -> tuple[int, str, str] | AgyLoginResult:
        """One account query (no model turn) with HOME = the login home ``home``."""
        try:
            exe = self.exe_for(agy_mod.HARNESS)
        except Exception as e:
            return AgyLoginResult("error", _short(f"agy를 쓸 수 없어 확인하지 못함: {e}"))
        try:
            return agyhome.query_home(
                exe, home, argv_for=argv_for, environ=self.environ, run=self.run, timeout=self.timeout_s
            )
        except subprocess.TimeoutExpired:
            return AgyLoginResult("error", f"{what}가 {int(self.timeout_s)}초 안에 답하지 않음")
        except (OSError, subprocess.SubprocessError) as e:
            return AgyLoginResult("error", _short(f"{what}를 실행하지 못함({type(e).__name__})"))


def classify_agy_usage(code: int, stdout: str, stderr: str) -> AgyLoginResult:
    """``agy usage --output-format json`` -> logged in, not logged in, or cannot tell
    (``orch.adapters.agy.classify_usage_run``, the setup guide's rule too)."""
    state, reason = agy_mod.classify_usage_run(code, stdout, stderr)
    return AgyLoginResult(state, _short(reason) if reason else "")


def _text(v: Any) -> str:
    return v.decode("utf-8", "replace") if isinstance(v, bytes) else (v or "")


def _short(text: str) -> str:
    """One redacted line of at most 160 characters for the person."""
    return " ".join(clean_text(redact(str(text))).split())[:160]


class KeepAwake:
    """``caffeinate -i -w <manager pid>`` while the manager says the Mac must stay awake
    (owner decision 5), ended when nothing needs it.

    Called with the manager's answer on its main thread every tick, so it stays cheap: a
    ``poll`` when nothing changed. A caffeinate that could not start or exited by itself
    is started again after ``retry_s``. ``-w`` ends it with the manager in any case.
    """

    def __init__(
        self,
        *,
        start: Callable[[], Any] | None = None,
        retry_s: float = CAFFEINATE_RETRY_S,
        clock: Callable[[], float] = time.monotonic,
    ) -> None:
        self._start = start or keep_awake
        self.retry_s = retry_s
        self._clock = clock
        self._proc: Any = None
        self._tried_at: float | None = None

    @property
    def holding(self) -> bool:
        return self._proc is not None and self._proc.poll() is None

    def __call__(self, want: bool) -> None:
        if not want:
            self.release()
            return
        if self.holding:
            return
        self._proc = None
        now = self._clock()
        if self._tried_at is not None and now - self._tried_at < self.retry_s:
            return
        self._tried_at = now
        self._proc = self._start()

    def release(self) -> None:
        proc, self._proc = self._proc, None
        self._tried_at = None
        if proc is None:
            return
        with contextlib.suppress(Exception):
            proc.terminate()
            try:
                proc.wait(timeout=1.0)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=1.0)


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
    store = cliver.CliVersions.for_paths(paths)
    pins = PinnedExe(store)
    adapters: dict[str, WorkerAdapter] = {
        claude_mod.HARNESS: claude_mod.ClaudeAdapter(
            protected_dirs=protected, secret_paths=worker_secret_paths()
        ),
        # agy runs in orch's login homes (owner decision 2026-12-07, §6.3), each run in the
        # one the manager gives it (LaunchSpec.login_home); the person's own ~/.gemini is
        # a secret path like the rest.
        agy_mod.HARNESS: agy_mod.AgyAdapter(
            login_home=paths.agy_home(1), protected_dirs=protected, secret_paths=worker_secret_paths()
        ),
    }
    for adapter in adapters.values():
        follow_allowed_versions(adapter, store.allowed_versions)
    made: list[Manager] = []
    agy_probe = AgyLoginProbe(
        pins, homes=lambda: made[0].agy_homes if made else paths.agy_login_homes(agyhome.DEFAULT_LOGIN_HOMES)
    )
    manager = Manager(
        paths,
        adapters=adapters,
        exe_for=pins,
        credential_source=KeychainSource(),
        r2_factory=r2_factory(paths),
        measure=mac_measure(),
        footprint=AttemptFootprints(),
        # Interpretation H (§0 H, §14 P1a): policy apply, unhold and resume after a
        # full stop need the terminal check plus the short code shown on that terminal.
        identity=IdentityGate(time.time, tty_writer),
        cli=pins,
        agy_login=agy_probe,
        agy_usage=agy_probe.quota_left,
        awake=KeepAwake(),
    )
    made.append(manager)
    return manager


def main(argv: list[str] | None = None) -> int:
    paths = Paths.default()
    try:
        # Before the lock, the DB, recovery or any event: under launchd KeepAlive a manager
        # that cannot open its socket would otherwise repeat them on every restart.
        # DN-37: nor does it start on a config or state root of another user.
        paths.check_root_owner()
        check_socket_path(paths.human_socket)
    except (SocketPathTooLong, RootNotOwned) as e:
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
    # The Mac is kept awake by the manager's ``awake`` hook (KeepAwake), tick by tick.
    manager.run_forever()
    return 0


def keep_awake(
    *,
    platform: str = sys.platform,
    exe: str = CAFFEINATE,
    popen: Callable[..., object] = subprocess.Popen,
) -> object | None:
    """Start ``caffeinate -i -w <pid>``: an idle-sleep assertion that exits by itself when
    the manager exits. ``KeepAwake`` starts and ends it as cards need (§2.1).

    OWNER-OK 2026-12-06: held while any card is unfinished and not waiting on the person,
    not for the manager's whole life. A missing caffeinate (another platform) or a failed
    start is not an error: the watchdog and the self-deadline are sleep-safe on their own.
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
